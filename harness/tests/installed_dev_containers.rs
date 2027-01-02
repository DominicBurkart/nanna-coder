#![cfg(unix)]

use nanna::dev_image::{image_tag, repository_id, NIX_IMAGE};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const ID: &str = "00000000000000000000000000000001";
const IMAGE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const OTHER_IMAGE: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const STORE_PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-image-demo.json";
const ROOTLESS: &str = "true [cpu io memory pids]\n";

const ASK: &str = r#"
ask() {
  until [ -p "$CHANNEL/requests" ]; do sleep 0.05; done
  printf '%s\n' "$1" >"$CHANNEL/requests"
}
answer_to() {
  until [ -e "$CHANNEL/reply-$1" ]; do sleep 0.05; done
  cat "$CHANNEL/reply-$1"
}
"#;

struct Host {
    root: tempfile::TempDir,
    wrapper: PathBuf,
    repo: PathBuf,
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path, mode).unwrap();
}

impl Host {
    fn new() -> Self {
        Self::on("Linux")
    }

    fn on(system: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let wrapper = base.join("home/.local/bin/nanna");
        let repo = base.join("home/project");
        for dir in [
            "shim",
            "home",
            "tmp",
            "state/containers",
            "state/volumes",
            "state/images",
            "state/channel",
        ] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        let podman = include_str!("fixtures/installed/podman.sh");
        executable(&base.join("shim/podman"), podman);
        let uname = "#!/bin/sh\ncase \"$1\" in -m) echo x86_64 ;; *) echo SYSTEM ;; esac\n";
        executable(&base.join("shim/uname"), &uname.replace("SYSTEM", system));
        let host = Self {
            root,
            wrapper,
            repo,
        };
        host.write("state/info", ROOTLESS);
        host.write("state/store-path", &format!("{STORE_PATH}\n"));
        host.write("state/exported", &format!("{IMAGE}\n"));
        host.write("state/loaded", &format!("Loaded image: sha256:{IMAGE}\n"));
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
        let installed = host
            .command("bash")
            .arg(script)
            .args(["--no-pull", "--no-start", "--yes", "--no-claude-mcp"])
            .output()
            .unwrap();
        assert!(installed.status.success(), "{installed:?}");
        host.git_repo();
        host.write("state/log", "");
        host
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(rel)
    }

    fn write(&self, rel: &str, body: &str) {
        std::fs::write(self.path(rel), body).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap_or_default()
    }

    fn command(&self, program: &str) -> Command {
        let inherited = std::env::var_os("PATH").unwrap();
        let shim = std::iter::once(self.path("shim"));
        let path = std::env::join_paths(shim.chain(std::env::split_paths(&inherited)));
        let mut command = Command::new(program);
        command
            .current_dir(self.path("home"))
            .env_clear()
            .env("PATH", path.unwrap())
            .env("HOME", self.path("home"))
            .env("TMPDIR", self.path("tmp"))
            .env("PODMAN_STATE", self.path("state"))
            .env("NANNA_SKIP_PODMAN_MACHINE", "1")
            .stdin(Stdio::null());
        command
    }

    fn git(&self, args: &[&str]) -> String {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let out = self
            .command("git")
            .current_dir(&self.repo)
            .args(identity)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit(&self) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "x"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn git_repo(&self) {
        std::fs::create_dir_all(self.repo.join(".devcontainer")).unwrap();
        std::fs::write(self.repo.join(".devcontainer/devcontainer.json"), "{}").unwrap();
        std::fs::write(self.repo.join("flake.nix"), "{}").unwrap();
        self.git(&["init", "-q"]);
        self.commit();
    }

    fn tag(&self, commit: &str) -> String {
        let git_dir = self.repo.join(".git").canonicalize().unwrap();
        image_tag(&repository_id(&git_dir), commit)
    }

    fn built(&self, commit: &str, id: &str) {
        let file = self.tag(commit).replace(['/', ':'], "_");
        self.write(&format!("state/images/{file}"), id);
    }

    fn task(&self, body: &str) {
        self.write("state/task", &format!("{ASK}{body}"));
    }

    fn nanna(&self, args: &[&str]) -> Command {
        let mut command = self.command("bash");
        command
            .current_dir(&self.repo)
            .arg(&self.wrapper)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn delegate(&self, args: &[&str]) -> Output {
        let args = [&["delegate", "--identity", "implementer"], args].concat();
        self.nanna(&args).output().unwrap()
    }

    fn ready(body: &str) -> Self {
        let host = Self::new();
        let head = host.git(&["rev-parse", "HEAD"]);
        host.built(&head, IMAGE);
        host.task(body);
        host
    }

    fn names(&self, kind: &str) -> Vec<String> {
        let entries = std::fs::read_dir(self.path(&format!("state/{kind}"))).unwrap();
        entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn settled(&self) {
        let left = || [self.names("containers"), self.names("volumes")].concat();
        let started = Instant::now();
        while !left().is_empty() {
            let waited = started.elapsed();
            let log = self.read("state/log");
            assert!(waited < Duration::from_secs(60), "{:?} {log}", left());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn log(&self) -> Vec<String> {
        self.read("state/log").lines().map(String::from).collect()
    }

    fn calls(&self, needle: &str) -> Vec<String> {
        let mut log = self.log();
        log.retain(|line| line.contains(needle));
        log
    }

    fn checks(&self) -> Vec<String> {
        self.calls(" --entrypoint cargo ")
    }

    fn refusals(&self) -> usize {
        let dir = std::fs::read_dir(self.path("tmp")).unwrap();
        let logs = dir.map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap());
        logs.map(|log| log.matches("refused a malformed request").count())
            .sum()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn spawn_in_group(mut command: Command) -> Child {
    let default_signals = || {
        for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
        Ok(())
    };
    unsafe { command.pre_exec(default_signals) };
    command.process_group(0).spawn().unwrap()
}

fn signal(target: i32, signal: libc::c_int) {
    assert_eq!(unsafe { libc::kill(target, signal) }, 0);
}

fn pid(child: &Child) -> i32 {
    i32::try_from(child.id()).unwrap()
}

#[test]
fn a_well_formed_request_runs_cargo_in_the_frozen_image_and_is_answered() {
    let host = Host::ready(&format!(
        "ask '{ID} cargo-test nanna a::b'; answer_to {ID}; rm \"$CHANNEL/reply-{ID}\"\n\
         ask '{ID} cargo-build-release - -'; answer_to {ID}; rm \"$CHANNEL/reply-{ID}\"\n\
         ask '{ID} cargo-check nanna ignored'; answer_to {ID}\n"
    ));
    let out = host.delegate(&["--description", "x"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        text(&out.stdout),
        format!(
            "exit 101\nchecked {IMAGE} test --package nanna a::b\n\
             exit 101\nchecked {IMAGE} build --release\n\
             exit 101\nchecked {IMAGE} check --package nanna\n"
        )
    );
    host.settled();
    let run = &host.calls("/bin/nanna delegate")[0];
    let session = run.split("--name ").nth(1).unwrap();
    let session = session.split(' ').next().unwrap();
    assert!(
        run.contains(&format!(" -v {session}:/nanna-dev/{session} ")),
        "{run}"
    );
    assert_eq!(
        host.checks()[0],
        format!(
            "clean run --rm --name {session}-check --label nanna.session={session} \
             --pull=never --network=none --http-proxy=false --env-host=false \
             --userns=keep-id --cap-drop=all --security-opt no-new-privileges \
             --pids-limit=4096 --memory=8g --memory-swap=8g --timeout=1800 \
             --image-volume=ignore --tmpfs /tmp:rw,mode=1777 \
             -v {session}:/workspace:O -w /workspace/tree -e HOME=/tmp \
             -e CARGO_NET_OFFLINE=true --entrypoint cargo {IMAGE} test --package nanna a::b"
        )
    );
    let logs = || std::fs::read_dir(host.path("tmp")).unwrap().count();
    wait_until("an empty log was kept", || logs() == 0);
}

#[test]
fn hostile_lines_are_refused_and_start_nothing() {
    let long = "a".repeat(3000);
    let lines = [
        format!("{ID} cargo-check --config=net.git-fetch-with-cli=true -"),
        format!("{ID} cargo-check -v/:/host -"),
        format!("{ID} cargo-check x --privileged"),
        format!("{ID} cargo-check $(touch${{IFS}}$CHANNEL/pwned) -"),
        format!("{ID} run docker.io/library/alpine -"),
        "../../../etc/x cargo-check - -".to_string(),
        format!("{ID} cargo-check x;touch$IFS$CHANNEL/pwned -"),
        format!("{ID} cargo-check"),
        format!("{ID} cargo-check - - -"),
        format!("{ID} cargo-test - --nocapture"),
        format!("{ID} cargo-test - a|b"),
        format!("{ID}  cargo-check - -"),
        format!("{ID} cargo-run - -"),
        format!("{ID} cargo-check - -\r"),
        String::new(),
        long,
    ];
    let quoted: String = lines.iter().map(|l| format!("ask '{l}'\n")).collect();
    let host = Host::ready(&format!(
        "{quoted}ask '{ID} cargo-check nosuchpkg -'; answer_to {ID}; ls \"$CHANNEL\"\n"
    ));
    let out = host.delegate(&["--description", "x"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!text(&out.stdout).contains("pwned"), "{out:?}");
    host.settled();
    let checks = host.checks();
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert!(checks[0].ends_with(" check --package nosuchpkg"));
    assert_eq!(host.refusals(), lines.len() - 1 + 3000_usize.div_ceil(256));
    let runs = host.calls(" run ").len();
    assert_eq!(runs, 2, "{:?}", host.log());
}

#[test]
fn a_flood_of_refusals_does_not_fill_the_log() {
    let host = Host::ready(&format!(
        "i=0; while [ $i -lt 300 ]; do echo bad; i=$((i+1)); done >\"$S/flood\"\n\
         until [ -p \"$CHANNEL/requests\" ]; do sleep 0.05; done\n\
         cat \"$S/flood\" >\"$CHANNEL/requests\"\nask '{ID} cargo-check - -'; answer_to {ID}\n"
    ));
    let mut command = host.nanna(&["delegate", "--description", "x"]);
    let out = command.env("S", host.path("state")).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    host.settled();
    assert_eq!(host.refusals(), 100);
}

#[test]
fn the_log_is_a_new_private_file_that_no_planted_symlink_redirects() {
    let host = Host::ready(&format!(
        "ask bad; ask '{ID} cargo-check - -'; answer_to {ID}\n"
    ));
    host.write("victim", "");
    let state = host.path("home/.local/state");
    for planted in ["nanna/dev-check.log", "nanna-dev-check.log"] {
        std::os::unix::fs::symlink(host.path("victim"), state.join(planted)).unwrap();
    }
    let mut command = host.nanna(&["delegate", "--description", "x"]);
    command.env("NANNA_QUEUE_PATH", state.join("queue.jsonl"));
    assert!(command.output().unwrap().status.success());
    host.settled();
    assert_eq!(host.read("victim"), "");
    assert_eq!(host.refusals(), 1);
    let log = std::fs::read_dir(host.path("tmp")).unwrap().next().unwrap();
    let metadata = log.unwrap().metadata().unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let mounted = host.calls("/bin/nanna delegate")[0].clone();
    let tmp = host.path("tmp").display().to_string();
    assert!(!mounted.contains(&format!("-v {tmp}:")), "{mounted}");
}

#[test]
fn only_the_nanna_container_gets_a_token() {
    let host = Host::ready(&format!("ask '{ID} cargo-check - -'; answer_to {ID}\n"));
    for args in [
        &["delegate", "--description", "x"][..],
        &["dev-image", "build", "--commit", "HEAD~0"],
    ] {
        let mut command = host.nanna(args);
        command.env("GITHUB_TOKEN", "canary-token");
        command.env("NANNA_SECRET", "canary-token");
        assert!(command.output().unwrap().status.success());
        host.settled();
        for image in host.names("images") {
            std::fs::remove_file(host.path("state/images").join(image)).unwrap();
        }
    }
    let saw = |needle: &str| {
        let calls = host.calls(needle);
        assert!(!calls.is_empty(), "{needle}");
        calls.iter().all(|call| call.starts_with("canary "))
    };
    assert!(saw(" /bin/nanna delegate"));
    for call in host.log() {
        let nanna = call.contains(" /bin/nanna delegate");
        let container = ["run", "exec", "load", "tag"];
        let verb = call.split(' ').nth(1).unwrap();
        let expected = if nanna { "canary" } else { "clean" };
        if container.contains(&verb) {
            assert!(call.starts_with(expected), "{call}");
        }
        assert!(nanna || !call.contains("TOKEN"), "{call}");
    }
    assert_eq!(host.calls(" --entrypoint /tools/").len(), 1);
}

#[test]
fn two_sessions_on_one_repository_are_served_apart() {
    let host = Host::ready(&format!(
        "until [ \"$(ls \"$CHANNEL/..\" | wc -l)\" -eq 2 ]; do sleep 0.05; done\n\
         ask '{ID} cargo-check - -'; answer_to {ID}\n"
    ));
    let first = host.nanna(&["delegate", "--description", "1"]).spawn();
    let second = host.nanna(&["delegate", "--description", "2"]).spawn();
    for child in [first, second] {
        let out = child.unwrap().wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(text(&out.stdout).contains("exit 101"), "{out:?}");
    }
    host.settled();
    let volumes: std::collections::BTreeSet<String> = host
        .checks()
        .iter()
        .map(|run| run.split(" -v ").nth(1).unwrap().to_string())
        .collect();
    assert_eq!(volumes.len(), 2);
}

#[test]
fn a_signalled_delegate_finishes_its_task_and_leaves_nothing() {
    for group in [false, true] {
        let host = Host::ready(&format!(
            "ask '{ID} cargo-check - -'; answer_to {ID} >/dev/null\n\
             touch \"$CHANNEL/../../ready\"\n\
             until [ -e \"$CHANNEL/../../go\" ]; do sleep 0.05; done\n"
        ));
        let child = spawn_in_group(host.nanna(&["delegate", "--description", "x"]));
        wait_until("no answer", || host.path("state/ready").exists());
        let target = if group { -pid(&child) } else { pid(&child) };
        signal(target, libc::SIGTERM);
        host.write("state/go", "");
        child.wait_with_output().unwrap();
        host.settled();
    }
}

#[test]
fn a_check_still_running_when_the_task_ends_is_removed() {
    let host = Host::ready(&format!(
        "ask '{ID} cargo-test - -'\n\
         until [ -e \"$CHANNEL/../../hanging\" ]; do sleep 0.05; done\n"
    ));
    host.write("state/hang-cargo", "");
    assert!(host.delegate(&["--description", "x"]).status.success());
    host.settled();
    assert!(!host.calls(" rm -f -t 0 nanna-dev-").is_empty());
}

#[test]
fn a_nanna_container_that_never_starts_leaves_no_volume() {
    let host = Host::ready("");
    host.write("state/refuse-start", "");
    let out = host.delegate(&["--description", "x"]);
    assert_eq!(out.status.code(), Some(125));
    host.settled();
    assert!(host.checks().is_empty());
}

fn without_cargo(host: &Host, out: &Output) {
    assert!(out.status.success(), "{out:?}");
    let run = host.calls("/bin/nanna delegate").pop().unwrap();
    assert!(run.contains(" -e NANNA_DEV_CHECK_COMMIT= "), "{run}");
    assert!(!run.contains("nanna-dev"), "{run}");
    assert!(host.calls(" volume create ").is_empty());
    assert!(!host.calls("dev-image").iter().any(|l| l.contains(" run ")));
}

#[test]
fn without_a_current_image_the_task_runs_and_the_build_command_is_named() {
    let host = Host::ready("");
    let built = host.git(&["rev-parse", "HEAD"]);
    std::fs::write(host.repo.join("new"), "").unwrap();
    host.commit();
    let out = host.delegate(&["--description", "x"]);
    without_cargo(&host, &out);
    let said = text(&out.stderr);
    let hint = "nanna dev-image build --commit HEAD\n";
    assert!(said.contains(hint), "{said}");
    let repo = host.repo.to_str().unwrap();
    let mut elsewhere = host.nanna(&["delegate", "--repo-path", repo]);
    let out = elsewhere.current_dir(host.path("home")).output().unwrap();
    let hint = format!("nanna dev-image build --commit HEAD --repo-path {repo}\n");
    assert!(text(&out.stderr).contains(&hint), "{out:?}");
    let out = host.delegate(&["--branch", &built]);
    assert_eq!(text(&out.stderr), "");
    host.settled();
}

#[test]
fn a_repository_without_a_dev_container_is_not_nagged() {
    let host = Host::ready("");
    for path in [".devcontainer", "flake.nix"] {
        host.git(&["rm", "-rq", path]);
        host.commit();
        let out = host.delegate(&["--description", "x"]);
        without_cargo(&host, &out);
        assert_eq!(text(&out.stderr), "");
    }
    for branch in ["nosuch", "--help"] {
        let out = host.delegate(&["--branch", branch]);
        without_cargo(&host, &out);
    }
}

#[test]
fn a_podman_that_cannot_limit_a_rootless_container_serves_nothing() {
    for info in [
        "false [cpu io memory pids]\n",
        "true [cpu io]\n",
        "true [memory]\n",
        "",
    ] {
        let host = Host::ready("");
        host.write("state/info", info);
        let out = host.delegate(&["--description", "x"]);
        without_cargo(&host, &out);
        let said = text(&out.stderr);
        assert!(said.contains("no cargo tools"), "{said}");
    }
}

#[test]
fn a_branch_is_checked_with_its_own_image() {
    let host = Host::ready(&format!("ask '{ID} cargo-check - -'; answer_to {ID}\n"));
    host.git(&["branch", "old"]);
    std::fs::write(host.repo.join("new"), "").unwrap();
    host.built(&host.commit(), OTHER_IMAGE);
    for (args, image) in [
        (&["--branch", "old"][..], IMAGE),
        (&["--branch=old"], IMAGE),
        (&["-b", "old"], IMAGE),
        (&["-bold"], IMAGE),
        (&["-b=old"], IMAGE),
        (&["--description", "old"], OTHER_IMAGE),
    ] {
        let out = host.delegate(args);
        assert!(text(&out.stdout).contains(image), "{args:?} {out:?}");
        host.settled();
    }
}

#[test]
fn a_caller_cannot_set_the_channel() {
    let host = Host::ready("");
    for args in [&["delegate"][..], &["mcp-serve"]] {
        let mut command = host.nanna(args);
        command.env("NANNA_DEV_CHECK_WORKTREE", "/x");
        command.env("NANNA_DEV_CHECK_CHANNEL", "/x");
        command.output().unwrap();
    }
    let served = &host.calls("/bin/nanna mcp-serve")[0];
    for name in ["WORKTREE", "CHANNEL"] {
        assert!(!served.contains(&format!("-e NANNA_DEV_CHECK_{name} ")));
    }
    assert!(!served.contains("/x"), "{served}");
    let run = &host.calls("/bin/nanna delegate")[0];
    assert!(!run.contains("-e NANNA_DEV_CHECK_WORKTREE "), "{run}");
    host.settled();
}

#[test]
fn a_mac_gets_no_flag_that_its_remote_podman_lacks() {
    let host = Host::on("Darwin");
    assert!(build(&host).status.success());
    host.task(&format!("ask '{ID} cargo-check - -'; answer_to {ID}\n"));
    let out = host.delegate(&["--description", "x"]);
    assert!(text(&out.stdout).contains("exit 101"), "{out:?}");
    host.settled();
    assert!(host.calls("--env-host").is_empty(), "{:?}", host.log());
    assert_eq!(host.checks().len(), 1);
}

fn build(host: &Host) -> Output {
    let args = ["dev-image", "build", "--commit", "HEAD"];
    host.nanna(&args).output().unwrap()
}

#[test]
fn building_an_image_prints_its_id_and_gives_it_the_tag_delegate_looks_for() {
    let host = Host::new();
    let out = build(&host);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), format!("{IMAGE}\n"));
    host.settled();
    let head = host.git(&["rev-parse", "HEAD"]);
    let tag = host.tag(&head);
    assert_eq!(host.calls(" tag "), [format!("clean tag {IMAGE} {tag}")]);

    let runs = host.calls(" run ");
    let common = host.repo.join(".git").display().to_string();
    let stage = &runs[0];
    assert!(stage.contains(&format!(" -v {common}:/repository:ro ")));
    assert!(stage.contains(" --network=none --cap-drop=all "));
    assert!(stage.contains(&format!(" --commit {head} ")));
    for run in &runs[1..] {
        assert!(!run.contains(&common), "{run}");
    }
    for run in &runs {
        assert!(run.contains(" --http-proxy=false --env-host=false "));
        assert!(run.contains(" --security-opt no-new-privileges "));
        assert!(!run.contains("podman.sock") && !run.contains("--privileged"));
    }
    let networked: Vec<bool> = runs
        .iter()
        .map(|run| !run.contains(" --network=none "))
        .collect();
    assert_eq!(networked, [false, false, true, true, false, false, false]);
    for at in [2, 3, 4, 6] {
        assert!(runs[at].contains(&format!(" {NIX_IMAGE} ")), "{}", runs[at]);
    }
    let store = format!("-{}:/nix ", tag.split(['/', ':']).nth(2).unwrap());
    assert!(runs[3].contains(&store), "{}", runs[3]);

    let again = build(&host);
    assert_eq!(text(&again.stdout), format!("{IMAGE}\n"));
    assert!(text(&again.stderr).contains("already built"));
    assert_eq!(host.calls(" run ").len(), runs.len());
}

#[test]
fn a_failing_build_step_says_so_and_leaves_nothing() {
    for step in [
        "stage",
        "script",
        "tools",
        "build",
        "export",
        "check",
        "load",
        "tag",
        "volume-src",
        "volume-out",
    ] {
        let host = Host::new();
        host.write(&format!("state/fail-{step}"), "");
        let out = build(&host);
        assert_eq!(out.status.code(), Some(1), "{step} {out:?}");
        assert!(out.stdout.is_empty(), "{step} {out:?}");
        host.settled();
        assert!(host.names("images").is_empty(), "{step}");
    }
}

#[test]
fn an_image_that_is_not_the_checked_one_is_never_tagged() {
    for (file, body) in [
        ("store-path", "/nix/store/x --volume=/:/host\n"),
        ("store-path", "one\ntwo\n"),
        ("exported", "sha256:zz\n"),
        ("loaded", "Loaded image: localhost/other:latest\n"),
    ] {
        let host = Host::new();
        host.write(&format!("state/{file}"), body);
        let out = build(&host);
        assert_eq!(out.status.code(), Some(1), "{body} {out:?}");
        assert!(host.calls(" tag ").is_empty());
        host.settled();
    }
}

#[test]
fn an_interrupted_build_leaves_nothing() {
    for (step, sent, group, code) in [
        ("stage", libc::SIGTERM, false, 143),
        ("build", libc::SIGTERM, true, 143),
        ("build", libc::SIGINT, false, 130),
        ("load", libc::SIGHUP, false, 129),
    ] {
        let host = Host::new();
        host.write(&format!("state/hang-{step}"), "");
        let args = ["dev-image", "build", "--commit", "HEAD"];
        let child = spawn_in_group(host.nanna(&args));
        wait_until("the step never ran", || {
            !host.read("state/hanging").is_empty()
        });
        signal(if group { -pid(&child) } else { pid(&child) }, sent);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{step} {out:?}");
        assert!(host.names("containers").is_empty(), "{step}");
        assert!(host.names("volumes").is_empty(), "{step}");
    }
}

#[test]
fn the_build_command_reads_its_arguments_like_nanna_does() {
    let host = Host::new();
    let repo = host.repo.to_str().unwrap();
    let equals = format!("--repo-path={repo}");
    let mut command = host.nanna(&["dev-image", "build", "--commit=HEAD", &equals]);
    let out = command.current_dir(host.path("home")).output().unwrap();
    assert_eq!(text(&out.stdout), format!("{IMAGE}\n"), "{out:?}");
    for args in [
        &["--commit", "nosuch", "--repo-path", repo][..],
        &["--commit", "--help"],
    ] {
        let args = [&["dev-image", "build"], args].concat();
        let out = host.nanna(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(text(&out.stderr).contains("no commit"), "{out:?}");
    }
    for args in [&["--help"][..], &["--commit"], &[]] {
        let args = [&["dev-image", "build"], args].concat();
        assert!(host.nanna(&args).output().unwrap().status.success());
        let run = host.calls(" run ").pop().unwrap();
        assert!(run.ends_with(&args.join(" ")), "{run}");
    }
}

#[test]
fn the_wrapper_builds_with_the_image_and_options_nanna_uses() {
    let wrapper = include_str!("../../scripts/install.sh");
    assert!(wrapper.contains(&format!("\nbuilder={NIX_IMAGE}\n")));
    let native = include_str!("../src/dev_image.rs");
    for word in [
        "nix-command flakes",
        "build-users-group",
        "accept-flake-config",
        "--no-write-lock-file",
        "--print-out-paths",
        "--no-link",
        "--insecure-policy",
        "#devContainerImage",
    ] {
        assert!(wrapper.contains(word) && native.contains(word), "{word}");
    }
}

const NEXT: &str = "00000000000000000000000000000002";
const LAST: &str = "00000000000000000000000000000003";

impl Host {
    fn serve(&self, args: &[&str]) -> Command {
        self.nanna(&[&["mcp-serve"], args].concat())
    }

    fn served_run(&self) -> String {
        self.calls("/bin/nanna mcp-serve").pop().unwrap()
    }

    fn serve_without_cargo(&self) -> String {
        let out = self.serve(&[]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "ran\n");
        self.settled();
        let run = self.served_run();
        assert!(run.contains(" -e NANNA_DEV_CHECK_COMMIT= "), "{run}");
        assert!(!run.contains("nanna-dev") && !run.contains("SLOTS"));
        run
    }
}

fn session_of(run: &str) -> String {
    let named = run.split("--name ").nth(1).unwrap();
    named.split(' ').next().unwrap().to_string()
}

#[test]
fn two_tasks_of_a_server_are_checked_at_once_in_their_own_volume_and_image() {
    let host = Host::new();
    let first = host.git(&["rev-parse", "HEAD"]);
    std::fs::write(host.repo.join("new"), "").unwrap();
    let second = host.commit();
    host.built(&first, IMAGE);
    host.write("state/hang-slow", "");
    host.task(&format!(
        "ask '{ID} image - - 1 {second}'; answer_to {ID}; rm \"$CHANNEL/reply-{ID}\"\n\
         touch \"$CHANNEL/../../asked\"\n\
         until [ -e \"$CHANNEL/../../go\" ]; do sleep 0.05; done\n\
         ask '{ID} image - - 1 {second}'; answer_to {ID}; rm \"$CHANNEL/reply-{ID}\"\n\
         ask '{ID} cargo-test - slow 0 {first}'\n\
         until [ -e \"$CHANNEL/../../hanging\" ]; do sleep 0.05; done\n\
         ask '{NEXT} cargo-check demo - 1 {second}'; answer_to {NEXT}\n\
         ls \"$CHANNEL\"\n\
         ask '{LAST} stop - - 0 {first}'; answer_to {LAST}; rm \"$CHANNEL/reply-{LAST}\"\n\
         answer_to {ID}\n\
         ask '{LAST} cargo-check - - 0 {second}'; answer_to {LAST}\n"
    ));
    let child = host.serve(&[]).spawn().unwrap();
    wait_until("the image was not looked up", || {
        host.path("state/asked").exists()
    });
    host.built(&second, OTHER_IMAGE);
    host.write("state/go", "");
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        text(&out.stdout),
        format!(
            "exit 1\n\nexit 0\n\n\
             exit 101\nchecked {OTHER_IMAGE} check --package demo\n\
             reply-{NEXT}\nrequests\n\
             exit 0\n\n\
             exit 137\nchecked {IMAGE} test slow\n\
             exit 101\nchecked {OTHER_IMAGE} check\n"
        )
    );
    host.settled();
    let run = host.served_run();
    let session = session_of(&run);
    for slot in 0..2 {
        let mount = format!(" -v {session}-{slot}:/nanna-dev/{session}/{slot} ");
        assert!(run.contains(&mount), "{run}");
    }
    let checks = host.checks();
    let slots = [0, 1, 0];
    assert_eq!(checks.len(), slots.len(), "{checks:?}");
    for (check, slot) in checks.iter().zip(slots) {
        let start = format!(
            "clean run --rm --name {session}-{slot}-check --label nanna.session={session} \
             --pull=never --network=none --http-proxy=false --env-host=false \
             --userns=keep-id --cap-drop=all --security-opt no-new-privileges \
             --pids-limit=4096 --memory=8g --memory-swap=8g --timeout=1800 \
             --image-volume=ignore --tmpfs /tmp:rw,mode=1777 \
             -v {session}-{slot}:/workspace:O -w /workspace/tree "
        );
        assert!(check.starts_with(&start), "{check}");
        assert_eq!(check.matches(" -v ").count(), 1, "{check}");
    }
}

#[test]
fn a_second_check_in_a_slot_waits_for_the_first() {
    let host = Host::new();
    let head = host.git(&["rev-parse", "HEAD"]);
    host.built(&head, IMAGE);
    host.task(&format!(
        "ask '{ID} cargo-check - - 0 {head}'\nask '{NEXT} cargo-build - - 0 {head}'\n\
         answer_to {NEXT}; answer_to {ID}\n"
    ));
    let out = host.serve(&[]).output().unwrap();
    let answers = format!("exit 101\nchecked {IMAGE} build\nexit 101\nchecked {IMAGE} check\n");
    assert_eq!(text(&out.stdout), answers);
    host.settled();
}

#[test]
fn a_server_refuses_a_hostile_slot_or_commit() {
    let host = Host::new();
    let head = host.git(&["rev-parse", "HEAD"]);
    host.built(&head, IMAGE);
    let upper = "A".repeat(40);
    let refused = [
        format!("{ID} cargo-check - -"),
        format!("{ID} cargo-check - - {head}"),
        format!("{ID} cargo-check - - 2 {head}"),
        format!("{ID} cargo-check - - 00 {head}"),
        format!("{ID} cargo-check - - 08 {head}"),
        format!("{ID} cargo-check - - -1 {head}"),
        format!("{ID} cargo-check - - 100 {head}"),
        format!("{ID} cargo-check - - 0/../1 {head}"),
        format!("{ID} cargo-check - - a[$(touch$IFS$CHANNEL/pwned)] {head}"),
        format!("{ID} cargo-check - - 0 {}", &head[..39]),
        format!("{ID} cargo-check - - 0 {head}0"),
        format!("{ID} cargo-check - - 0 {upper}"),
        format!("{ID} cargo-check - - 0 latest"),
        format!("{ID} cargo-check - - 0 {head} --privileged"),
        format!("{ID} cargo-check - - 0 {head}@sha256:0"),
        format!("{ID} image - - 2 {head}"),
        format!("{ID} stop - -"),
        format!("{ID} run - - 0 {head}"),
    ];
    let quoted: String = refused.iter().map(|l| format!("ask '{l}'\n")).collect();
    let unknown = "0".repeat(40);
    host.task(&format!(
        "{quoted}ask '{ID} cargo-check - - 0 {unknown}'; answer_to {ID}; ls \"$CHANNEL\"\n"
    ));
    let out = host.serve(&[]).output().unwrap();
    let gone = "exit 125\nthe dev container image is gone\n";
    let listed = format!("{gone}reply-{ID}\nrequests\n");
    assert_eq!(text(&out.stdout), listed);
    host.settled();
    assert!(host.checks().is_empty(), "{:?}", host.checks());
    assert_eq!(host.refusals(), refused.len());
}

#[test]
fn a_delegate_refuses_what_only_a_server_may_ask() {
    let commit = "0".repeat(40);
    let host = Host::ready(&format!(
        "ask '{ID} cargo-check - - 0 {commit}'; ask '{ID} image - - 0 {commit}'\n\
         ask '{ID} image - -'; ask '{ID} stop - -'\n\
         ask '{ID} cargo-check - -'; answer_to {ID}\n"
    ));
    assert!(host.delegate(&["--description", "x"]).status.success());
    host.settled();
    assert_eq!(host.refusals(), 4);
    assert_eq!(host.checks().len(), 1);
}

#[test]
fn a_check_that_will_not_stop_is_reported() {
    let host = Host::new();
    let head = host.git(&["rev-parse", "HEAD"]);
    host.built(&head, IMAGE);
    host.write("state/hang-cargo", "");
    host.task(&format!(
        "ask '{ID} cargo-check - - 0 {head}'\n\
         until [ -e \"$CHANNEL/../../hanging\" ]; do sleep 0.05; done\n\
         touch \"$CHANNEL/../../fail-rm\"\n\
         ask '{NEXT} stop - - 0 {head}'; answer_to {NEXT}; rm \"$CHANNEL/../../fail-rm\"\n"
    ));
    let out = host.serve(&[]).output().unwrap();
    let said = "exit 1\nthe check in slot 0 did not stop\n";
    assert_eq!(text(&out.stdout), said);
    host.settled();
}

#[test]
fn the_protocol_stream_carries_only_what_the_server_writes() {
    let host = Host::ready("cat\n");
    host.write("state/greedy", "");
    let mut command = host.serve(&["--model", "gemma4:e4b"]);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    let sent = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n".repeat(50);
    let mut stdin = child.stdin.take().unwrap();
    std::io::Write::write_all(&mut stdin, sent.as_bytes()).unwrap();
    wait_until("the server did not start", || {
        !host.calls("/bin/nanna mcp-serve").is_empty()
    });
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert_eq!(text(&out.stdout), sent);
    assert_eq!(text(&out.stderr), "");
    host.settled();
}

#[test]
fn a_client_that_leaves_or_kills_the_server_leaves_nothing() {
    for killed in [None, Some(false), Some(true)] {
        let host = Host::new();
        let head = host.git(&["rev-parse", "HEAD"]);
        host.built(&head, IMAGE);
        host.write("state/hang-cargo", "");
        host.task(&format!("ask '{ID} cargo-test - - 1 {head}'\ncat\n"));
        let mut command = host.serve(&[]);
        command.stdin(Stdio::piped());
        let mut child = spawn_in_group(command);
        wait_until("no check ran", || !host.read("state/hanging").is_empty());
        if let Some(group) = killed {
            let target = if group { -pid(&child) } else { pid(&child) };
            signal(target, libc::SIGKILL);
        }
        drop(child.stdin.take());
        if killed.is_some() {
            child.wait().unwrap();
        }
        host.settled();
        child.wait().unwrap();
    }
}

#[test]
fn a_server_that_cannot_check_still_runs_its_tasks_and_says_why() {
    let limits = Host::ready("echo ran");
    limits.write("state/info", "false []\n");
    let run = limits.serve_without_cargo();
    let why = "-e NANNA_DEV_CHECK_NOTE=podman here cannot limit";
    assert!(run.contains(why), "{run}");
    let volumes = Host::ready("echo ran");
    volumes.write("state/fail-volume-1", "");
    let run = volumes.serve_without_cargo();
    let why = "-e NANNA_DEV_CHECK_NOTE=podman could not create a volume";
    assert!(run.contains(why), "{run}");
    assert_eq!(std::fs::read_dir(volumes.path("tmp")).unwrap().count(), 0);
    let outside = Host::ready("echo ran");
    std::fs::remove_dir_all(outside.repo.join(".git")).unwrap();
    let run = outside.serve_without_cargo();
    assert!(!run.contains("NANNA_DEV_CHECK_NOTE"), "{run}");
}

#[test]
fn a_server_gets_one_volume_for_each_task_it_runs_at_once() {
    let host = Host::ready("");
    let flag = "--max-concurrent-tasks";
    for (args, variable, expected) in [
        (&[][..], None, 2),
        (&[flag, "3"], Some("5"), 3),
        (&["--max-concurrent-tasks=1"], None, 1),
        (&[], Some("4"), 4),
        (&[flag, "x$(id)"], None, 2),
        (&[], Some("250"), 99),
    ] {
        let mut command = host.serve(args);
        if let Some(variable) = variable {
            command.env("NANNA_MAX_CONCURRENT_TASKS", variable);
        }
        assert!(command.output().unwrap().status.success());
        host.settled();
        let run = host.served_run();
        assert!(run.contains(&format!("-e NANNA_DEV_CHECK_SLOTS={expected} ")));
        assert_eq!(run.matches(":/nanna-dev/").count(), expected, "{run}");
    }
}

#[test]
fn a_server_started_before_the_first_commit_can_still_check() {
    let host = Host::ready("");
    std::fs::remove_dir_all(host.repo.join(".git")).unwrap();
    host.git(&["init", "-q"]);
    assert!(host.serve(&[]).output().unwrap().status.success());
    assert!(host.served_run().contains("NANNA_DEV_CHECK_SLOTS=2"));
    host.settled();
}
