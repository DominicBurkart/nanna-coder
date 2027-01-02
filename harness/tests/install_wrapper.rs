#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FAKE_PODMAN: &str = r#"#!/bin/sh
printf '%s\n' "$*" >>"$PODMAN_LOG"
[ "$1 $2" = "pod exists" ] && exit "${POD_EXISTS_EXIT:-1}"
exit 0
"#;

struct Host {
    root: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let host = Self {
            root: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(host.path("shim")).unwrap();
        std::fs::create_dir_all(host.path("home")).unwrap();
        let podman = host.path("shim/podman");
        std::fs::write(&podman, FAKE_PODMAN).unwrap();
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        host
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(rel)
    }

    fn command(&self, program: &Path, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        let path = std::env::join_paths(
            std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .filter(|dir| !dir.join("claude").exists()),
        )
        .unwrap()
        .into_string()
        .unwrap();
        command
            .current_dir(cwd)
            .env_clear()
            .env("PATH", format!("{}:{path}", self.path("shim").display()))
            .env("HOME", self.path("home"))
            .env("PODMAN_LOG", self.path("podman.log"))
            .env("NANNA_SKIP_PODMAN_MACHINE", "1");
        command
    }

    fn install(&self, cwd: &Path) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
        self.command(Path::new("bash"), cwd)
            .arg(script)
            .args(["--no-pull", "--no-start", "--yes", "--no-claude-mcp"])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("podman.log")).unwrap_or_default()
    }

    fn repo(&self, name: &str) -> PathBuf {
        let dir = self.path(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let ok = self
            .command(Path::new("git"), &dir)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        dir
    }

    fn last_run(&self) -> String {
        self.log()
            .lines()
            .rfind(|line| line.starts_with("run "))
            .unwrap()
            .to_string()
    }
}

#[test]
fn installing_writes_a_nanna_command_and_runs_init_in_the_current_repository() {
    let host = Host::new();
    let repo = host.repo("project");
    let out = host.install(&repo);
    assert!(out.status.success(), "{out:?}");

    let wrapper = host.path("home/.local/bin/nanna");
    assert_ne!(
        std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o111,
        0
    );
    let run = host.last_run();
    let repo = repo.display();
    assert!(run.contains(&format!("-v {repo}:{repo} ")), "{run}");
    assert!(run.contains(&format!("-w {repo} ")), "{run}");
    assert!(run.ends_with("/bin/nanna init"), "{run}");
}

#[test]
fn the_command_mounts_a_repository_named_by_argument_and_forwards_settings() {
    let host = Host::new();
    let here = host.repo("here");
    let other = host.repo("other");
    assert!(host.install(&here).status.success());

    let status = host
        .command(Path::new("bash"), &here)
        .arg(host.path("home/.local/bin/nanna"))
        .args(["delegate", "--repo-path"])
        .arg(&other)
        .env("NANNA_AUDIT_TIMEOUT_SECS", "900")
        .env("POD_EXISTS_EXIT", "0")
        .status()
        .unwrap();
    assert!(status.success());

    let run = host.last_run();
    let other = other.display();
    assert!(run.contains(&format!("-v {other}:{other} ")), "{run}");
    assert!(run.contains("-e NANNA_AUDIT_TIMEOUT_SECS "), "{run}");
    assert!(run.contains("-e NANNA_MODEL=gemma4:e4b "), "{run}");
    assert!(run.contains("--pod nanna-coder-pod "), "{run}");
}

#[test]
fn a_directory_outside_any_repository_is_not_mounted() {
    let host = Host::new();
    let out = host.install(&host.path("home"));
    assert!(out.status.success(), "{out:?}");
    let home = host.path("home");
    let home = home.display();
    assert!(!host.last_run().contains(&format!("-v {home}:{home} ")));
}

#[test]
fn a_piped_install_runs_to_the_end_when_the_container_reads_stdin() {
    let host = Host::new();
    let repo = host.repo("project");
    let greedy = FAKE_PODMAN.replace(
        "exit 0",
        "[ \"$1 $2 $3\" = \"run --rm -i\" ] && cat >/dev/null\nexit 0",
    );
    std::fs::write(host.path("shim/podman"), greedy).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
    let mut child = host
        .command(Path::new("bash"), &repo)
        .args(["-s", "--", "--no-pull", "--no-start", "--yes"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),
        &std::fs::read(script).unwrap(),
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(printed.contains("Nanna Coder installed"), "{printed}");
}

#[test]
fn claude_code_is_registered_through_its_own_command() {
    let host = Host::new();
    let repo = host.repo("project");
    for (name, body) in [
        (
            "claude",
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>\"$PODMAN_LOG\"\n",
        ),
        ("curl", "#!/bin/sh\nexit 0\n"),
        ("ss", "#!/bin/sh\nexit 0\n"),
        ("jq", "#!/bin/sh\nexit 127\n"),
    ] {
        let shim = host.path("shim").join(name);
        std::fs::write(&shim, body).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
    let out = host
        .command(Path::new("bash"), &repo)
        .arg(script)
        .args(["--no-pull", "--skip-model-pull", "--yes"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let wrapper = host.path("home/.local/bin/nanna");
    let added = format!(
        "mcp add --scope user nanna-coder -- {} mcp-serve --model gemma4:e4b",
        wrapper.display()
    );
    assert!(
        host.log().lines().any(|line| line == added),
        "{}",
        host.log()
    );
}

#[test]
fn an_existing_nanna_that_the_installer_did_not_write_is_left_alone() {
    let host = Host::new();
    let repo = host.repo("project");
    std::fs::create_dir_all(host.path("home/.local/bin")).unwrap();
    std::fs::write(host.path("home/.local/bin/nanna"), "mine\n").unwrap();
    let out = host.install(&repo);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(host.path("home/.local/bin/nanna")).unwrap(),
        "mine\n"
    );
}

fn pty() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut master = 0;
    let mut slave = 0;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

#[derive(Clone, Copy)]
struct Terminals {
    stdin: bool,
    stdout: bool,
    stderr: bool,
}

const ALL_TERMINALS: Terminals = Terminals {
    stdin: true,
    stdout: true,
    stderr: true,
};

fn run_attached(mut command: Command, terminals: Terminals) {
    let (master, slave) = pty();
    let stream = |terminal: bool| {
        if terminal {
            std::process::Stdio::from(slave.try_clone().unwrap())
        } else {
            std::process::Stdio::piped()
        }
    };
    command
        .stdin(stream(terminals.stdin))
        .stdout(stream(terminals.stdout))
        .stderr(stream(terminals.stderr));
    let status = command.status().unwrap();
    drop(master);
    assert!(status.success(), "{status:?}");
}

fn installed() -> (Host, PathBuf) {
    let host = Host::new();
    let repo = host.repo("project");
    let out = host.install(&repo);
    assert!(out.status.success(), "{out:?}");
    (host, repo)
}

fn wrapped(host: &Host, cwd: &Path, args: &[&str]) -> Command {
    let mut command = host.command(Path::new("bash"), cwd);
    command.arg(host.path("home/.local/bin/nanna")).args(args);
    command
}

fn allocates_a_terminal(run: &str) -> bool {
    run.split(' ').any(|word| word == "-t")
}

#[test]
fn a_caller_at_a_terminal_gets_a_terminal_in_the_container() {
    let (host, repo) = installed();
    run_attached(
        wrapped(&host, &repo, &["escalation", "resolve", "inc-1"]),
        ALL_TERMINALS,
    );
    let run = host.last_run();
    assert!(run.starts_with("run --rm -i -t "), "{run}");
    assert!(
        run.ends_with("/bin/nanna escalation resolve inc-1"),
        "{run}"
    );
}

#[test]
fn a_redirected_or_piped_stream_gets_no_terminal() {
    let (host, repo) = installed();
    for (stdin, stdout, stderr) in [
        (false, false, false),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        run_attached(
            wrapped(&host, &repo, &["delegate", "--patch"]),
            Terminals {
                stdin,
                stdout,
                stderr,
            },
        );
        let run = host.last_run();
        assert!(
            !allocates_a_terminal(&run),
            "{stdin} {stdout} {stderr}: {run}"
        );
    }
}

#[test]
fn mcp_serve_gets_no_terminal_even_when_started_at_one() {
    let (host, repo) = installed();
    run_attached(wrapped(&host, &repo, &["mcp-serve"]), ALL_TERMINALS);
    let run = host.last_run();
    assert!(run.ends_with("/bin/nanna mcp-serve"), "{run}");
    assert!(!allocates_a_terminal(&run), "{run}");
}

#[test]
fn an_agent_session_marker_reaches_the_container_at_a_terminal() {
    let (host, repo) = installed();
    let mut command = wrapped(&host, &repo, &["escalation", "resolve", "inc-1"]);
    command.env("NANNA_AGENT_SESSION", "task-1");
    run_attached(command, ALL_TERMINALS);
    let run = host.last_run();
    assert!(run.contains(" -e NANNA_AGENT_SESSION "), "{run}");
}

#[test]
fn an_install_from_a_terminal_runs_init_without_one() {
    let host = Host::new();
    let repo = host.repo("project");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
    let mut command = host.command(Path::new("bash"), &repo);
    command
        .arg(script)
        .args(["--no-pull", "--no-start", "--yes", "--no-claude-mcp"]);
    run_attached(
        command,
        Terminals {
            stdin: false,
            stdout: true,
            stderr: true,
        },
    );
    let run = host.last_run();
    assert!(run.ends_with("/bin/nanna init"), "{run}");
    assert!(!allocates_a_terminal(&run), "{run}");
}

fn pull_install(host: &Host, answer: Option<&str>) -> std::process::Output {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let repo = host.repo("project");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
    let mut command = host.command(Path::new("bash"), &repo);
    command
        .arg(script)
        .args(["--no-start", "--no-claude-mcp"])
        .stdin(std::process::Stdio::null());
    let terminal = answer.map(|answer| {
        let (master, slave) = pty();
        let mut master = std::fs::File::from(master);
        writeln!(master, "{answer}").unwrap();
        (master, slave)
    });
    let slave = terminal.as_ref().map(|(_, slave)| slave.as_raw_fd());
    // A new session has no controlling terminal until it is given one.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(fd) = slave {
                if libc::ioctl(fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command.output().unwrap()
}

fn pulled(host: &Host) -> bool {
    host.log().lines().any(|line| line.starts_with("pull "))
}

#[test]
fn downloads_start_once_confirmed_at_the_terminal() {
    let host = Host::new();
    let out = pull_install(&host, Some("y"));
    assert!(out.status.success(), "{out:?}");
    assert!(pulled(&host), "{}", host.log());
}

#[test]
fn nothing_is_downloaded_unless_the_answer_is_yes() {
    for answer in ["", "n"] {
        let host = Host::new();
        let out = pull_install(&host, Some(answer));
        assert!(!out.status.success(), "{out:?}");
        assert!(!pulled(&host), "{}", host.log());
    }
}

#[test]
fn nothing_is_downloaded_without_a_terminal_to_confirm_on() {
    let host = Host::new();
    let out = pull_install(&host, None);
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("--yes"));
    assert!(!pulled(&host), "{}", host.log());
}
