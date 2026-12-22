#![cfg(unix)]

#[path = "model_lifecycle_support/podman.rs"]
mod podman;
#[path = "model_lifecycle_support/podman_scratch.rs"]
mod podman_scratch;
#[path = "model_lifecycle_support/podman_shell.rs"]
mod podman_shell;

use harness::model_lifecycle::{deadman_script, heartbeat_script};
use podman::*;
use podman_scratch::*;
use podman_shell::*;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Switch {
    child: Child,
}

impl Switch {
    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let mut status = None;
        eventually(limit, || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        status
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn signal(&self, signal: i32) {
        let sent = unsafe { libc::kill(self.child.id() as i32, signal) };
        assert_eq!(sent, 0, "signal was not delivered");
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_switch(
    script: &'static str,
    ttl: u64,
    state: &Path,
    command: &[String],
    path_prefix: Option<&Path>,
) -> Switch {
    let mut shell = switch_command(script, ttl, ttl, state, command);
    if let Some(prefix) = path_prefix {
        let path = std::env::var("PATH").unwrap_or_default();
        shell.env("PATH", format!("{}:{path}", prefix.display()));
    }
    spawn_switch(shell)
}

fn switch_command(
    script: &'static str,
    ttl: u64,
    grace: u64,
    state: &Path,
    command: &[String],
) -> Command {
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(script)
        .arg("nanna-deadman")
        .arg(ttl.to_string())
        .arg(state)
        .arg(grace.to_string())
        .args(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    shell
}

fn spawn_switch(mut shell: Command) -> Switch {
    static DEFAULT_SIGNALS: std::sync::Once = std::sync::Once::new();
    DEFAULT_SIGNALS.call_once(|| unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
    });
    Switch {
        child: shell.spawn().expect("sh starts"),
    }
}

fn script_of_switch() -> &'static str {
    within(deadman_script)
}

fn script_of_heartbeat() -> &'static str {
    within(heartbeat_script)
}

fn sleeper(scratch: &Scratch, prelude: &str) -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!("{prelude}echo $$ > \"$0\"; exec \"$1\" {NAP}"),
        scratch.text("command.pid"),
        real_sleep(),
    ]
}

fn command_pid(scratch: &Scratch) -> i32 {
    let path = scratch.path("command.pid");
    assert!(
        eventually(PATIENCE, || !read_pids(&path).is_empty()),
        "the switch never started the command"
    );
    read_pids(&path)[0]
}

fn state_dir(scratch: &Scratch) -> PathBuf {
    let dir = scratch.path("state");
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn beat(script: &'static str, state: &Path) -> (bool, String) {
    let scratch = Scratch::new();
    let out = scratch.path("stdout");
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("nanna-heartbeat")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("sh starts");
    let mut status = None;
    eventually(PATIENCE, || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the heartbeat script did not finish");
    }
    let stdout = fs::read_to_string(&out).unwrap();
    (status.unwrap().success(), stdout.trim().to_string())
}

#[test]
fn c38_heartbeat_writes_the_beat_and_prints_alive() {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    for _ in 0..2 {
        assert_eq!(beat(script, &state), (true, "alive".to_string()));
        assert!(state.join("beat").is_file());
        assert!(!state.join("expired").exists());
    }
}

#[test]
fn c38_heartbeat_after_the_marker_prints_expired() {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    fs::write(state.join("expired"), "").unwrap();
    assert_eq!(beat(script, &state), (true, "expired".to_string()));
    assert!(state.join("beat").is_file(), "the beat is written first");
    assert!(state.join("expired").exists(), "the marker is not touched");
}

#[test]
fn c38_heartbeat_that_cannot_write_never_prints_alive() {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let (success, stdout) = beat(script, &scratch.path("no-such-state"));
    assert_ne!(stdout, "alive", "success={success}");
}

#[test]
fn c38_silence_expires_with_status_124() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let start = Instant::now();
    let mut switch = start_switch(script, 3, &state, &sleeper(&scratch, ""), None);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(start.elapsed() >= Duration::from_secs(3), "expired early");
    assert!(state.join("expired").exists());
    let pid = command_pid(&scratch);
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
}

#[test]
fn c38_heartbeat_reports_expiry_after_the_switch_fired() {
    let switch_script = script_of_switch();
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(switch_script, 1, &state, &sleeper(&scratch, ""), None);
    assert!(switch.exit_within(PATIENCE).is_some());
    assert_eq!(beat(beat_script, &state), (true, "expired".to_string()));
}

#[test]
fn c38_expiry_kills_a_command_that_ignores_term() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = sleeper(&scratch, "trap '' TERM INT HUP; ");
    let mut switch = start_switch(script, 3, &state, &command, None);
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
}

#[test]
fn c38_beats_keep_it_alive_and_silence_then_expires_it() {
    let switch_script = script_of_switch();
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(switch_script, 12, &state, &sleeper(&scratch, ""), None);
    let pid = command_pid(&scratch);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(27) {
        assert_eq!(beat(beat_script, &state), (true, "alive".to_string()));
        assert!(switch.running(), "expired while beaten");
        thread::sleep(Duration::from_millis(300));
    }
    assert!(!gone_or_zombie(pid));
    assert!(!state.join("expired").exists());
    let status = switch.exit_within(PATIENCE).expect("silence expires it");
    assert_eq!(status.code(), Some(124));
}

#[test]
fn c38_the_switch_consumes_the_beat_file() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(script, 600, &state, &sleeper(&scratch, ""), None);
    command_pid(&scratch);
    for _ in 0..2 {
        fs::write(state.join("beat"), "").unwrap();
        assert!(
            eventually(PATIENCE, || !state.join("beat").exists()),
            "beat was not deleted"
        );
    }
    assert!(switch.running());
}

fn fake_sleep(scratch: &Scratch, state: &Path, beat_at: u32) -> PathBuf {
    let bin = scratch.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\n\
         if [ -e '{state}/expired' ]; then echo \"$*\" >> '{log}/after'; exec '{sleep}' 0.02; fi\n\
         echo \"$*\" >> '{log}/ticks'\n\
         n=$(wc -l < '{log}/ticks')\n\
         if [ \"$n\" -eq {beat_at} ]; then : > '{state}/beat'; fi\n\
         if [ \"$n\" -gt 200 ]; then exec '{sleep}' 1; fi\n\
         exec '{sleep}' 0.02\n",
        state = state.display(),
        log = scratch.dir.path().display(),
        sleep = real_sleep(),
    );
    write_executable(&bin.join("sleep"), &body);
    bin
}

fn ticks_until_expiry(ttl: u64, beat_at: u32) -> Vec<String> {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = fake_sleep(&scratch, &state, beat_at);
    let command = sleeper(&scratch, "");
    let mut switch = start_switch(script, ttl, &state, &command, Some(&bin));
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(state.join("expired").exists());
    fs::read_to_string(scratch.path("ticks"))
        .expect("the switch counts calls to sleep")
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn c38_expiry_counts_one_second_sleeps() {
    let ticks = ticks_until_expiry(5, 0);
    assert!((5..=6).contains(&ticks.len()), "{} ticks", ticks.len());
    assert!(ticks.iter().all(|arg| arg == "1"), "{ticks:?}");
}

#[test]
fn c38_a_beat_resets_the_count() {
    let ticks = ticks_until_expiry(5, 4);
    assert!((9..=11).contains(&ticks.len()), "{} ticks", ticks.len());
}

#[test]
fn c38_a_beat_in_the_last_tick_still_resets_the_count() {
    let ticks = ticks_until_expiry(5, 5);
    assert!((10..=12).contains(&ticks.len()), "{} ticks", ticks.len());
}

#[test]
fn c38_expiry_exits_within_one_tick_of_the_limit() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = fake_sleep(&scratch, &state, 0);
    let command = sleeper(&scratch, "trap '' TERM INT HUP; ");
    let mut switch = start_switch(script, 150, &state, &command, Some(&bin));
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    let after: f64 = fs::read_to_string(scratch.path("after"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse::<f64>().expect("a sleep duration"))
        .sum();
    assert!(after <= 1.000_001, "slept {after} s past the limit");
}

#[test]
fn c38_expiry_status_wins_and_the_marker_precedes_any_signal() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let seen = scratch.path("seen");
    let command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "trap 'if [ -e \"$2/expired\" ]; then echo marked > \"$3\"; else echo unmarked > \"$3\"; fi; exit 0' TERM; \"$1\" 297 & echo $! > \"$4\"; echo $$ > \"$0\"; wait"
            .to_string(),
        scratch.text("command.pid"),
        real_sleep(),
        state.display().to_string(),
        seen.display().to_string(),
        scratch.text("nap.pid"),
    ];
    let mut switch = start_switch(script, 3, &state, &command, None);
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    let observed = fs::read_to_string(&seen).unwrap_or_default();
    assert_ne!(observed.trim(), "unmarked", "signalled before the marker");
}

fn minimal_path(scratch: &Scratch) -> PathBuf {
    let bin = scratch.path("minimal");
    fs::create_dir_all(&bin).unwrap();
    for tool in ["sleep", "rm"] {
        let real = which::which(tool).expect("tool is installed");
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    bin
}

fn beat_with_path(script: &'static str, state: &Path, path: &Path) -> String {
    let scratch = Scratch::new();
    let out = scratch.path("stdout");
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("nanna-heartbeat")
        .arg(state)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .expect("sh starts");
    let status = Reaped(child).finish(PATIENCE).expect("heartbeat ends");
    assert!(status.success());
    fs::read_to_string(&out).unwrap().trim().to_string()
}

#[test]
fn c38_scripts_need_only_sh_sleep_and_rm() {
    let switch_script = script_of_switch();
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = minimal_path(&scratch);
    assert_eq!(beat_with_path(beat_script, &state, &bin), "alive");
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(switch_script)
        .arg("nanna-deadman")
        .arg("2")
        .arg(&state)
        .arg("2")
        .args(sleeper(&scratch, ""))
        .env("PATH", &bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let start = Instant::now();
    let mut switch = Switch {
        child: shell.spawn().expect("sh starts"),
    };
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(start.elapsed() >= Duration::from_secs(2), "expired early");
    assert!(!state.join("beat").exists(), "beat was not consumed");
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    assert_eq!(beat_with_path(beat_script, &state, &bin), "expired");
}

#[test]
fn c38_a_command_killed_by_a_signal_keeps_its_shell_status() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = strings(&["/bin/sh", "-c", "kill -KILL $$"]);
    let mut switch = start_switch(script, 600, &state, &command, None);
    let status = switch.exit_within(PATIENCE).expect("exits with command");
    assert!(
        status.code() == Some(128 + libc::SIGKILL)
            || std::os::unix::process::ExitStatusExt::signal(&status) == Some(libc::SIGKILL),
        "{status:?}"
    );
    assert!(!state.join("expired").exists());
}

#[test]
fn c38_exits_with_the_command_status() {
    let script = script_of_switch();
    for code in [0, 1, 7, 124, 200] {
        let scratch = Scratch::new();
        let state = state_dir(&scratch);
        let command = strings(&["/bin/sh", "-c", &format!("exit {code}")]);
        let mut switch = start_switch(script, 600, &state, &command, None);
        let status = switch.exit_within(PATIENCE).expect("exits with command");
        assert_eq!(status.code(), Some(code));
        assert!(!state.join("expired").exists());
    }
}

#[test]
fn c38_exit_status_of_a_command_that_runs_a_while() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = strings(&["/bin/sh", "-c", "\"$0\" 2; exit 9", &real_sleep()]);
    let mut switch = start_switch(script, 600, &state, &command, None);
    let status = switch.exit_within(PATIENCE).expect("exits with command");
    assert_eq!(status.code(), Some(9));
}

#[test]
fn c38_missing_command_reports_a_failure_status() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = vec![scratch.text("no-such-server")];
    let mut switch = start_switch(script, 600, &state, &command, None);
    let status = switch.exit_within(PATIENCE).expect("exits");
    assert!(
        status.code().is_some_and(|code| code != 0 && code != 124),
        "{status:?}"
    );
    assert!(!state.join("expired").exists());
}

#[test]
fn c38_command_arguments_are_passed_verbatim() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let out = scratch.text("argv");
    let command = strings(&[
        "/bin/sh",
        "-c",
        "printf '<%s>' \"$@\" > \"$0\"",
        &out,
        "a b",
        "",
        "*",
        "--flag",
        "$HOME",
        "q\"uote",
    ]);
    let mut switch = start_switch(script, 600, &state, &command, None);
    assert!(switch.exit_within(PATIENCE).is_some());
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "<a b><><*><--flag><$HOME><q\"uote>"
    );
}

fn signal_stops_the_command(signal: i32) {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(script, 600, &state, &sleeper(&scratch, ""), None);
    let pid = command_pid(&scratch);
    fs::write(state.join("beat"), "").unwrap();
    assert!(eventually(PATIENCE, || !state.join("beat").exists()));
    switch.signal(signal);
    assert!(switch.exit_within(PATIENCE).is_some(), "switch ignored it");
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
}

#[test]
fn c38_term_stops_the_command_and_exits() {
    signal_stops_the_command(libc::SIGTERM);
}

#[test]
fn c38_int_stops_the_command_and_exits() {
    signal_stops_the_command(libc::SIGINT);
}

fn beat_in_background(
    script: &'static str,
    state: &Path,
    out: &Path,
    path: Option<&Path>,
) -> Reaped {
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(script)
        .arg("nanna-heartbeat")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(fs::File::create(out).unwrap())
        .stderr(Stdio::null());
    if let Some(path) = path {
        shell.env("PATH", path);
    }
    Reaped(shell.spawn().expect("sh starts"))
}

fn heartbeat_waits_for_the_verdict(
    tools: Option<&[&str]>,
    verdict: impl Fn(&Path),
    expected: &str,
) {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    fs::write(state.join("expiring"), "").unwrap();
    let out = scratch.path("stdout");
    let path = tools.map(|tools| tool_directory(&scratch, "restricted", tools));
    let mut child = beat_in_background(script, &state, &out, path.as_deref());
    assert!(eventually(PATIENCE, || state.join("beat").exists()));
    thread::sleep(Duration::from_millis(1500));
    assert!(child.0.try_wait().unwrap().is_none(), "answered too early");
    assert_eq!(fs::read_to_string(&out).unwrap(), "");
    verdict(&state);
    let status = child.finish(PATIENCE).expect("heartbeat ends");
    assert!(status.success());
    assert_eq!(fs::read_to_string(&out).unwrap().trim(), expected);
}

fn retract(state: &Path) {
    fs::remove_file(state.join("expiring")).unwrap();
}

#[test]
fn c38_heartbeat_waits_while_expiring_and_reports_a_retraction() {
    heartbeat_waits_for_the_verdict(None, retract, "alive");
}

#[test]
fn c38_heartbeat_waits_while_expiring_and_reports_an_expiry() {
    heartbeat_waits_for_the_verdict(
        None,
        |state| fs::write(state.join("expired"), "").unwrap(),
        "expired",
    );
}

fn standard_directories_hold(tools: &[&str]) -> bool {
    tools.iter().all(|tool| {
        ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
            .iter()
            .any(|directory| Path::new(directory).join(tool).exists())
    })
}

#[test]
fn c38_a_heartbeat_with_a_bare_path_can_still_wait() {
    if !standard_directories_hold(&["sleep"]) {
        return;
    }
    heartbeat_waits_for_the_verdict(Some(&[]), retract, "alive");
}

fn make_fifo(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

fn drain_fifo(path: &Path) {
    let path = path.to_path_buf();
    within(move || {
        fs::read(path).unwrap();
    });
}

fn switch_blocked_at_the_limit(marker: &str, scratch: &Scratch) -> (Switch, PathBuf) {
    let script = script_of_switch();
    let state = state_dir(scratch);
    make_fifo(&state.join(marker));
    let bin = scratch.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\n\
         echo \"$*\" >> '{log}/ticks'\n\
         if [ \"$(wc -l < '{log}/ticks')\" -gt 3 ]; then exec '{sleep}' 5; fi\n\
         exec '{sleep}' 0.02\n",
        log = scratch.dir.path().display(),
        sleep = real_sleep(),
    );
    write_executable(&bin.join("sleep"), &body);
    let command = sleeper(scratch, "");
    let switch = start_switch(script, 3, &state, &command, Some(&bin));
    command_pid(scratch);
    let ticks = scratch.path("ticks");
    assert!(
        eventually(PATIENCE, || fs::read_to_string(&ticks)
            .is_ok_and(|text| text.lines().count() >= 3)),
        "the switch never reached its limit"
    );
    thread::sleep(Duration::from_millis(500));
    (switch, state)
}

#[test]
fn c38_a_heartbeat_told_expired_is_never_followed_by_a_surviving_switch() {
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let (mut switch, state) = switch_blocked_at_the_limit("expired", &scratch);
    assert_eq!(beat(beat_script, &state), (true, "expired".to_string()));
    drain_fifo(&state.join("expired"));
    let status = switch
        .exit_within(PATIENCE)
        .expect("a switch that was reported expired must stop");
    assert_eq!(status.code(), Some(124));
    assert!(
        std::os::unix::fs::FileTypeExt::is_fifo(
            &fs::symlink_metadata(state.join("expired"))
                .expect("a reported expiry is never retracted")
                .file_type()
        ),
        "the switch retracted a reported expiry and expired a second time"
    );
}

#[test]
fn c38_a_beat_during_the_tentative_marker_keeps_the_container_and_says_alive() {
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let (mut switch, state) = switch_blocked_at_the_limit("expiring", &scratch);
    let out = scratch.path("stdout");
    let mut child = beat_in_background(beat_script, &state, &out, None);
    assert!(eventually(PATIENCE, || state.join("beat").exists()));
    thread::sleep(Duration::from_millis(500));
    assert!(child.0.try_wait().unwrap().is_none(), "answered too early");
    drain_fifo(&state.join("expiring"));
    let status = child.finish(PATIENCE).expect("heartbeat ends");
    assert!(status.success());
    assert_eq!(fs::read_to_string(&out).unwrap().trim(), "alive");
    assert!(!state.join("expired").exists());
    assert!(switch.running());
}

#[test]
fn c38_expiry_passes_through_the_tentative_marker() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(script, 1, &state, &sleeper(&scratch, ""), None);
    assert!(switch.exit_within(PATIENCE).is_some());
    assert!(state.join("expiring").exists());
    assert!(state.join("expired").exists());
}

fn tool_directory(scratch: &Scratch, name: &str, tools: &[&str]) -> PathBuf {
    let bin = scratch.path(name);
    fs::create_dir_all(&bin).unwrap();
    for tool in tools {
        let real = which::which(tool).expect("tool is installed");
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    bin
}

fn expires_with_server_path(tools: &[&str]) {
    if !standard_directories_hold(&["sleep", "rm"]) {
        return;
    }
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = tool_directory(&scratch, "restricted", tools);
    fs::write(state.join("beat"), "").unwrap();
    let mut shell = switch_command(script, 2, 1, &state, &sleeper(&scratch, ""));
    shell.env("PATH", &bin);
    let start = Instant::now();
    let mut switch = spawn_switch(shell);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(start.elapsed() >= Duration::from_secs(2), "expired early");
    assert!(!state.join("beat").exists(), "beat was not consumed");
}

#[test]
fn c38_a_server_path_without_rm_does_not_disable_the_switch() {
    expires_with_server_path(&["sleep"]);
}

#[test]
fn c38_a_server_path_without_any_tool_does_not_disable_the_switch() {
    expires_with_server_path(&[]);
}

#[test]
fn c38_the_server_sees_its_environment_unchanged() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let out = scratch.text("environment");
    let names = [
        "ttl", "state", "grace", "child", "idle", "waited", "tick", "PATH",
    ];
    let command = strings(&[
        "/bin/sh",
        "-c",
        "printf '<%s>' \"$ttl\" \"$state\" \"$grace\" \"$child\" \"$idle\" \"$waited\" \"$tick\" \"$PATH\" > \"$0\"",
        &out,
    ]);
    let mut shell = switch_command(script, 600, 1, &state, &command);
    let sleep = PathBuf::from(real_sleep());
    let tools = sleep.parent().expect("sleep has a directory").display();
    let value = |name: &str| match name {
        "PATH" => format!("/server/PATH:{tools}"),
        _ => format!("/server/{name}"),
    };
    for name in names {
        shell.env(name, value(name));
    }
    let mut switch = spawn_switch(shell);
    assert!(switch.exit_within(PATIENCE).is_some());
    let expected: String = names
        .iter()
        .map(|name| format!("<{}>", value(name)))
        .collect();
    assert_eq!(fs::read_to_string(&out).unwrap(), expected);
}

fn failing_tool(scratch: &Scratch, tool: &str) -> PathBuf {
    let bin = scratch.path("failing");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\necho x >> '{}/calls'\nexit 1\n",
        scratch.dir.path().display()
    );
    write_executable(&bin.join(tool), &body);
    bin
}

#[test]
fn c38_a_beat_that_cannot_be_consumed_does_not_keep_the_container() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = failing_tool(&scratch, "rm");
    fs::write(state.join("beat"), "").unwrap();
    let mut switch = start_switch(script, 2, &state, &sleeper(&scratch, ""), Some(&bin));
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(state.join("expired").exists());
}

#[test]
fn c38_a_failing_sleep_expires_at_once() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = failing_tool(&scratch, "sleep");
    let mut switch = start_switch(script, 600, &state, &sleeper(&scratch, ""), Some(&bin));
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(state.join("expired").exists());
    let calls = fs::read_to_string(scratch.path("calls")).unwrap();
    assert!(
        calls.lines().count() <= 2,
        "{} calls",
        calls.lines().count()
    );
}

fn stop_by_signal(ttl: u64, grace: u64, signal: i32) -> (Option<i32>, Duration) {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = sleeper(&scratch, "trap '' TERM INT; ");
    let mut switch = spawn_switch(switch_command(script, ttl, grace, &state, &command));
    let pid = command_pid(&scratch);
    let real = real_sleep();
    assert!(eventually(PATIENCE, || fs::read(format!(
        "/proc/{pid}/cmdline"
    ))
    .is_ok_and(|line| line.starts_with(real.as_bytes()))));
    fs::write(state.join("beat"), "").unwrap();
    assert!(eventually(PATIENCE, || !state.join("beat").exists()));
    let start = Instant::now();
    switch.signal(signal);
    let status = switch.exit_within(PATIENCE).expect("switch ignored it");
    let took = start.elapsed();
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    (status.code(), took)
}

#[test]
fn c38_a_command_that_ignores_term_is_killed_after_the_grace() {
    for (signal, code) in [(libc::SIGTERM, 143), (libc::SIGINT, 130)] {
        let (status, took) = stop_by_signal(600, 2, signal);
        assert_eq!(status, Some(code));
        assert!(took >= Duration::from_secs(2), "killed early: {took:?}");
    }
}

#[test]
fn c38_a_grace_longer_than_the_ttl_is_honoured_in_full() {
    let (status, took) = stop_by_signal(3, 7, libc::SIGTERM);
    assert_eq!(status, Some(143));
    assert!(took >= Duration::from_secs(7), "killed early: {took:?}");
}

#[test]
fn c38_term_is_forwarded_without_waiting_for_the_tick() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = scratch.path("slow");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\n\
         if mkdir '{dir}/first' 2>/dev/null; then exec '{sleep}' 30; fi\n\
         exec '{sleep}' 0.05\n",
        dir = scratch.dir.path().display(),
        sleep = real_sleep(),
    );
    write_executable(&bin.join("sleep"), &body);
    let command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "trap ': > \"$3\"; exit 0' TERM; \"$1\" 297 & echo $! > \"$2\"; echo $$ > \"$0\"; wait"
            .to_string(),
        scratch.text("command.pid"),
        real_sleep(),
        scratch.text("nap.pid"),
        scratch.text("termed"),
    ];
    let mut switch = start_switch(script, 600, &state, &command, Some(&bin));
    command_pid(&scratch);
    assert!(eventually(PATIENCE, || scratch.path("first").exists()));
    let start = Instant::now();
    switch.signal(libc::SIGTERM);
    assert!(eventually(PATIENCE, || scratch.path("termed").exists()));
    let took = start.elapsed();
    assert!(took < Duration::from_secs(15), "forwarded after {took:?}");
    assert!(switch.exit_within(PATIENCE).is_some());
}
