#![cfg(unix)]

use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const DEFAULT_MODEL_BYTES: u64 = 6_583_656_264;

const FAKE_PODMAN: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\037' "$a"; done >>"$FAKE_STATE/podman.log"
printf '\n' >>"$FAKE_STATE/podman.log"

machine_field() {
  running=false
  [ -e "$FAKE_STATE/running" ] && running=true
  read -r memory <"$FAKE_STATE/machine"
  printf '%s\n' "$1" | sed -e 's/{{\.Name}}/podman-machine-default/g' \
    -e "s/{{\.Running}}/$running/g" -e 's/{{\.VMType}}/applehv/g' \
    -e "s/{{\.Resources\.Memory}}/$memory/g" -e "s/{{\.Memory}}/$memory/g"
}

memory_flag() {
  previous=
  for a in "$@"; do
    case "$previous" in --memory | -m) printf '%s\n' "$a"; return ;; esac
    case "$a" in --memory=*) printf '%s\n' "${a#*=}"; return ;; esac
    previous=$a
  done
  return 1
}

[ "$1" = --version ] && { echo "podman version 6.2.1"; exit 0; }

if [ "$1" = machine ]; then
  verb=$2
  shift 2
  format=
  [ "$1" = --format ] && format=$2
  case "$verb" in
    list | inspect)
      [ -e "$FAKE_STATE/machine" ] || exit 0
      machine_field "${format:-{{.Name\}\} {{.Running\}\} {{.Memory\}\}}" ;;
    init)
      [ -e "$FAKE_STATE/machine" ] && { echo "Error: VM already exists" >&2; exit 125; }
      memory_flag "$@" >"$FAKE_STATE/machine" || echo 2048 >"$FAKE_STATE/machine"
      case " $* " in *" --now "*) : >"$FAKE_STATE/running" ;; esac ;;
    set) memory_flag "$@" >"$FAKE_STATE/machine.new" && cat "$FAKE_STATE/machine.new" >"$FAKE_STATE/machine" ;;
    start)
      [ -e "$FAKE_STATE/machine" ] || { echo "Error: VM does not exist" >&2; exit 125; }
      : >"$FAKE_STATE/running" ;;
    stop) rm -f "$FAKE_STATE/running" ;;
  esac
  exit 0
fi

if [ -e "$FAKE_STATE/darwin" ] && [ ! -e "$FAKE_STATE/running" ]; then
  echo "Cannot connect to Podman. Please verify your connection to the Linux system" >&2
  exit 125
fi

case "$1 $2" in
  "pod exists") [ -e "$FAKE_STATE/pod" ]; exit ;;
  "pod create")
    [ -e "$FAKE_STATE/pod" ] && { echo "Error: adding pod to state: name is in use: pod already exists" >&2; exit 125; }
    : >"$FAKE_STATE/pod" ;;
  "pod rm") rm -f "$FAKE_STATE/pod" ;;
  "pod start") [ -e "$FAKE_STATE/pod" ]; exit ;;
esac
[ "$1" = run ] && printf '%s' "$NANNA_OLLAMA_URL" >"$FAKE_STATE/ollama_url"
exit 0
"#;

const TOOLS: &[&str] = &[
    "git", "grep", "sed", "awk", "head", "tail", "cat", "chmod", "mkdir", "dirname", "rm", "cp",
];

fn on_path(tool: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(tool))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{tool} is not on PATH"))
}

fn bash_under_test() -> PathBuf {
    match std::env::var_os("NANNA_TEST_BASH") {
        Some(bash) => PathBuf::from(bash),
        None if Path::new("/bin/bash").is_file() => PathBuf::from("/bin/bash"),
        None => on_path("bash"),
    }
}

fn install_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh")
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

struct Run(Vec<String>);

impl Run {
    fn values<'a>(&'a self, flag: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .windows(2)
            .filter(move |pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
    }

    fn assert_reachable(&self, given: &str) {
        let wanted = Path::new(given).canonicalize().unwrap();
        let found = self.values("-v").any(|mount| {
            let mut parts = mount.split(':');
            let (source, target) = (parts.next().unwrap(), parts.next().unwrap());
            let source = Path::new(source);
            let physical = source.canonicalize().is_ok_and(|real| real == source);
            Path::new(given).strip_prefix(target).is_ok_and(|rest| {
                physical && source.join(rest).canonicalize().is_ok_and(|p| p == wanted)
            })
        });
        assert!(
            found,
            "{given} does not exist in the container: no -v maps a physical (VM-shared) source onto it\n{:#?}",
            self.0
        );
    }
}

struct Mac {
    root: tempfile::TempDir,
    home: PathBuf,
}

impl Mac {
    fn fresh() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap().join("home");
        let mac = Self { root, home };
        for dir in ["shim", "tools", "state"] {
            std::fs::create_dir_all(mac.path(dir)).unwrap();
        }
        std::fs::create_dir_all(&mac.home).unwrap();
        for tool in TOOLS {
            symlink(on_path(tool), mac.path("tools").join(tool)).unwrap();
        }
        symlink(bash_under_test(), mac.path("tools/bash")).unwrap();
        mac.shim(
            "uname",
            "#!/bin/sh\ncase \"$1\" in -m) echo arm64 ;; *) echo Darwin ;; esac\n",
        );
        mac.shim("lsof", "#!/bin/sh\nexit 1\n");
        mac.shim("curl", "#!/bin/sh\nexit 0\n");
        mac.shim("sleep", "#!/bin/sh\nexit 0\n");
        mac.shim("claude", "#!/bin/sh\nexit 0\n");
        mac.mark("darwin", "");
        mac
    }

    fn with_podman() -> Self {
        let mac = Self::fresh();
        mac.shim("podman", FAKE_PODMAN);
        mac
    }

    fn running() -> Self {
        let mac = Self::with_podman();
        mac.mark("machine", "16384\n");
        mac.mark("running", "");
        mac
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(rel)
    }

    fn shim(&self, name: &str, body: &str) {
        let shim = self.path("shim").join(name);
        std::fs::write(&shim, body).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn mark(&self, name: &str, body: &str) {
        std::fs::write(self.path("state").join(name), body).unwrap();
    }

    fn state(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path("state").join(name)).ok()
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(bash_under_test());
        command
            .current_dir(cwd)
            .env_clear()
            .env(
                "PATH",
                std::env::join_paths([self.path("shim"), self.path("tools")]).unwrap(),
            )
            .env("HOME", &self.home)
            .env("PWD", cwd)
            .env("FAKE_STATE", self.path("state"))
            .stdin(Stdio::null());
        command
    }

    fn install(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd)
            .arg(install_script())
            .args(["--no-pull", "--yes", "--no-claude-mcp"])
            .args(args)
            .output()
            .unwrap()
    }

    fn installed(&self, cwd: &Path) {
        let out = self.install(cwd, &["--skip-model-pull"]);
        assert!(out.status.success(), "{}", text(&out));
    }

    fn wrapper(&self) -> PathBuf {
        self.home.join(".local/bin/nanna")
    }

    fn nanna(&self, cwd: &Path) -> Command {
        let mut command = self.command(cwd);
        command.arg(self.wrapper());
        command
    }

    fn repo(&self, name: &str) -> PathBuf {
        let dir = self.path(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let ok = Command::new(on_path("git"))
            .args(["init", "-q"])
            .current_dir(&dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        dir
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.state("podman.log")
            .unwrap_or_default()
            .lines()
            .map(|line| {
                line.split_terminator('\u{1f}')
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    fn call_index(&self, prefix: &[&str]) -> Option<usize> {
        self.calls().iter().position(|call| {
            call.len() >= prefix.len() && call.iter().zip(prefix).all(|(a, b)| a == b)
        })
    }

    fn last_run(&self) -> Run {
        Run(self
            .calls()
            .into_iter()
            .rfind(|call| call.first().is_some_and(|a| a == "run"))
            .expect("podman run was never called"))
    }

    fn ollama_url_in_container(&self) -> Option<String> {
        let run = self.last_run();
        let explicit = run
            .values("-e")
            .find_map(|e| e.strip_prefix("NANNA_OLLAMA_URL=").map(str::to_string));
        explicit.or_else(|| {
            run.values("-e")
                .any(|e| e == "NANNA_OLLAMA_URL")
                .then(|| self.state("ollama_url"))
                .flatten()
        })
    }

    fn machine_memory_mib(&self) -> u64 {
        self.state("machine").unwrap().trim().parse().unwrap()
    }
}

#[test]
fn a_fresh_mac_gets_podman_from_brew_then_a_machine_then_the_pod() {
    let mac = Mac::fresh();
    mac.mark("podman.dist", FAKE_PODMAN);
    mac.shim(
        "brew",
        "#!/bin/sh\n[ \"$*\" = \"install podman\" ] || exit 1\ncp \"$FAKE_STATE/podman.dist\" \"${0%/*}/podman\"\nchmod 755 \"${0%/*}/podman\"\n",
    );
    mac.installed(&mac.repo("project"));
    let init = mac.call_index(&["machine", "init"]).unwrap();
    let start = mac.call_index(&["machine", "start"]).unwrap();
    let create = mac.call_index(&["pod", "create"]).unwrap();
    assert!(init < start && start < create, "{:?}", mac.calls());
    assert!(mac.wrapper().is_file());
}

#[test]
fn a_mac_without_claude_code_can_still_install() {
    let mac = Mac::running();
    std::fs::remove_file(mac.path("shim/claude")).unwrap();
    mac.installed(&mac.repo("project"));
    assert!(mac.wrapper().is_file());
}

#[test]
fn without_podman_or_brew_the_installer_says_where_to_get_brew() {
    let mac = Mac::fresh();
    let out = mac.install(&mac.repo("project"), &["--no-start"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("brew.sh"), "{}", text(&out));
}

#[test]
fn the_machine_the_installer_creates_can_hold_the_default_model() {
    let mac = Mac::with_podman();
    let out = mac.install(&mac.repo("project"), &[]);
    assert!(out.status.success(), "{}", text(&out));
    let bytes = mac.machine_memory_mib() * 1024 * 1024;
    assert!(
        bytes > DEFAULT_MODEL_BYTES,
        "machine has {} MiB; the default model's weights alone are {} MiB",
        mac.machine_memory_mib(),
        DEFAULT_MODEL_BYTES / 1024 / 1024
    );
}

#[test]
fn an_existing_machine_too_small_for_the_model_is_resized_or_stops_the_install() {
    let mac = Mac::running();
    mac.mark("machine", "2048\n");
    let out = mac.install(&mac.repo("project"), &[]);
    let resized = mac.machine_memory_mib() * 1024 * 1024 > DEFAULT_MODEL_BYTES;
    let pulled = mac.call_index(&["exec", "ollama-service", "ollama", "pull"]);
    assert!(
        resized || (!out.status.success() && pulled.is_none()),
        "the model was pulled into a 2048 MiB machine\n{}",
        text(&out)
    );
}

#[test]
fn rerunning_the_installer_after_a_reboot_replaces_the_old_pod() {
    let mac = Mac::with_podman();
    mac.mark("machine", "16384\n");
    mac.mark("pod", "");
    let out = mac.install(&mac.repo("project"), &["--skip-model-pull"]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn nanna_works_after_a_reboot_left_the_machine_stopped() {
    let mac = Mac::running();
    let repo = mac.repo("project");
    mac.installed(&repo);
    std::fs::remove_file(mac.path("state/running")).unwrap();
    mac.mark("podman.log", "");
    let out = mac.nanna(&repo).arg("init").output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        mac.call_index(&["machine", "start"]).is_some(),
        "{:?}",
        mac.calls()
    );
}

#[test]
fn nanna_finds_podman_when_launched_without_the_brew_directory_on_path() {
    let mac = Mac::running();
    let repo = mac.repo("project");
    mac.installed(&repo);
    let out = mac
        .nanna(&repo)
        .arg("init")
        .env("PATH", mac.path("tools"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

fn symlinked_project(mac: &Mac) -> PathBuf {
    mac.repo("private/project");
    symlink(mac.path("private"), mac.path("link")).unwrap();
    mac.path("link").join("project")
}

#[test]
fn the_working_directory_exists_in_the_container_when_reached_through_a_symlink() {
    let mac = Mac::running();
    let linked = symlinked_project(&mac);
    mac.installed(&mac.home);
    let out = mac.nanna(&linked).arg("init").output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let run = mac.last_run();
    let workdir = run.values("-w").next().expect("no -w").to_string();
    run.assert_reachable(&workdir);
}

#[test]
fn a_repo_path_through_a_symlink_exists_in_the_container() {
    let mac = Mac::running();
    let linked = symlinked_project(&mac);
    mac.installed(&mac.home);
    let out = mac
        .nanna(&mac.home)
        .args(["delegate", "--repo-path"])
        .arg(&linked)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    mac.last_run().assert_reachable(linked.to_str().unwrap());
}

#[test]
fn a_state_file_through_a_symlink_is_mounted_from_its_physical_directory() {
    let mac = Mac::running();
    std::fs::create_dir_all(mac.path("private/state")).unwrap();
    symlink(mac.path("private"), mac.path("link")).unwrap();
    mac.installed(&mac.home);
    let queue = mac.path("link").join("state/queue.jsonl");
    let out = mac
        .nanna(&mac.home)
        .arg("init")
        .env("NANNA_QUEUE_PATH", &queue)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    mac.last_run()
        .assert_reachable(queue.parent().unwrap().to_str().unwrap());
}

#[test]
fn a_localhost_ollama_url_points_at_the_mac_not_the_vm() {
    let mac = Mac::running();
    let repo = mac.repo("project");
    mac.installed(&repo);
    for url in ["http://localhost:4567", "http://127.0.0.1:4567"] {
        let out = mac
            .nanna(&repo)
            .arg("health")
            .env("NANNA_OLLAMA_URL", url)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(
            mac.ollama_url_in_container().as_deref(),
            Some("http://host.containers.internal:4567"),
            "{url}"
        );
    }
}

#[test]
fn without_a_pod_nanna_reaches_the_macs_own_ollama() {
    let mac = Mac::running();
    let repo = mac.repo("project");
    let out = mac.install(&repo, &["--no-start"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = mac.nanna(&repo).arg("health").output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        mac.ollama_url_in_container().as_deref(),
        Some("http://host.containers.internal:11434"),
        "--network=host is the VM's network on macOS"
    );
}

#[test]
fn on_linux_a_localhost_ollama_url_is_left_alone() {
    let mac = Mac::running();
    mac.shim(
        "uname",
        "#!/bin/sh\ncase \"$1\" in -m) echo x86_64 ;; *) echo Linux ;; esac\n",
    );
    mac.shim(
        "grep",
        &format!(
            "#!/bin/sh\ncase \"$*\" in *microsoft*) exit 1 ;; esac\nexec '{}' \"$@\"\n",
            on_path("grep").display()
        ),
    );
    let repo = mac.repo("project");
    let out = mac.install(&repo, &["--no-start"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = mac
        .nanna(&repo)
        .arg("health")
        .env("NANNA_OLLAMA_URL", "http://localhost:4567")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        mac.ollama_url_in_container().as_deref(),
        Some("http://localhost:4567")
    );
}

#[test]
fn a_home_and_repository_with_spaces_survive_install_and_run() {
    let mut mac = Mac::running();
    mac.home = mac.path("Jane Q Public");
    std::fs::create_dir_all(&mac.home).unwrap();
    let repo = mac.repo("My Projects/demo app");
    mac.installed(&repo);
    let out = mac
        .nanna(&repo)
        .args(["delegate", "--description", "two words", "--repo-path"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let run = mac.last_run();
    run.assert_reachable(repo.to_str().unwrap());
    run.assert_reachable(mac.home.join(".config/nanna").to_str().unwrap());
    assert!(run.0.iter().any(|a| a == "two words"), "{:?}", run.0);
}

#[test]
fn nanna_runs_under_strict_mode_with_no_arguments_and_no_settings() {
    let mac = Mac::running();
    let repo = mac.repo("project");
    mac.installed(&repo);
    let out = mac.nanna(&mac.home).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(mac.last_run().0.last().unwrap(), "/bin/nanna");
}

#[test]
fn neither_script_uses_syntax_or_flags_that_macos_lacks() {
    let mac = Mac::running();
    mac.installed(&mac.repo("project"));
    let banned = [
        "mapfile",
        "readarray",
        "declare -A",
        "local -A",
        "local -n",
        "declare -n",
        ",,}",
        "^^}",
        "|&",
        ";;&",
        "&>>",
        "coproc ",
        "[[ -v ",
        "grep -P",
        "sed -r",
        "sed -i ",
        "readlink -f",
        "stat -c",
        "date -d",
        "xargs -r",
        "realpath ",
        "sha256sum",
        "timeout ",
    ];
    for script in [install_script(), mac.wrapper()] {
        let body = std::fs::read_to_string(&script).unwrap();
        for (number, line) in body.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with('#') || code.contains("printf '") {
                continue;
            }
            for construct in banned {
                let used = code.starts_with(construct)
                    || code.contains(&format!(" {construct}"))
                    || code.contains(&format!("({construct}"))
                    || (!construct.starts_with(char::is_alphabetic) && code.contains(construct));
                assert!(
                    !used,
                    "{}:{}: `{construct}` does not work on macOS: {line}",
                    script.display(),
                    number + 1
                );
            }
        }
    }
}

#[test]
fn a_small_mac_gets_a_machine_that_leaves_room_for_macos_and_is_told_the_model_will_not_fit() {
    let mac = Mac::with_podman();
    mac.shim("sysctl", "#!/bin/sh\necho 8589934592\n");
    let out = mac.install(&mac.repo("project"), &[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("--model"), "{}", text(&out));
    assert!(mac.machine_memory_mib() <= 6144);
    assert_eq!(
        mac.call_index(&["exec", "ollama-service", "ollama", "pull"]),
        None
    );
    mac.installed(&mac.repo("project"));
}

#[test]
fn a_repo_subdirectory_through_a_symlink_brings_its_repository_root_with_it() {
    let mac = Mac::running();
    let linked = symlinked_project(&mac);
    mac.installed(&mac.home);
    let out = mac
        .nanna(&mac.home)
        .args(["delegate", "--repo-path"])
        .arg(linked.join("src"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let run = mac.last_run();
    run.assert_reachable(linked.to_str().unwrap());
    run.assert_reachable(linked.join("src").to_str().unwrap());
}

#[test]
fn a_symlink_pointing_into_a_repo_subdirectory_exists_in_the_container() {
    let mac = Mac::running();
    let repo = mac.repo("project");
    symlink(repo.join("src"), mac.path("shortcut")).unwrap();
    mac.installed(&mac.home);
    let shortcut = mac.path("shortcut");
    let out = mac
        .nanna(&mac.home)
        .args(["delegate", "--repo-path"])
        .arg(&shortcut)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    mac.last_run().assert_reachable(shortcut.to_str().unwrap());
}
