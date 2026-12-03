use super::config::validate_name;
use super::ensure::Env;
use super::error::DaemonError;
use super::podman::ContainerState;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(1800);
const DEFAULT_GIT_IMAGE: &str = "docker.io/library/rust:1-bookworm";

/// Where the identity cards come from: an explicit directory, else
/// `NANNA_CATALOG_SRC`, else `$XDG_CONFIG_HOME/nanna/agents`, else
/// `~/.config/nanna/agents`.
///
/// ```
/// use harness::daemon::volumes::catalog_source;
///
/// let source = catalog_source(None, &|key| (key == "XDG_CONFIG_HOME").then(|| "/x".to_string()));
/// assert_eq!(source.to_str(), Some("/x/nanna/agents"));
/// ```
pub fn catalog_source(explicit: Option<&Path>, lookup: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(path) = lookup("NANNA_CATALOG_SRC") {
        return PathBuf::from(path);
    }
    if let Some(xdg) = lookup("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("nanna/agents");
    }
    PathBuf::from(lookup("HOME").unwrap_or_else(|| "/nonexistent".into()))
        .join(".config/nanna/agents")
}

/// A repository named in the catalog's `scope.repos`.
///
/// ```
/// use harness::daemon::volumes::RepoRef;
///
/// let repo = RepoRef::parse("github.com/Owner/Name").unwrap();
/// assert_eq!(repo.name, "name");
/// assert!(RepoRef::parse("not a slug").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub slug: String,
    pub name: String,
}

impl RepoRef {
    pub fn parse(slug: &str) -> Result<Self, DaemonError> {
        let parts: Vec<&str> = slug.split('/').collect();
        let plain = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        };
        if parts.len() != 3 || !parts.iter().all(|p| plain(p)) {
            return Err(DaemonError::Refused(format!(
                "malformed repository slug in the catalog: {slug}"
            )));
        }
        let name = parts[2].to_lowercase();
        validate_name("repository", &name)?;
        Ok(Self {
            slug: slug.to_string(),
            name,
        })
    }
}

/// The de-duplicated repositories of every card in a catalog directory.
pub fn catalog_repos(source: &Path) -> Result<Vec<RepoRef>, DaemonError> {
    let mut slugs: Vec<String> = Vec::new();
    let mut cards: Vec<PathBuf> = std::fs::read_dir(source)
        .map_err(|e| {
            DaemonError::Refused(format!(
                "identity catalog not found at {}: {e}",
                source.display()
            ))
        })?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml") && p.is_file())
        .collect();
    cards.sort();
    for card in cards {
        let text = std::fs::read_to_string(&card)?;
        let Ok(value) = text.parse::<toml::Value>() else {
            continue;
        };
        let listed = value
            .get("scope")
            .and_then(|s| s.get("repos"))
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        for slug in listed.iter().filter_map(|v| v.as_str()) {
            if !slugs.iter().any(|s| s == slug) {
                slugs.push(slug.to_string());
            }
        }
    }
    if slugs.is_empty() {
        return Err(DaemonError::Refused(format!(
            "no scope.repos entry in any card under {}",
            source.display()
        )));
    }
    slugs.iter().map(|s| RepoRef::parse(s)).collect()
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if std::fs::metadata(entry.path())?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

struct Stage(PathBuf);

impl Stage {
    fn create() -> std::io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("nanna-catalog-{}", uuid::Uuid::new_v4().simple()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copy the identity catalog into the config volume. Refuses while the daemon
/// container exists, because replacing the volume would remove it.
pub async fn install_catalog(env: &Env, source: &Path) -> Result<String, DaemonError> {
    if !source.join("auditor.toml").is_file() {
        return Err(DaemonError::Refused(format!(
            "the catalog at {} has no auditor.toml; pass --from or set NANNA_CATALOG_SRC to the directory holding your identity cards",
            source.display()
        )));
    }
    if env.podman.container_state(&env.config.name).await? != ContainerState::Absent {
        return Err(DaemonError::Refused(format!(
            "the container {} exists and mounts the config volume; run `nanna daemon stop`, install the catalog, then start again",
            env.config.name
        )));
    }
    let volume = env.config.config_volume.clone();
    let stage = Stage::create()?;
    copy_tree(source, &stage.0.join("agents"))?;
    let mut identities: Vec<String> = std::fs::read_dir(source)?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            (path.extension().is_some_and(|x| x == "toml"))
                .then(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))
                .flatten()
        })
        .collect();
    identities.sort();
    env.podman.capture(&["volume", "rm", "-f", &volume]).await?;
    env.podman.require(&["volume", "create", &volume]).await?;
    let program = env.podman.program().to_path_buf();
    let stage_path = stage.0.clone();
    let import =
        tokio::task::spawn_blocking(move || -> std::io::Result<std::process::ExitStatus> {
            let mut tar = std::process::Command::new("tar")
                .arg("-C")
                .arg(&stage_path)
                .args(["-cf", "-", "agents"])
                .stdout(std::process::Stdio::piped())
                .spawn()?;
            let stdout = tar
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("no tar output"))?;
            let status = std::process::Command::new(program)
                .args(["volume", "import", &volume, "-"])
                .stdin(stdout)
                .status()?;
            tar.wait()?;
            Ok(status)
        })
        .await
        .map_err(|e| DaemonError::Unit(e.to_string()))??;
    if !import.success() {
        return Err(DaemonError::Runtime {
            command: "podman volume import".into(),
            status: import.to_string(),
            stderr: "the catalog archive could not be imported".into(),
        });
    }
    Ok(format!(
        "installed the identity catalog from {} into podman volume {}\nidentities: {}\n",
        source.display(),
        env.config.config_volume,
        identities.join(", ")
    ))
}

fn git_image(lookup: &dyn Fn(&str) -> Option<String>) -> String {
    lookup("NANNA_REPOS_IMAGE").unwrap_or_else(|| DEFAULT_GIT_IMAGE.to_string())
}

/// Create or refresh the repository volumes with anonymous clones. Returns the
/// report and how many repositories could not be reached.
pub async fn sync_repos(
    env: &Env,
    repos: &[RepoRef],
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<(String, usize), DaemonError> {
    let image = git_image(lookup);
    let mut report = String::new();
    let mut failed = 0;
    for repo in repos {
        let volume = env.config.repo_volume(&repo.name);
        validate_name("repository volume", &volume)?;
        let url = format!("https://{}", repo.slug);
        let mount = format!("{volume}:/repo");
        let exists = env.podman.volume_exists(&volume).await?;
        let outcome = if exists {
            env.podman
                .capture_with(
                    &[
                        "run", "--rm", "-e", "GIT_TERMINAL_PROMPT=0", "-v", &mount, "--entrypoint", "sh", &image,
                        "-c",
                        "git -C /repo remote set-url origin \"$1\" && git -C /repo fetch --prune origin && git -C /repo worktree prune && git -C /repo merge --ff-only @{upstream}",
                        "sh", &url,
                    ],
                    LONG,
                )
                .await?
        } else {
            env.podman.require(&["volume", "create", &volume]).await?;
            env.podman
                .capture_with(
                    &[
                        "run",
                        "--rm",
                        "-e",
                        "GIT_TERMINAL_PROMPT=0",
                        "-v",
                        &mount,
                        "--entrypoint",
                        "git",
                        &image,
                        "clone",
                        "--quiet",
                        &url,
                        "/repo",
                    ],
                    LONG,
                )
                .await?
        };
        if outcome.success {
            let verb = if exists { "refreshed" } else { "cloned" };
            report.push_str(&format!("{verb} {} into {volume}\n", repo.slug));
        } else {
            failed += 1;
            if !exists {
                env.podman.capture(&["volume", "rm", "-f", &volume]).await?;
            }
            report.push_str(&format!(
                "could not reach {url} anonymously; credentials are not supported, so private repositories are skipped ({})\n",
                outcome.stderr.lines().last().unwrap_or("")
            ));
        }
    }
    Ok((report, failed))
}

const VENDOR_SCRIPT: &str = r#"
set -eu
mkdir -p /tmp/cargo-home /tmp/src
first=$1
sync=""
for n in "$@"; do
  cp -a "/repos/$n" "/tmp/src/$n"
  sync="$sync --sync /tmp/src/$n/Cargo.toml"
done
rm -rf /cargo/vendor /cargo/config.toml
cargo vendor --manifest-path "/tmp/src/$first/Cargo.toml" $sync /cargo/vendor > /tmp/vendor-config.toml
{ cat /tmp/vendor-config.toml; printf "\n[net]\noffline = true\n"; } > /cargo/config.toml
chmod -R a+rX /cargo
"#;

/// Fill the cargo-home volume with vendored dependencies of the named
/// repositories, in one throwaway networked container with the repository
/// volumes mounted read-only.
pub async fn vendor_cargo(env: &Env, names: &[String]) -> Result<String, DaemonError> {
    if names.is_empty() {
        return Err(DaemonError::Refused("no repositories to vendor".into()));
    }
    validate_name("cargo volume", &env.config.cargo_volume)?;
    let mut mounts: Vec<String> = Vec::new();
    for name in names {
        validate_name("repository", name)?;
        let volume = env.config.repo_volume(name);
        validate_name("repository volume", &volume)?;
        if !env.podman.volume_exists(&volume).await? {
            return Err(DaemonError::MissingVolume {
                volume,
                fix: format!("Run: nanna daemon repos sync --only {name}"),
            });
        }
        mounts.push("-v".into());
        mounts.push(format!("{volume}:/repos/{name}:ro"));
    }
    let cargo = env.config.cargo_volume.clone();
    if !env.podman.volume_exists(&cargo).await? {
        env.podman.require(&["volume", "create", &cargo]).await?;
    }
    let cargo_mount = format!("{cargo}:/cargo");
    let mut args: Vec<&str> = vec![
        "run",
        "--rm",
        "--entrypoint",
        "/bin/sh",
        "-e",
        "CARGO_HOME=/tmp/cargo-home",
        "-v",
        &cargo_mount,
    ];
    args.extend(mounts.iter().map(String::as_str));
    args.extend([env.config.image.as_str(), "-c", VENDOR_SCRIPT, "vendor"]);
    args.extend(names.iter().map(String::as_str));
    let done = env.podman.capture_with(&args, LONG).await?;
    if !done.success {
        return Err(DaemonError::Runtime {
            command: "podman run (cargo vendor)".into(),
            status: done.status,
            stderr: done.stderr,
        });
    }
    Ok(format!(
        "vendored dependencies of {} into podman volume {cargo}\nrun `nanna daemon restart` so the daemon mounts it\n",
        names.join(" ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_source_prefers_explicit_then_env_then_xdg_then_home() {
        let none = |_: &str| None;
        assert_eq!(
            catalog_source(Some(Path::new("/e")), &none),
            PathBuf::from("/e")
        );
        let env = |k: &str| (k == "NANNA_CATALOG_SRC").then(|| "/n".to_string());
        assert_eq!(catalog_source(None, &env), PathBuf::from("/n"));
        let home = |k: &str| (k == "HOME").then(|| "/h".to_string());
        assert_eq!(
            catalog_source(None, &home),
            PathBuf::from("/h/.config/nanna/agents")
        );
    }

    #[test]
    fn repo_slugs_are_validated_and_lowercased() {
        assert_eq!(
            RepoRef::parse("github.com/A/Repo_1").unwrap().name,
            "repo_1"
        );
        for bad in ["a/b", "a/b/c/d", "a/b/ c", "a/../c", "", "a//c"] {
            assert!(RepoRef::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn catalog_repos_reads_scope_repos_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.toml"),
            "[scope]\nrepos = [\"github.com/o/one\", \"github.com/o/two\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.toml"),
            "[scope]\nrepos = [\"github.com/o/two\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("c.txt"), "ignored").unwrap();
        let names: Vec<String> = catalog_repos(dir.path())
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, ["one", "two"]);
    }

    #[test]
    fn a_catalog_without_repositories_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.toml"), "[scope]\n").unwrap();
        assert!(catalog_repos(dir.path()).is_err());
        assert!(catalog_repos(&dir.path().join("missing")).is_err());
    }
}
