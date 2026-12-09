use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

pub const SUPERVISE_ARG: &str = "__supervise";
pub const SPAWN_FAILED_EXIT: i32 = 125;
const POLL: Duration = Duration::from_millis(20);
#[cfg(target_os = "linux")]
const REAP_LIMIT: Duration = Duration::from_secs(10);

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn supervise(program: OsString, args: Vec<OsString>) -> ! {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        let handler = request_stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
        unsafe { libc::signal(signal, handler) };
    }
    let mut command = Command::new(&program);
    command.args(args).stdin(Stdio::null()).process_group(0);
    adopt_orphans(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("could not spawn `{}`: {e}", program.to_string_lossy());
            std::process::exit(SPAWN_FAILED_EXIT);
        }
    };
    std::thread::spawn(|| {
        let mut buffer = [0u8; 64];
        let mut stdin = std::io::stdin();
        while matches!(stdin.read(&mut buffer), Ok(read) if read > 0) {}
        STOP.store(true, Ordering::SeqCst);
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if !STOP.load(Ordering::SeqCst) => std::thread::sleep(POLL),
            _ => break None,
        }
    };
    unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    if status.is_none() {
        let _ = child.wait();
    }
    kill_descendants();
    exit_like(status)
}

#[cfg(target_os = "linux")]
fn adopt_orphans(command: &mut Command) {
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1);
        let supervisor = libc::getpid();
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != supervisor {
                libc::_exit(SPAWN_FAILED_EXIT);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn adopt_orphans(_: &mut Command) {}

#[cfg(target_os = "linux")]
fn kill_descendants() {
    let deadline = Instant::now() + REAP_LIMIT;
    while Instant::now() < deadline {
        for pid in direct_children() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        loop {
            match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
                0 => break,
                -1 => return,
                _ => {}
            }
        }
        std::thread::sleep(POLL);
    }
    eprintln!("could not stop every process the agent started");
}

#[cfg(not(target_os = "linux"))]
fn kill_descendants() {}

#[cfg(target_os = "linux")]
fn direct_children() -> Vec<libc::pid_t> {
    let own = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let pid: libc::pid_t = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let parent = stat.rsplit_once(") ")?.1.split(' ').nth(1)?;
            (parent == own).then_some(pid)
        })
        .collect()
}

fn exit_like(status: Option<ExitStatus>) -> ! {
    let Some(status) = status else {
        std::process::exit(128 + libc::SIGKILL);
    };
    if let Some(signal) = status.signal() {
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        std::process::exit(128 + signal);
    }
    std::process::exit(status.code().unwrap_or(1))
}
