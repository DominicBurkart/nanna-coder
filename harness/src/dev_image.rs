//! Builds a repository's `devContainerImage` without Nix on the host.
//!
//! A committed revision is written to a private directory and built by Nix in a
//! digest-pinned builder container. A second container, which runs nothing from
//! the repository's Nix store, exports the result. nanna chooses the tag and
//! the returned image ID is the handle to run.
//!
//! ```
//! use nanna::dev_image::image_tag;
//!
//! assert_eq!(image_tag("0123", "abcd"), "localhost/nanna-dev/0123:abcd");
//! ```

use git2::{ObjectType, Oid, Repository, Tree};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use thiserror::Error;

/// The builder image, pinned by the digest of its multi-architecture index.
pub const NIX_IMAGE: &str =
    "docker.io/nixos/nix@sha256:b49cb33f3a7e5cf3933ad8774529de0e3807ec5cf54987aa7ccdfb49f2fc55ed";

/// A static build of nix2container's skopeo, the only program the exporter runs.
const EXPORTER_EXPRESSION: &str = r#"
let
  flake = builtins.getFlake "github:nlewo/nix2container/42d1df94f001a9416ef08be7b305144074aca9d2";
in
flake.packages.${builtins.currentSystem}.skopeo-nix2container.overrideAttrs (old: {
  outputs = [ "out" ];
  env = (old.env or { }) // { CGO_ENABLED = "0"; };
  buildPhase = ''
    runHook preBuild
    make bin/skopeo DISABLE_CGO=1 GO_DYN_FLAGS=
    runHook postBuild
  '';
  installPhase = ''
    install -Dm755 bin/skopeo $out/bin/skopeo
  '';
  postInstall = "";
  dontFixup = true;
})
"#;

const EXPORTER_SCRIPT: &str = r#"set -eu
[ -x /nix/var/nanna/skopeo ] && exit 0
out=$(nix --extra-experimental-features 'nix-command flakes' --option sandbox false --option accept-flake-config false build --impure --expr "$1" --no-link --print-out-paths)
mkdir -p /nix/var/nanna
staging=$(mktemp -d /nix/var/nanna/staging.XXXXXX)
cp "$out/bin/skopeo" "$staging/skopeo"
mv "$staging/skopeo" /nix/var/nanna/skopeo
rmdir "$staging"
"#;

const MANIFEST_LIMIT: u64 = 1 << 20;

const HARDENING: [&str; 5] = [
    "--rm",
    "--http-proxy=false",
    "--env-host=false",
    "--security-opt",
    "no-new-privileges",
];

/// Why a dev image could not be built.
#[derive(Debug, Error)]
pub enum DevImageError {
    /// The repository or revision could not be read.
    #[error("git: {0}")]
    Git(#[from] git2::Error),
    /// A file or process operation failed.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// The revision has no `flake.nix` at its root.
    #[error("commit {0} has no flake.nix at its root")]
    NoFlake(String),
    /// The committed tree names a file that cannot be written safely.
    #[error("refusing tree entry {0:?}")]
    UnsafeEntry(String),
    /// The work directory cannot be named in a volume or transport argument.
    #[error("work directory {0:?} must be valid UTF-8 without ':'")]
    WorkDir(PathBuf),
    /// A podman step failed; its own output is on stderr.
    #[error("podman {step} failed with {status}")]
    Podman { step: &'static str, status: String },
    /// The builder did not print exactly one store path.
    #[error("builder did not print one store path: {0:?}")]
    StorePath(String),
    /// The exported image is not one untagged image.
    #[error("refusing exported image: {0}")]
    Export(String),
    /// Podman stored a different image than the one that was checked.
    #[error("podman loaded image {loaded:?}, expected {expected}")]
    ImageId { expected: String, loaded: String },
}

/// The podman executable.
#[derive(Debug, Clone)]
pub struct Podman {
    program: OsString,
    leading: Vec<OsString>,
}

impl Default for Podman {
    fn default() -> Self {
        Self::new("podman")
    }
}

impl Podman {
    /// Run `program` as podman.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            leading: Vec::new(),
        }
    }

    /// Pass `argument` before every podman argument, for wrappers.
    pub fn leading_arg(mut self, argument: impl Into<OsString>) -> Self {
        self.leading.push(argument.into());
        self
    }

    fn run(&self, step: &'static str, args: &[String]) -> Result<String, DevImageError> {
        let output = Command::new(&self.program)
            .args(&self.leading)
            .args(args)
            .stderr(Stdio::inherit())
            .output()?;
        if !output.status.success() {
            return Err(DevImageError::Podman {
                step,
                status: output.status.to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// A dev image in podman's storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevImage {
    /// Image ID; run this.
    pub id: String,
    /// The tag nanna gave it.
    pub tag: String,
    /// The commit it was built from.
    pub commit: String,
}

fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A short stable name for the repository whose git directory is `common_dir`.
pub fn repository_id(common_dir: &Path) -> String {
    hex_digest(common_dir.as_os_str().as_encoded_bytes())[..16].to_string()
}

/// The tag nanna gives the image of `commit`.
pub fn image_tag(repository: &str, commit: &str) -> String {
    format!("localhost/nanna-dev/{repository}:{commit}")
}

fn store_volume(repository: &str) -> String {
    let image = hex_digest(NIX_IMAGE.as_bytes());
    format!("nanna-dev-image-nix-{}-{repository}", &image[..12])
}

fn tools_volume() -> String {
    let recipe = [NIX_IMAGE, EXPORTER_EXPRESSION, EXPORTER_SCRIPT].concat();
    format!(
        "nanna-dev-image-tools-{}",
        &hex_digest(recipe.as_bytes())[..16]
    )
}

fn run_command(extra: &[&str]) -> Vec<String> {
    std::iter::once("run")
        .chain(HARDENING)
        .chain(extra.iter().copied())
        .map(String::from)
        .collect()
}

fn exporter_build_args() -> Vec<String> {
    let volume = format!("{}:/nix", tools_volume());
    run_command(&[
        "-v",
        &volume,
        NIX_IMAGE,
        "sh",
        "-c",
        EXPORTER_SCRIPT,
        "sh",
        EXPORTER_EXPRESSION,
    ])
}

fn builder_args(repository: &str, source: &str) -> Vec<String> {
    let label = format!("nanna.dev-image={repository}");
    let store = format!("{}:/nix", store_volume(repository));
    let source = format!("{source}:/src:ro,Z");
    run_command(&[
        "--label",
        &label,
        "-v",
        &store,
        "-v",
        &source,
        NIX_IMAGE,
        "nix",
        "--extra-experimental-features",
        "nix-command flakes",
        "--option",
        "sandbox",
        "false",
        "--option",
        "build-users-group",
        "nixbld",
        "--option",
        "accept-flake-config",
        "false",
        "build",
        "path:/src#devContainerImage",
        "--no-write-lock-file",
        "--print-out-paths",
        "--no-link",
    ])
}

fn export_args(repository: &str, output: &str, store_path: &str) -> Vec<String> {
    let tools = format!("{}:/tools:ro", tools_volume());
    let store = format!("{}:/nix:ro", store_volume(repository));
    let output = format!("{output}:/out:Z");
    let source = format!("nix:{store_path}");
    run_command(&[
        "--network=none",
        "--read-only",
        "--cap-drop=all",
        "-v",
        &tools,
        "-v",
        &store,
        "-v",
        &output,
        "--entrypoint",
        "/tools/var/nanna/skopeo",
        NIX_IMAGE,
        "--insecure-policy",
        "copy",
        &source,
        "oci:/out/image",
    ])
}

fn parse_store_path(stdout: &str) -> Result<&str, DevImageError> {
    let path = stdout.strip_suffix('\n').unwrap_or(stdout);
    let valid = path
        .strip_prefix("/nix/store/")
        .and_then(|entry| entry.split_once('-'))
        .is_some_and(|(hash, name)| {
            hash.len() == 32
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+._?=-".contains(&b))
        });
    if valid {
        Ok(path)
    } else {
        Err(DevImageError::StorePath(stdout.to_string()))
    }
}

fn sha256_hex(digest: &serde_json::Value) -> Result<&str, DevImageError> {
    digest
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or_else(|| DevImageError::Export(format!("bad digest {digest}")))
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, DevImageError> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MANIFEST_LIMIT {
        return Err(DevImageError::Export("oversized manifest".to_string()));
    }
    Ok(bytes)
}

fn parse_json(bytes: &[u8]) -> Result<serde_json::Value, DevImageError> {
    serde_json::from_slice(bytes).map_err(|e| DevImageError::Export(e.to_string()))
}

fn checked_image_id(layout: &Path) -> Result<String, DevImageError> {
    let index = parse_json(&read_bounded(&layout.join("index.json"))?)?;
    let manifest = match index["manifests"].as_array().map(Vec::as_slice) {
        Some([only]) => only,
        _ => return Err(DevImageError::Export("not exactly one image".to_string())),
    };
    if !index["annotations"].is_null() || !manifest["annotations"].is_null() {
        return Err(DevImageError::Export("it names itself".to_string()));
    }
    let digest = sha256_hex(&manifest["digest"])?;
    let bytes = read_bounded(&layout.join("blobs").join("sha256").join(digest))?;
    if hex_digest(&bytes) != digest {
        return Err(DevImageError::Export("manifest digest".to_string()));
    }
    let manifest = parse_json(&bytes)?;
    Ok(sha256_hex(&manifest["config"]["digest"])?.to_string())
}

fn safe_name(name: &[u8]) -> Result<&str, DevImageError> {
    std::str::from_utf8(name)
        .ok()
        .filter(|n| {
            !matches!(*n, "" | "." | "..")
                && !n.eq_ignore_ascii_case(".git")
                && !n.contains(['/', '\\', '\0'])
        })
        .ok_or_else(|| DevImageError::UnsafeEntry(String::from_utf8_lossy(name).into_owned()))
}

fn write_new(path: &Path, bytes: &[u8], executable: bool) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, if executable { 0o755 } else { 0o644 });
    #[cfg(not(unix))]
    let _ = executable;
    std::io::Write::write_all(&mut options.open(path)?, bytes)
}

#[cfg(unix)]
fn write_link(path: &Path, target: &[u8]) -> std::io::Result<()> {
    let target = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(target);
    std::os::unix::fs::symlink(target, path)
}

#[cfg(not(unix))]
fn write_link(path: &Path, target: &[u8]) -> std::io::Result<()> {
    write_new(path, target, false)
}

fn write_tree(repo: &Repository, tree: &Tree, into: &Path) -> Result<(), DevImageError> {
    std::fs::create_dir(into)?;
    for entry in tree.iter() {
        let path = into.join(safe_name(entry.name_bytes())?);
        match entry.kind() {
            Some(ObjectType::Tree) => write_tree(repo, &repo.find_tree(entry.id())?, &path)?,
            Some(ObjectType::Blob) => write_blob(repo, entry.id(), entry.filemode(), &path)?,
            _ => std::fs::create_dir(&path)?,
        }
    }
    Ok(())
}

fn write_blob(repo: &Repository, id: Oid, mode: i32, path: &Path) -> Result<(), DevImageError> {
    let blob = repo.find_blob(id)?;
    if mode == 0o120000 {
        write_link(path, blob.content())?;
    } else {
        write_new(path, blob.content(), mode == 0o100755)?;
    }
    Ok(())
}

/// Where work directories go: `TMPDIR`, else disk-backed `/var/tmp` on unix.
pub fn default_work_base() -> PathBuf {
    work_base(std::env::var_os("TMPDIR"))
}

fn work_base(tmpdir: Option<OsString>) -> PathBuf {
    match tmpdir {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ if cfg!(unix) => PathBuf::from("/var/tmp"),
        _ => std::env::temp_dir(),
    }
}

struct WorkDir(PathBuf);

impl WorkDir {
    fn create(base: &Path) -> Result<Self, DevImageError> {
        let path = base.join(format!("nanna-dev-image-{}", uuid::Uuid::new_v4()));
        if path
            .to_str()
            .is_none_or(|p| p.matches(':').count() > drive_colons(p))
        {
            return Err(DevImageError::WorkDir(path));
        }
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }

    fn child(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

fn drive_colons(path: &str) -> usize {
    usize::from(cfg!(windows) && path.get(1..2) == Some(":"))
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn committed<'r>(
    repo: &'r Repository,
    revision: &str,
) -> Result<(String, Tree<'r>), DevImageError> {
    let commit = repo.revparse_single(revision)?.peel_to_commit()?;
    let tree = commit.tree()?;
    let commit = commit.id().to_string();
    if tree.get_name("flake.nix").is_none() {
        return Err(DevImageError::NoFlake(commit));
    }
    Ok((commit, tree))
}

pub fn exporter_script() -> String {
    let expression = EXPORTER_EXPRESSION.replace('\'', r"'\''");
    format!("set -- '{expression}'\n{EXPORTER_SCRIPT}")
}

pub fn stage(repo_path: &Path, revision: &str, into: &Path) -> Result<String, DevImageError> {
    let repo = Repository::discover(repo_path)?;
    let (commit, tree) = committed(&repo, revision)?;
    write_tree(&repo, &tree, into)?;
    Ok(commit)
}

pub fn exported_image_id(layout: &Path) -> Result<String, DevImageError> {
    checked_image_id(layout)
}

/// Build `devContainerImage` of `revision` in the repository containing
/// `repo_path` and store it in podman. Uncommitted changes are not built.
pub fn build(
    podman: &Podman,
    repo_path: &Path,
    revision: &str,
    work_base: &Path,
) -> Result<DevImage, DevImageError> {
    let repo = Repository::discover(repo_path)?;
    let (commit, tree) = committed(&repo, revision)?;
    let repository = repository_id(&repo.commondir().canonicalize()?);

    let work = WorkDir::create(work_base)?;
    write_tree(&repo, &tree, &work.0.join("src"))?;
    std::fs::create_dir(work.0.join("out"))?;

    podman.run("exporter build", &exporter_build_args())?;
    let printed = podman.run("build", &builder_args(&repository, &work.child("src")))?;
    let store_path = parse_store_path(&printed)?;
    podman.run(
        "export",
        &export_args(&repository, &work.child("out"), store_path),
    )?;

    let layout = work.0.join("out").join("image");
    let id = checked_image_id(&layout)?;
    let source = format!("oci:{}", layout.to_string_lossy());
    let loaded = podman.run("pull", &["pull".into(), "-q".into(), source])?;
    if loaded.trim().trim_start_matches("sha256:") != id {
        return Err(DevImageError::ImageId {
            expected: id,
            loaded,
        });
    }
    let tag = image_tag(&repository, &commit);
    podman.run("tag", &["tag".into(), id.clone(), tag.clone()])?;
    Ok(DevImage { id, tag, commit })
}

#[cfg(test)]
mod tests;
