use super::*;
use proptest::prelude::*;
use tempfile::TempDir;

const STORE_PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-image-fixture.json";

fn mounts(args: &[String]) -> Vec<&str> {
    args.windows(2)
        .filter(|pair| pair[0] == "-v")
        .map(|pair| pair[1].as_str())
        .collect()
}

fn forwards_nothing(args: &[String]) {
    let options = &args[..args.iter().position(|a| a == NIX_IMAGE).unwrap()];
    assert!(options.contains(&"--http-proxy=false".to_string()));
    assert!(options.contains(&"--env-host=false".to_string()));
    for forbidden in ["-e", "--env", "--env-file", "--privileged", "--mount"] {
        assert!(!args.iter().any(|a| a == forbidden), "{forbidden}");
    }
    assert!(!args.iter().any(|a| a.contains("label=disable")
        || a.contains("unconfined")
        || a.contains("--cap-add")
        || a.contains("--userns")));
}

#[test]
fn builder_mounts_only_the_repository_store_and_the_source() {
    let args = builder_args("abc", "/work/src");
    forwards_nothing(&args);
    assert_eq!(
        mounts(&args),
        [
            format!("{}:/nix", store_volume("abc")),
            "/work/src:/src:ro,Z".to_string()
        ]
    );
    let command = args.join(" ");
    assert!(command.contains("--no-write-lock-file"));
    assert!(command.contains("--option accept-flake-config false"));
    assert!(command.contains("--option sandbox false"));
    assert!(command.contains("--option build-users-group nixbld"));
    assert!(command.contains("--label nanna.dev-image=abc"));
    assert!(command.contains("path:/src#devContainerImage"));
}

#[test]
fn builder_image_is_pinned_by_digest() {
    let digest = NIX_IMAGE.split_once("@sha256:").unwrap().1;
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn exporter_has_no_network_and_cannot_write_either_volume() {
    let args = export_args("abc", "/work/out", STORE_PATH);
    forwards_nothing(&args);
    for flag in ["--network=none", "--read-only", "--cap-drop=all"] {
        assert!(args.iter().any(|a| a == flag), "{flag}");
    }
    assert_eq!(
        mounts(&args),
        [
            format!("{}:/tools:ro", tools_volume()),
            format!("{}:/nix:ro", store_volume("abc")),
            "/work/out:/out:Z".to_string()
        ]
    );
    assert!(args
        .join(" ")
        .ends_with(&format!("copy nix:{STORE_PATH} oci:/out/image")));
}

#[test]
fn exporter_tools_never_share_a_repository_volume() {
    let args = exporter_build_args();
    forwards_nothing(&args);
    assert_eq!(mounts(&args), [format!("{}:/nix", tools_volume())]);
    assert_ne!(tools_volume(), store_volume("abc"));
}

proptest! {
    #[test]
    fn repositories_get_distinct_volumes_and_their_own_tags(a in "[a-z0-9/]{1,40}", b in "[a-z0-9/]{1,40}") {
        let (x, y) = (repository_id(Path::new(&a)), repository_id(Path::new(&b)));
        prop_assert_eq!(x.len(), 16);
        prop_assert!(x.bytes().all(|c| c.is_ascii_hexdigit()));
        prop_assert_eq!(a == b, x == y);
        prop_assert_eq!(a == b, store_volume(&x) == store_volume(&y));
        prop_assert!(image_tag(&x, "c0").starts_with("localhost/nanna-dev/"));
    }

    #[test]
    fn repository_and_work_paths_cannot_add_builder_options(source in "[^:]{0,60}") {
        let fixed = builder_args("abc", "s");
        let args = builder_args("abc", &source);
        forwards_nothing(&args);
        prop_assert_eq!(args.len(), fixed.len());
        let changed: Vec<_> = args.iter().zip(&fixed).filter(|(a, f)| a != f).collect();
        prop_assert!(changed.len() <= 1);
    }

    #[test]
    fn accepted_store_paths_are_direct_store_entries(text in ".{0,80}|/nix/store/[a-z0-9]{32}-[ -~]{0,20}\n?") {
        if let Ok(path) = parse_store_path(&text) {
            prop_assert_eq!(Path::new(path).parent(), Some(Path::new("/nix/store")));
            prop_assert!(!path.contains(char::is_whitespace));
            prop_assert!(!path.contains(':'));
        }
    }
}

#[test]
fn one_store_path_is_accepted_and_anything_else_refused() {
    assert_eq!(
        parse_store_path(&format!("{STORE_PATH}\n")).unwrap(),
        STORE_PATH
    );
    for bad in [
        String::new(),
        format!("{STORE_PATH}\n{STORE_PATH}\n"),
        format!("{STORE_PATH}/../x"),
        "/nix/store/short-x".to_string(),
        "/etc/passwd".to_string(),
    ] {
        assert!(matches!(
            parse_store_path(&bad),
            Err(DevImageError::StorePath(_))
        ));
    }
}

#[test]
fn work_base_prefers_tmpdir() {
    assert_eq!(work_base(Some("/scratch".into())), Path::new("/scratch"));
    let fallback = work_base(None);
    assert_eq!(work_base(Some(OsString::new())), fallback);
    assert!(fallback.is_absolute());
    assert!(default_work_base().is_absolute());
}

#[test]
fn default_podman_is_on_the_path() {
    assert_eq!(Podman::default().program, "podman");
}

#[test]
fn work_dir_is_private_and_removed() {
    let base = TempDir::new().unwrap();
    let path = {
        let work = WorkDir::create(base.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&work.0).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        work.0.clone()
    };
    assert!(!path.exists());
    assert!(matches!(
        WorkDir::create(&base.path().join("aa:b")),
        Err(DevImageError::WorkDir(_))
    ));
}

struct Layout {
    dir: TempDir,
    config: String,
}

fn layout_with(edit: impl FnOnce(&mut serde_json::Value)) -> Layout {
    let dir = TempDir::new().unwrap();
    let config = "c".repeat(64);
    let manifest = serde_json::json!({"config": {"digest": format!("sha256:{config}")}});
    let manifest = manifest.to_string();
    let digest = hex_digest(manifest.as_bytes());
    std::fs::create_dir_all(dir.path().join("blobs/sha256")).unwrap();
    std::fs::write(dir.path().join("blobs/sha256").join(&digest), manifest).unwrap();
    let mut index = serde_json::json!({"manifests": [{"digest": format!("sha256:{digest}")}]});
    edit(&mut index);
    std::fs::write(dir.path().join("index.json"), index.to_string()).unwrap();
    Layout { dir, config }
}

#[test]
fn image_id_is_the_config_digest_of_the_single_image() {
    let layout = layout_with(|_| {});
    assert_eq!(checked_image_id(layout.dir.path()).unwrap(), layout.config);
}

#[test]
fn exports_that_name_themselves_or_hold_other_images_are_refused() {
    fn named() -> serde_json::Value {
        serde_json::json!({"org.opencontainers.image.ref.name": "nanna-coder-ollama:latest"})
    }
    let edits: [fn(&mut serde_json::Value); 7] = [
        |i| i["manifests"][0]["annotations"] = named(),
        |i| i["annotations"] = named(),
        |i| {
            let first = i["manifests"][0].clone();
            i["manifests"].as_array_mut().unwrap().push(first);
        },
        |i| i["manifests"] = serde_json::json!(null),
        |i| i["manifests"][0]["digest"] = "sha256:../../x".into(),
        |i| i["manifests"][0]["digest"] = 7.into(),
        |i| *i = serde_json::json!({}),
    ];
    for edit in edits {
        let layout = layout_with(edit);
        assert!(matches!(
            checked_image_id(layout.dir.path()),
            Err(DevImageError::Export(_))
        ));
    }
}

#[test]
fn a_tampered_oversized_or_unreadable_manifest_is_refused() {
    let layout = layout_with(|_| {});
    let blobs = layout.dir.path().join("blobs/sha256");
    let blob = std::fs::read_dir(blobs).unwrap().next().unwrap().unwrap();
    std::fs::write(blob.path(), "{}").unwrap();
    assert!(matches!(
        checked_image_id(layout.dir.path()),
        Err(DevImageError::Export(_))
    ));
    let index = layout.dir.path().join("index.json");
    for content in [vec![b' '; MANIFEST_LIMIT as usize + 1], b"{".to_vec()] {
        std::fs::write(&index, content).unwrap();
        assert!(matches!(
            checked_image_id(layout.dir.path()),
            Err(DevImageError::Export(_))
        ));
    }
    std::fs::remove_file(index).unwrap();
    assert!(matches!(
        checked_image_id(layout.dir.path()),
        Err(DevImageError::Io(_))
    ));
}

fn commit(repo: &Repository, files: &[(&str, &[u8], i32)]) -> String {
    let mut index = git2::Index::new().unwrap();
    for (path, content, mode) in files {
        let id = if *mode == 0o160000 {
            Oid::from_str("1111111111111111111111111111111111111111").unwrap()
        } else {
            repo.blob(content).unwrap()
        };
        let time = git2::IndexTime::new(0, 0);
        index
            .add(&git2::IndexEntry {
                ctime: time,
                mtime: time,
                dev: 0,
                ino: 0,
                mode: *mode as u32,
                uid: 0,
                gid: 0,
                file_size: 0,
                id,
                flags: 0,
                flags_extended: 0,
                path: path.as_bytes().to_vec(),
            })
            .unwrap();
    }
    let tree = repo.find_tree(index.write_tree_to(repo).unwrap()).unwrap();
    let who = git2::Signature::now("test", "test@example.invalid").unwrap();
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<_> = parent.iter().collect();
    repo.commit(Some("HEAD"), &who, &who, "c", &tree, &parents)
        .unwrap()
        .to_string()
}

fn repository(files: &[(&str, &[u8], i32)]) -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    let id = commit(&repo, files);
    (dir, id)
}

#[test]
fn committed_content_is_written_without_git_metadata() {
    let (dir, id) = repository(&[
        ("flake.nix", b"committed", 0o100644),
        ("bin/run", b"#!", 0o100755),
        ("link", b"/etc/shadow", 0o120000),
        ("sub", b"", 0o160000),
    ]);
    std::fs::write(dir.path().join("flake.nix"), "dirty").unwrap();
    let repo = Repository::open(dir.path()).unwrap();
    let tree = repo
        .find_commit(Oid::from_str(&id).unwrap())
        .unwrap()
        .tree()
        .unwrap();
    let out = TempDir::new().unwrap();
    let src = out.path().join("src");
    write_tree(&repo, &tree, &src).unwrap();
    assert_eq!(std::fs::read(src.join("flake.nix")).unwrap(), b"committed");
    assert!(src.join("sub").is_dir());
    assert!(!src.join(".git").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(src.join("bin/run"))
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o100, 0o100);
        assert_eq!(
            std::fs::read_link(src.join("link")).unwrap(),
            Path::new("/etc/shadow")
        );
    }
}

#[test]
fn staging_writes_the_committed_tree_and_names_its_commit() {
    let (repo, commit) = repository(&[("flake.nix", b"committed", 0o100644)]);
    let into = TempDir::new().unwrap();
    let target = into.path().join("src");
    let git_dir = repo.path().join(".git");
    assert_eq!(stage(&git_dir, &commit, &target).unwrap(), commit);
    let staged = std::fs::read(target.join("flake.nix")).unwrap();
    assert_eq!(staged, b"committed");
    assert!(stage(&git_dir, &commit, &target).is_err());
    assert!(stage(into.path(), "HEAD", &target).is_err());
    let (repo, _) = repository(&[("README", b"", 0o100644)]);
    let refused = stage(repo.path(), "HEAD", &into.path().join("other"));
    assert!(matches!(refused, Err(DevImageError::NoFlake(_))));
}

#[test]
fn an_exported_layout_is_named_by_its_config_digest() {
    let layout = layout_with(|_| {});
    assert_eq!(exported_image_id(layout.dir.path()).unwrap(), layout.config);
}

#[cfg(unix)]
#[test]
fn the_exporter_script_passes_the_expression_as_one_argument() {
    let script = exporter_script();
    assert!(script.ends_with(EXPORTER_SCRIPT));
    let quoted = script.strip_suffix(EXPORTER_SCRIPT).unwrap();
    let print = format!("{quoted}printf '%s.%s' \"$#\" \"$1\"");
    let run = Command::new("sh").args(["-c", &print]).output().unwrap();
    let printed = String::from_utf8(run.stdout).unwrap();
    assert_eq!(printed, format!("1.{EXPORTER_EXPRESSION}"));
}

#[test]
fn tree_names_that_escape_or_fake_git_metadata_are_refused() {
    for name in [
        &b""[..],
        b".",
        b"..",
        b".git",
        b".GIT",
        b"a/b",
        b"a\\b",
        b"a\0",
        b"\xff",
    ] {
        assert!(matches!(
            safe_name(name),
            Err(DevImageError::UnsafeEntry(_))
        ));
    }
    assert_eq!(safe_name(b".gitignore").unwrap(), ".gitignore");
}

#[test]
fn unknown_revisions_and_flakeless_commits_run_no_container() {
    let (dir, id) = repository(&[("README", b"x", 0o100644)]);
    let podman = Podman::new("/nonexistent-podman");
    let base = TempDir::new().unwrap();
    assert!(matches!(
        build(&podman, dir.path(), "--help", base.path()),
        Err(DevImageError::Git(_))
    ));
    assert!(matches!(
        build(&podman, dir.path(), "HEAD", base.path()),
        Err(DevImageError::NoFlake(commit)) if commit == id
    ));
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
}

#[cfg(unix)]
mod fake_podman {
    use super::*;

    const SCRIPT: &str = r#"
dir=$(dirname "$0")
case "$1" in
  run)
    step=build
    out=
    for a in "$@"; do
      case "$a" in
        --entrypoint) step=export ;;
        sh) step=tools ;;
        *:/out:Z) out=${a%:/out:Z} ;;
        *:/src:ro,Z) cp "${a%:/src:ro,Z}/flake.nix" "$dir/seen-flake" ;;
      esac
    done ;;
  *) step=$1 ;;
esac
echo "$step $*" | head -n 1 >> "$dir/log"
[ -e "$dir/fail-$step" ] && exit 9
case "$step" in
  build) cat "$dir/store" ;;
  export) cp -R "$dir/layout" "$out/image" ;;
  pull) cat "$dir/pulled" ;;
esac
exit 0
"#;

    struct Fake {
        dir: TempDir,
        repo: TempDir,
        base: TempDir,
        commit: String,
        config: String,
    }

    impl Fake {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let (repo, commit) = repository(&[("flake.nix", b"committed", 0o100644)]);
            let layout = layout_with(|_| {});
            let target = dir.path().join("layout");
            std::fs::create_dir_all(target.join("blobs/sha256")).unwrap();
            std::fs::copy(
                layout.dir.path().join("index.json"),
                target.join("index.json"),
            )
            .unwrap();
            for blob in std::fs::read_dir(layout.dir.path().join("blobs/sha256")).unwrap() {
                let blob = blob.unwrap();
                std::fs::copy(
                    blob.path(),
                    target.join("blobs/sha256").join(blob.file_name()),
                )
                .unwrap();
            }
            std::fs::write(dir.path().join("podman"), SCRIPT).unwrap();
            std::fs::write(dir.path().join("store"), format!("{STORE_PATH}\n")).unwrap();
            std::fs::write(dir.path().join("pulled"), format!("{}\n", layout.config)).unwrap();
            Self {
                dir,
                repo,
                base: TempDir::new().unwrap(),
                commit,
                config: layout.config,
            }
        }

        fn build(&self) -> Result<DevImage, DevImageError> {
            let podman = Podman::new("/bin/sh").leading_arg(self.dir.path().join("podman"));
            build(&podman, self.repo.path(), "HEAD", self.base.path())
        }

        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap()
                .lines()
                .map(String::from)
                .collect()
        }

        fn steps(&self) -> Vec<String> {
            self.log()
                .iter()
                .map(|l| l.split(' ').next().unwrap().to_string())
                .collect()
        }
    }

    #[test]
    fn builds_exports_checks_and_tags_the_commit() {
        let fake = Fake::new();
        let image = fake.build().unwrap();
        let repository = repository_id(&fake.repo.path().join(".git").canonicalize().unwrap());
        assert_eq!(
            image,
            DevImage {
                id: fake.config.clone(),
                tag: image_tag(&repository, &fake.commit),
                commit: fake.commit.clone(),
            }
        );
        assert_eq!(fake.steps(), ["tools", "build", "export", "pull", "tag"]);
        assert_eq!(fake.log()[4], format!("tag tag {} {}", image.id, image.tag));
        assert_eq!(
            std::fs::read(fake.dir.path().join("seen-flake")).unwrap(),
            b"committed"
        );
        assert_eq!(std::fs::read_dir(fake.base.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_failing_step_stops_the_build_and_removes_the_work_directory() {
        for (step, ran) in [
            ("tools", 1),
            ("build", 2),
            ("export", 3),
            ("pull", 4),
            ("tag", 5),
        ] {
            let fake = Fake::new();
            std::fs::write(fake.dir.path().join(format!("fail-{step}")), "").unwrap();
            let error = fake.build().unwrap_err();
            assert!(error.to_string().contains("failed with"), "{error}");
            assert_eq!(fake.steps().len(), ran);
            assert_eq!(std::fs::read_dir(fake.base.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn an_unexpected_loaded_id_is_never_tagged() {
        let fake = Fake::new();
        std::fs::write(fake.dir.path().join("pulled"), "somethingelse\n").unwrap();
        assert!(matches!(fake.build(), Err(DevImageError::ImageId { .. })));
        assert_eq!(fake.steps().last().unwrap(), "pull");
    }

    #[test]
    fn a_self_naming_export_is_never_loaded() {
        let fake = Fake::new();
        std::fs::write(
            fake.dir.path().join("layout/index.json"),
            r#"{"manifests":[{"annotations":{"org.opencontainers.image.ref.name":"x"}}]}"#,
        )
        .unwrap();
        assert!(matches!(fake.build(), Err(DevImageError::Export(_))));
        assert_eq!(fake.steps().last().unwrap(), "export");
    }

    #[test]
    fn a_builder_printing_something_else_is_never_exported() {
        let fake = Fake::new();
        std::fs::write(fake.dir.path().join("store"), "/tmp/x\n").unwrap();
        assert!(matches!(fake.build(), Err(DevImageError::StorePath(_))));
        assert_eq!(fake.steps().last().unwrap(), "build");
    }
}
