#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(any(test, target_os = "linux"))]
use std::io::Read;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

use serde_json::{json, Value};

pub const UID_BASE: u32 = 20000;
pub const UID_SPAN: u32 = 40000;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(900);
pub const DEFAULT_CPU_SECS: u64 = 3600;
pub const DEFAULT_FSIZE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
#[cfg(any(test, target_os = "linux"))]
const OUTPUT_CAP: usize = 256 * 1024;
#[cfg(not(target_os = "linux"))]
pub const UNSUPPORTED: &str = "the exec sandbox needs Linux namespaces, which this platform lacks";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    pub uid: u32,
    pub cpu_secs: u64,
    pub fsize_bytes: u64,
    pub hidden: Vec<PathBuf>,
    pub chdir: PathBuf,
    pub network: bool,
    pub program: Vec<String>,
}

pub fn parse_run(args: &[String]) -> Result<RunSpec, String> {
    let mut spec = RunSpec {
        uid: 0,
        cpu_secs: DEFAULT_CPU_SECS,
        fsize_bytes: DEFAULT_FSIZE_BYTES,
        hidden: Vec::new(),
        chdir: PathBuf::from("/"),
        network: false,
        program: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        if flag == "--" {
            spec.program = iter.cloned().collect();
            break;
        }
        let value = iter.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--uid" => spec.uid = value.parse().map_err(|_| format!("bad uid {value}"))?,
            "--cpu-secs" => spec.cpu_secs = value.parse().map_err(|_| "bad --cpu-secs")?,
            "--fsize-bytes" => spec.fsize_bytes = value.parse().map_err(|_| "bad --fsize-bytes")?,
            "--hide" => spec.hidden.push(PathBuf::from(value)),
            "--chdir" => spec.chdir = PathBuf::from(value),
            "--network" => {
                spec.network = match value.as_str() {
                    "true" => true,
                    "false" => false,
                    other => return Err(format!("bad --network {other}")),
                }
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if !(UID_BASE..UID_BASE + UID_SPAN).contains(&spec.uid) {
        return Err(format!(
            "uid {} is outside the sandbox range {UID_BASE}..{}",
            spec.uid,
            UID_BASE + UID_SPAN
        ));
    }
    Ok(spec)
}

#[cfg(target_os = "linux")]
fn os_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
pub trait Sys: std::fmt::Debug + Send + Sync {
    fn euid(&self) -> u32;
    fn setgroups_none(&self) -> i32;
    fn setresgid(&self, id: u32) -> i32;
    fn setresuid(&self, id: u32) -> i32;
    fn setrlimit(&self, resource: i32, value: u64) -> i32;
    fn unshare(&self, flags: i32) -> i32;
    fn make_mounts_private(&self) -> i32;
    fn mount_tmpfs(&self, target: &std::ffi::CStr) -> i32;
    fn prctl(&self, option: i32, arg: u64) -> i32;
    fn kill_all(&self, signal: i32) -> i32;
    fn chown(&self, path: &std::ffi::CStr, id: u32) -> i32;
    fn chdir(&self, path: &Path) -> std::io::Result<()>;
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub struct RealSys;

#[cfg(target_os = "linux")]
impl Sys for RealSys {
    fn euid(&self) -> u32 {
        unsafe { libc::geteuid() }
    }

    fn setgroups_none(&self) -> i32 {
        unsafe { libc::setgroups(0, std::ptr::null()) }
    }

    fn setresgid(&self, id: u32) -> i32 {
        unsafe { libc::setresgid(id, id, id) }
    }

    fn setresuid(&self, id: u32) -> i32 {
        unsafe { libc::setresuid(id, id, id) }
    }

    fn setrlimit(&self, resource: i32, value: u64) -> i32 {
        let rl = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        unsafe { libc::setrlimit(resource as _, &rl) }
    }

    fn unshare(&self, flags: i32) -> i32 {
        unsafe { libc::unshare(flags) }
    }

    fn make_mounts_private(&self) -> i32 {
        let root = CString::new("/").unwrap();
        let none = CString::new("none").unwrap();
        unsafe {
            libc::mount(
                none.as_ptr(),
                root.as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        }
    }

    fn mount_tmpfs(&self, target: &std::ffi::CStr) -> i32 {
        let src = CString::new("tmpfs").unwrap();
        let opts = CString::new("size=4k,mode=0555").unwrap();
        unsafe {
            libc::mount(
                src.as_ptr(),
                target.as_ptr(),
                src.as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                opts.as_ptr().cast(),
            )
        }
    }

    fn prctl(&self, option: i32, arg: u64) -> i32 {
        unsafe { libc::prctl(option, arg, 0, 0, 0) }
    }

    fn kill_all(&self, signal: i32) -> i32 {
        unsafe { libc::kill(-1, signal) }
    }

    fn chown(&self, path: &std::ffi::CStr, id: u32) -> i32 {
        unsafe { libc::chown(path.as_ptr(), id, id) }
    }

    fn chdir(&self, path: &Path) -> std::io::Result<()> {
        std::env::set_current_dir(path)
    }
}

#[cfg(target_os = "linux")]
fn drop_to_with(sys: &dyn Sys, uid: u32) -> Result<(), String> {
    if sys.setgroups_none() != 0 {
        return Err(os_error("setgroups"));
    }
    if sys.setresgid(uid) != 0 {
        return Err(os_error("setresgid"));
    }
    if sys.setresuid(uid) != 0 {
        return Err(os_error("setresuid"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn limit_with(sys: &dyn Sys, resource: i32, value: u64) -> Result<(), String> {
    if sys.setrlimit(resource, value) != 0 {
        return Err(os_error("setrlimit"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn hide_with(sys: &dyn Sys, path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Ok(());
    }
    let target = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    if sys.mount_tmpfs(&target) != 0 {
        return Err(os_error(&format!("hide {}", path.display())));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn enter_with(sys: &dyn Sys, spec: &RunSpec) -> Result<(), String> {
    if sys.euid() != 0 {
        return Err("the sandbox helper must start as root to drop to its task uid".to_string());
    }
    limit_with(sys, libc::RLIMIT_CPU as i32, spec.cpu_secs)?;
    limit_with(sys, libc::RLIMIT_FSIZE as i32, spec.fsize_bytes)?;
    limit_with(sys, libc::RLIMIT_CORE as i32, 0)?;
    drop_to_with(sys, spec.uid)?;
    let mut flags =
        libc::CLONE_NEWUSER | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS | libc::CLONE_NEWNS;
    if !spec.network {
        flags |= libc::CLONE_NEWNET;
    }
    if sys.unshare(flags) != 0 {
        return Err(os_error("unshare"));
    }
    if sys.make_mounts_private() != 0 {
        return Err(os_error("make mounts private"));
    }
    for path in &spec.hidden {
        hide_with(sys, path)?;
    }
    if sys.prctl(libc::PR_SET_NO_NEW_PRIVS, 1) != 0 {
        return Err(os_error("no_new_privs"));
    }
    sys.chdir(&spec.chdir).map_err(|e| format!("chdir: {e}"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn enter(spec: &RunSpec) -> Result<(), String> {
    enter_with(&RealSys, spec)
}

#[cfg(not(target_os = "linux"))]
pub fn enter(_spec: &RunSpec) -> Result<(), String> {
    Err(UNSUPPORTED.to_string())
}

fn interfaces() -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string("/proc/net/dev").map_err(|e| e.to_string())?;
    Ok(text
        .lines()
        .skip(2)
        .filter_map(|l| l.split(':').next())
        .map(|n| n.trim().to_string())
        .collect())
}

pub fn selftest() -> Result<(), String> {
    selftest_with(enter, interfaces)
}

pub fn selftest_with(
    enter: impl FnOnce(&RunSpec) -> Result<(), String>,
    nics: impl FnOnce() -> Result<Vec<String>, String>,
) -> Result<(), String> {
    let spec = RunSpec {
        uid: UID_BASE + UID_SPAN - 1,
        cpu_secs: 60,
        fsize_bytes: DEFAULT_FSIZE_BYTES,
        hidden: Vec::new(),
        chdir: PathBuf::from("/"),
        network: false,
        program: Vec::new(),
    };
    enter(&spec)?;
    let nics = nics()?;
    if nics.iter().any(|n| n != "lo") {
        return Err(format!("network namespace is not private: {nics:?}"));
    }
    Ok(())
}

pub fn kill_uid(uid: u32) -> Result<(), String> {
    kill_uid_with(uid, kill_all_as)
}

pub fn kill_uid_with(
    uid: u32,
    kill_all: impl FnOnce(u32) -> Result<(), String>,
) -> Result<(), String> {
    if !(UID_BASE..UID_BASE + UID_SPAN).contains(&uid) {
        return Err(format!("uid {uid} is outside the sandbox range"));
    }
    kill_all(uid)
}

#[cfg(target_os = "linux")]
fn kill_all_as_with(sys: &dyn Sys, uid: u32) -> Result<(), String> {
    drop_to_with(sys, uid)?;
    sys.kill_all(libc::SIGKILL);
    Ok(())
}

#[cfg(target_os = "linux")]
fn kill_all_as(uid: u32) -> Result<(), String> {
    kill_all_as_with(&RealSys, uid)
}

#[cfg(not(target_os = "linux"))]
fn kill_all_as(_uid: u32) -> Result<(), String> {
    Err(UNSUPPORTED.to_string())
}

#[cfg(target_os = "linux")]
fn replace_process(command: &mut Command) -> std::io::Error {
    command.exec()
}

#[cfg(not(target_os = "linux"))]
fn replace_process(_command: &mut Command) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Unsupported, UNSUPPORTED)
}

pub trait Helper {
    fn enter(&self, spec: &RunSpec) -> Result<(), String>;
    fn selftest(&self) -> Result<(), String>;
    fn kill_uid(&self, uid: u32) -> Result<(), String>;
    fn exec(&self, command: &mut Command) -> std::io::Error;
}

pub struct RealHelper;

impl Helper for RealHelper {
    fn enter(&self, spec: &RunSpec) -> Result<(), String> {
        enter(spec)
    }

    fn selftest(&self) -> Result<(), String> {
        selftest()
    }

    fn kill_uid(&self, uid: u32) -> Result<(), String> {
        kill_uid(uid)
    }

    fn exec(&self, command: &mut Command) -> std::io::Error {
        replace_process(command)
    }
}

pub fn helper_main(args: &[String]) -> i32 {
    helper_main_with(&RealHelper, args)
}

pub fn helper_main_with(helper: &dyn Helper, args: &[String]) -> i32 {
    let usage = "usage: nanna-sandbox selftest | kill-uid UID | run [--uid U --hide DIR --chdir DIR --network true|false --cpu-secs N --fsize-bytes N] -- PROGRAM ARGS";
    let Some((verb, rest)) = args.split_first() else {
        eprintln!("{usage}");
        return 2;
    };
    match verb.as_str() {
        "selftest" => match helper.selftest() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        "kill-uid" => match rest
            .first()
            .and_then(|u| u.parse().ok())
            .map(|uid| helper.kill_uid(uid))
        {
            Some(Ok(())) => 0,
            Some(Err(e)) => {
                eprintln!("{e}");
                1
            }
            None => {
                eprintln!("{usage}");
                2
            }
        },
        "run" => {
            let spec = match parse_run(rest) {
                Ok(spec) if !spec.program.is_empty() => spec,
                Ok(_) => {
                    eprintln!("{usage}");
                    return 2;
                }
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            if let Err(e) = helper.enter(&spec) {
                eprintln!("sandbox refused to start: {e}");
                return 126;
            }
            let err = helper.exec(Command::new(&spec.program[0]).args(&spec.program[1..]));
            eprintln!("cannot execute {}: {err}", spec.program[0]);
            127
        }
        _ => {
            eprintln!("{usage}");
            2
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn probe(_helper: &Path) -> Result<(), String> {
    Err(UNSUPPORTED.to_string())
}

#[cfg(target_os = "linux")]
pub fn probe(helper: &Path) -> Result<(), String> {
    let output = Command::new(helper)
        .arg("selftest")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", helper.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

static NEXT_UID: AtomicU32 = AtomicU32::new(0);

pub fn next_uid() -> u32 {
    let n = NEXT_UID.fetch_add(1, Ordering::SeqCst);
    UID_BASE + (n.wrapping_add(std::process::id())) % UID_SPAN
}

#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub helper: PathBuf,
    pub cargo_home: PathBuf,
    pub path: String,
    pub hidden: Vec<PathBuf>,
    pub timeout: Duration,
    pub cpu_secs: u64,
    pub fsize_bytes: u64,
}

impl SandboxConfig {
    pub fn from_environment(env: &crate::exec_capabilities::Environment) -> Option<Self> {
        Self::build(env, env.cargo_home.clone()?)
    }

    pub fn for_stack(env: &crate::exec_capabilities::Environment) -> Option<Self> {
        Self::build(env, env.cargo_home.clone().unwrap_or_default())
    }

    fn build(env: &crate::exec_capabilities::Environment, cargo_home: PathBuf) -> Option<Self> {
        Some(Self {
            helper: env.helper.clone()?,
            cargo_home,
            path: std::env::join_paths(&env.path_dirs)
                .ok()?
                .to_string_lossy()
                .into_owned(),
            hidden: env.hidden.clone(),
            timeout: DEFAULT_TIMEOUT,
            cpu_secs: DEFAULT_CPU_SECS,
            fsize_bytes: DEFAULT_FSIZE_BYTES,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub success: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

#[cfg(any(test, target_os = "linux"))]
fn drain<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if kept.len() < OUTPUT_CAP {
                        let room = OUTPUT_CAP - kept.len();
                        kept.extend_from_slice(&buf[..n.min(room)]);
                    }
                }
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}

pub fn lock_flags(argv: &[String], had_lock: bool) -> Vec<String> {
    argv.iter()
        .map(|arg| {
            if had_lock && arg == "--offline" {
                "--frozen".to_string()
            } else {
                arg.clone()
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn retry_busy<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut retries = 0;
    loop {
        match attempt() {
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && retries < 40 => {
                retries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            other => return other,
        }
    }
}

#[cfg(target_os = "linux")]
fn own_dir_with(sys: &dyn Sys, path: &Path, uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    chown_to_with(sys, path, uid)
}

#[cfg(target_os = "linux")]
fn chown_to_with(sys: &dyn Sys, path: &Path, uid: u32) -> std::io::Result<()> {
    if sys.euid() != 0 {
        return Ok(());
    }
    let c = CString::new(path.as_os_str().as_encoded_bytes())?;
    if sys.chown(&c, uid) != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecProfile {
    Generic,
    Cargo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub network: bool,
    pub timeout: Option<Duration>,
    pub env: Vec<(String, String)>,
}

impl ExecRequest {
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            network: false,
            timeout: None,
            env: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SandboxedExec {
    config: SandboxConfig,
    workspace: PathBuf,
    profile: ExecProfile,
    allow_network: bool,
    #[cfg(target_os = "linux")]
    sys: std::sync::Arc<dyn Sys>,
}

impl SandboxedExec {
    pub fn new(config: SandboxConfig, workspace: PathBuf, profile: ExecProfile) -> Self {
        Self {
            config,
            workspace,
            profile,
            allow_network: false,
            #[cfg(target_os = "linux")]
            sys: std::sync::Arc::new(RealSys),
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_sys(mut self, sys: std::sync::Arc<dyn Sys>) -> Self {
        self.sys = sys;
        self
    }

    pub fn with_network_allowed(mut self, allowed: bool) -> Self {
        self.allow_network = allowed;
        self
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    fn network_for(&self, request: &ExecRequest) -> bool {
        request.network && self.allow_network
    }

    pub fn command_line(&self, uid: u32, request: &ExecRequest) -> Vec<String> {
        let mut line = vec![
            "run".to_string(),
            "--uid".to_string(),
            uid.to_string(),
            "--cpu-secs".to_string(),
            self.config.cpu_secs.to_string(),
            "--fsize-bytes".to_string(),
            self.config.fsize_bytes.to_string(),
            "--chdir".to_string(),
            self.workspace.display().to_string(),
        ];
        if self.network_for(request) {
            line.push("--network".to_string());
            line.push("true".to_string());
        }
        for hidden in &self.config.hidden {
            line.push("--hide".to_string());
            line.push(hidden.display().to_string());
        }
        line.push("--".to_string());
        line.extend(request.argv.iter().cloned());
        line
    }

    pub fn environment(&self, scratch: &Path, extra: &[(String, String)]) -> Vec<(String, String)> {
        let mut env = vec![
            ("PATH".to_string(), self.config.path.clone()),
            (
                "HOME".to_string(),
                scratch.join("home").display().to_string(),
            ),
            (
                "TMPDIR".to_string(),
                scratch.join("tmp").display().to_string(),
            ),
            ("LANG".to_string(), "C.UTF-8".to_string()),
        ];
        if self.profile == ExecProfile::Cargo {
            env.extend([
                (
                    "CARGO_HOME".to_string(),
                    self.config.cargo_home.display().to_string(),
                ),
                ("CARGO_NET_OFFLINE".to_string(), "true".to_string()),
                (
                    "CARGO_TARGET_DIR".to_string(),
                    scratch.join("target").display().to_string(),
                ),
                ("CARGO_INCREMENTAL".to_string(), "0".to_string()),
                ("CARGO_TERM_COLOR".to_string(), "never".to_string()),
            ]);
        }
        env.extend(extra.iter().cloned());
        env
    }

    #[cfg(target_os = "linux")]
    pub fn kill_uid(&self, uid: u32) {
        let _ = retry_busy(|| {
            Command::new(&self.config.helper)
                .args(["kill-uid", &uid.to_string()])
                .env_clear()
                .status()
        });
    }

    #[cfg(not(target_os = "linux"))]
    pub fn kill_uid(&self, _uid: u32) {}

    #[cfg(not(target_os = "linux"))]
    pub fn run_leased(
        &self,
        _uid: u32,
        _scratch: &Path,
        _request: &ExecRequest,
    ) -> std::io::Result<Outcome> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            UNSUPPORTED,
        ))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn run(&self, _request: &ExecRequest) -> std::io::Result<Outcome> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            UNSUPPORTED,
        ))
    }

    #[cfg(target_os = "linux")]
    pub fn run(&self, request: &ExecRequest) -> std::io::Result<Outcome> {
        let uid = next_uid();
        let scratch = std::env::temp_dir().join(format!("nanna-exec-{uid}-{}", std::process::id()));
        let result = self.run_leased(uid, &scratch, request);
        let _ = std::fs::remove_dir_all(&scratch);
        result
    }

    #[cfg(target_os = "linux")]
    pub fn run_leased(
        &self,
        uid: u32,
        scratch: &Path,
        request: &ExecRequest,
    ) -> std::io::Result<Outcome> {
        let mut request = request.clone();
        let mut placeholder = None;
        if self.profile == ExecProfile::Cargo {
            let lock = self.workspace.join("Cargo.lock");
            let had_lock = lock.exists();
            request.argv = lock_flags(&request.argv, had_lock);
            if !had_lock {
                std::fs::write(&lock, b"")?;
                if let Err(error) = chown_to_with(&*self.sys, &lock, uid) {
                    let _ = std::fs::remove_file(&lock);
                    return Err(error);
                }
                placeholder = Some(lock);
            }
        }
        let result = self.run_in(uid, scratch, &request);
        if let Some(lock) = placeholder {
            let _ = std::fs::remove_file(lock);
        }
        self.kill_uid(uid);
        result
    }

    #[cfg(target_os = "linux")]
    fn run_in(&self, uid: u32, scratch: &Path, request: &ExecRequest) -> std::io::Result<Outcome> {
        for dir in [
            scratch.to_path_buf(),
            scratch.join("home"),
            scratch.join("tmp"),
            scratch.join("target"),
        ] {
            own_dir_with(&*self.sys, &dir, uid)?;
        }
        let mut command = Command::new(&self.config.helper);
        command
            .args(self.command_line(uid, request))
            .env_clear()
            .envs(self.environment(scratch, &request.env))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = retry_busy(|| command.spawn())?;
        let out = drain(child.stdout.take().expect("piped stdout"));
        let err = drain(child.stderr.take().expect("piped stderr"));
        let deadline = Instant::now() + request.timeout.unwrap_or(self.config.timeout);
        let mut timed_out = false;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                self.kill_uid(uid);
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Ok(Outcome {
            success: status.success() && !timed_out,
            timed_out,
            stdout: out.join().unwrap_or_default(),
            stderr: err.join().unwrap_or_default(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct SandboxedCargo {
    exec: SandboxedExec,
}

impl SandboxedCargo {
    pub fn new(config: SandboxConfig, workspace: PathBuf) -> Self {
        Self {
            exec: SandboxedExec::new(config, workspace, ExecProfile::Cargo),
        }
    }

    pub fn command_line(&self, uid: u32, argv: &[String]) -> Vec<String> {
        self.exec
            .command_line(uid, &ExecRequest::new(argv.to_vec()))
    }

    pub fn environment(&self, target: &Path) -> Vec<(String, String)> {
        self.exec.environment(target, &[])
    }

    pub fn run(&self, argv: &[String]) -> std::io::Result<Outcome> {
        self.exec.run(&ExecRequest::new(argv.to_vec()))
    }

    pub fn run_json(&self, argv: &[String]) -> std::io::Result<Value> {
        let outcome = self.run(argv)?;
        Ok(report(argv, outcome))
    }
}

fn report(argv: &[String], outcome: Outcome) -> Value {
    json!({
        "stdout": outcome.stdout,
        "stderr": outcome.stderr,
        "success": outcome.success,
        "timed_out": outcome.timed_out,
        "command": argv.join(" "),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn run_arguments_parse_into_a_spec() {
        let spec = parse_run(&strings(&[
            "--uid",
            "20001",
            "--hide",
            "/repos",
            "--hide",
            "/etc/nanna",
            "--chdir",
            "/w",
            "--",
            "cargo",
            "check",
        ]))
        .unwrap();
        assert_eq!(spec.uid, 20001);
        assert_eq!(
            spec.hidden,
            vec![PathBuf::from("/repos"), PathBuf::from("/etc/nanna")]
        );
        assert_eq!(spec.chdir, PathBuf::from("/w"));
        assert_eq!(spec.program, strings(&["cargo", "check"]));
    }

    #[test]
    fn uids_outside_the_sandbox_range_are_refused() {
        for uid in ["0", "1000", "19999", "60000", "70000"] {
            let err = parse_run(&strings(&["--uid", uid, "--", "x"])).unwrap_err();
            assert!(err.contains("outside the sandbox range"), "{uid}: {err}");
        }
        assert!(kill_uid(0).is_err());
        assert!(kill_uid(1000).is_err());
    }

    #[test]
    fn malformed_arguments_are_refused() {
        assert!(parse_run(&strings(&["--uid"])).is_err());
        assert!(parse_run(&strings(&["--uid", "abc", "--", "x"])).is_err());
        assert!(parse_run(&strings(&["--bogus", "1", "--", "x"])).is_err());
    }

    #[test]
    fn allocated_uids_stay_in_range_and_differ() {
        let a = next_uid();
        let b = next_uid();
        assert_ne!(a, b);
        for uid in [a, b] {
            assert!((UID_BASE..UID_BASE + UID_SPAN).contains(&uid));
        }
    }

    fn config() -> SandboxConfig {
        SandboxConfig {
            helper: PathBuf::from("/bin/nanna-sandbox"),
            cargo_home: PathBuf::from("/cargo"),
            path: "/bin".to_string(),
            hidden: vec![PathBuf::from("/repos")],
            timeout: Duration::from_secs(5),
            cpu_secs: 10,
            fsize_bytes: 1024,
        }
    }

    #[test]
    fn the_cargo_environment_is_a_scrubbed_allow_list() {
        let cargo = SandboxedCargo::new(config(), PathBuf::from("/tmp/nanna-task-1"));
        let env = cargo.environment(Path::new("/tmp/scratch"));
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        for needed in [
            "PATH",
            "CARGO_HOME",
            "CARGO_NET_OFFLINE",
            "CARGO_TARGET_DIR",
            "HOME",
            "TMPDIR",
        ] {
            assert!(names.contains(&needed), "{needed}");
        }
        for forbidden in [
            "GITHUB_TOKEN",
            "NANNA_CONFIG_DIR",
            "SSH_AUTH_SOCK",
            "RUSTC_WRAPPER",
        ] {
            assert!(!names.contains(&forbidden), "{forbidden}");
        }
        let get = |k: &str| env.iter().find(|(n, _)| n == k).unwrap().1.clone();
        assert_eq!(get("CARGO_NET_OFFLINE"), "true");
        assert_eq!(get("CARGO_HOME"), "/cargo");
        assert_eq!(
            Path::new(&get("CARGO_TARGET_DIR")),
            Path::new("/tmp/scratch").join("target")
        );
    }

    #[test]
    fn the_command_line_carries_uid_limits_hides_and_the_program() {
        let cargo = SandboxedCargo::new(config(), PathBuf::from("/tmp/nanna-task-1"));
        let line = cargo.command_line(20005, &strings(&["cargo", "check", "--frozen"]));
        assert_eq!(line[0], "run");
        let spec = parse_run(&line[1..]).unwrap();
        assert_eq!(spec.uid, 20005);
        assert_eq!(spec.cpu_secs, 10);
        assert_eq!(spec.fsize_bytes, 1024);
        assert_eq!(spec.hidden, vec![PathBuf::from("/repos")]);
        assert_eq!(spec.chdir, PathBuf::from("/tmp/nanna-task-1"));
        assert_eq!(spec.program, strings(&["cargo", "check", "--frozen"]));
    }

    #[test]
    fn a_missing_helper_fails_the_probe_and_the_run() {
        let missing = Path::new("/nonexistent/nanna-sandbox");
        assert!(probe(missing).is_err());
        let mut cfg = config();
        cfg.helper = missing.to_path_buf();
        let cargo = SandboxedCargo::new(cfg, PathBuf::from("/tmp"));
        assert!(cargo.run(&strings(&["true"])).is_err());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn off_linux_every_entry_refuses_and_nothing_runs() {
        let program = std::env::current_exe().unwrap().display().to_string();
        let args = strings(&["run", "--uid", "20001", "--", &program, "--list"]);
        let spec = parse_run(&args[1..]).unwrap();
        assert_eq!(enter(&spec).unwrap_err(), UNSUPPORTED);
        assert_eq!(selftest().unwrap_err(), UNSUPPORTED);
        assert_eq!(kill_uid(UID_BASE).unwrap_err(), UNSUPPORTED);
        assert_eq!(probe(Path::new(&program)).unwrap_err(), UNSUPPORTED);
        assert_eq!(helper_main(&args), 126);
        let workspace = tempfile::tempdir().unwrap();
        let mut cfg = config();
        cfg.helper = PathBuf::from(&program);
        let cargo = SandboxedCargo::new(cfg, workspace.path().to_path_buf());
        let refused = cargo.run(&strings(&["cargo", "check"])).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(std::fs::read_dir(workspace.path()).unwrap().count(), 0);
    }

    #[test]
    fn helper_main_rejects_bad_usage() {
        assert_eq!(helper_main(&[]), 2);
        assert_eq!(helper_main(&strings(&["bogus"])), 2);
        assert_eq!(helper_main(&strings(&["kill-uid"])), 2);
        assert_eq!(helper_main(&strings(&["run", "--uid", "20000"])), 2);
        assert_eq!(helper_main(&strings(&["run", "--uid", "5", "--", "x"])), 2);
    }

    #[test]
    fn a_committed_lockfile_freezes_cargo_and_a_missing_one_stays_offline() {
        let argv = strings(&["cargo", "check", "--offline", "--package", "x"]);
        assert_eq!(
            lock_flags(&argv, true),
            strings(&["cargo", "check", "--frozen", "--package", "x"])
        );
        assert_eq!(lock_flags(&argv, false), argv);
    }

    #[test]
    fn a_report_carries_the_outcome_and_the_command_that_produced_it() {
        let outcome = Outcome {
            success: false,
            timed_out: true,
            stdout: "o".to_string(),
            stderr: "e".to_string(),
        };
        assert_eq!(
            report(&strings(&["cargo", "test"]), outcome),
            json!({
                "stdout": "o",
                "stderr": "e",
                "success": false,
                "timed_out": true,
                "command": "cargo test",
            })
        );
    }

    #[test]
    fn a_failing_reader_ends_the_drain_with_what_it_had() {
        struct Broken(bool);
        impl Read for Broken {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    return Err(std::io::Error::other("gone"));
                }
                buf[0] = b'k';
                Ok(1)
            }
        }
        assert_eq!(drain(Broken(false)).join().unwrap(), "k");
    }

    #[cfg(target_os = "linux")]
    mod on_linux {
        use super::*;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        fn without_root(check: impl FnOnce()) {
            if unsafe { libc::geteuid() } != 0 {
                check();
            }
        }

        fn script(dir: &Path, body: &str) -> PathBuf {
            let path = dir.join("helper");
            let text = format!("#!/bin/sh\n[ \"$1\" = ready ] && exit 0\n{body}\n");
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            while Command::new(&path).arg("ready").status().is_err() {}
            path
        }

        fn sandbox(helper: PathBuf, workspace: &Path, timeout: Duration) -> SandboxedCargo {
            let mut cfg = config();
            cfg.helper = helper;
            cfg.path = std::env::var("PATH").unwrap();
            cfg.timeout = timeout;
            SandboxedCargo::new(cfg, workspace.to_path_buf())
        }

        fn scratch_of(uid: u32) -> PathBuf {
            std::env::temp_dir().join(format!("nanna-exec-{uid}-{}", std::process::id()))
        }

        fn run_as(cargo: &SandboxedCargo, uid: u32, argv: &[String]) -> std::io::Result<Outcome> {
            let scratch = scratch_of(uid);
            let result = cargo
                .exec
                .run_leased(uid, &scratch, &ExecRequest::new(argv.to_vec()));
            let _ = std::fs::remove_dir_all(&scratch);
            result
        }

        fn limits_of(resource: libc::__rlimit_resource_t) -> libc::rlimit {
            let mut current = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(unsafe { libc::getrlimit(resource, &mut current) }, 0);
            current
        }

        #[test]
        fn limits_are_applied_and_a_refused_limit_is_reported() {
            limit_with(&RealSys, libc::RLIMIT_CORE as i32, 0).unwrap();
            let core = limits_of(libc::RLIMIT_CORE);
            assert_eq!((core.rlim_cur, core.rlim_max), (0, 0));
            let before = limits_of(libc::RLIMIT_NOFILE).rlim_max;
            let err = limit_with(&RealSys, libc::RLIMIT_NOFILE as i32, u64::MAX).unwrap_err();
            assert!(err.starts_with("setrlimit: "), "{err}");
            assert_eq!(limits_of(libc::RLIMIT_NOFILE).rlim_max, before);
        }

        #[test]
        fn hiding_skips_what_is_not_a_directory_and_reports_a_refused_mount() {
            let dir = tempfile::tempdir().unwrap();
            hide_with(&RealSys, &dir.path().join("absent")).unwrap();
            without_root(|| {
                std::fs::write(dir.path().join("kept"), "x").unwrap();
                let err = hide_with(&RealSys, dir.path()).unwrap_err();
                let named = format!("hide {}: ", dir.path().display());
                assert!(err.starts_with(&named), "{err}");
                assert!(dir.path().join("kept").exists());
            });
        }

        #[test]
        fn the_interface_list_names_the_loopback() {
            assert!(interfaces().unwrap().iter().any(|name| name == "lo"));
        }

        #[test]
        fn without_root_every_privileged_helper_verb_refuses() {
            without_root(|| {
                let uid = UID_BASE.to_string();
                assert!(selftest().unwrap_err().contains("must start as root"));
                assert_eq!(helper_main(&strings(&["selftest"])), 1);
                assert_eq!(helper_main(&strings(&["kill-uid", "5"])), 1);
                let run = strings(&["run", "--uid", &uid, "--", "/bin/true"]);
                assert_eq!(helper_main(&run), 126);
            });
        }

        #[test]
        fn a_program_that_cannot_be_executed_returns_the_reason() {
            let err = replace_process(&mut Command::new("bad\0program"));
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }

        #[test]
        fn a_helper_that_succeeds_passes_the_probe_and_its_complaint_fails_it() {
            let dir = tempfile::tempdir().unwrap();
            let ok = script(dir.path(), "[ \"$1\" = selftest ]");
            assert_eq!(probe(&ok), Ok(()));
            let dir = tempfile::tempdir().unwrap();
            let bad = script(dir.path(), "echo '  no namespaces  ' >&2; exit 1");
            assert_eq!(probe(&bad), Err("no namespaces".to_string()));
        }

        #[test]
        fn a_scratch_directory_is_private_and_ownership_is_only_changed_by_root() {
            let dir = tempfile::tempdir().unwrap();
            let own = dir.path().join("a/b");
            own_dir_with(&RealSys, &own, u32::MAX).unwrap();
            let mode = std::fs::metadata(&own).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            without_root(|| {
                own_dir_with(&RealSys, &own, UID_BASE).unwrap();
                let owner = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&own).unwrap());
                assert_ne!(owner, UID_BASE);
            });
        }

        #[test]
        fn the_helper_is_given_the_command_line_and_only_the_allow_listed_environment() {
            let dir = tempfile::tempdir().unwrap();
            let helper = script(dir.path(), "echo \"$@\"; env >&2");
            let cargo = sandbox(helper, dir.path(), Duration::from_secs(60));
            let scratch = dir.path().join("scratch");
            let argv = strings(&["cargo", "check"]);
            let outcome = cargo
                .exec
                .run_in(u32::MAX, &scratch, &ExecRequest::new(argv.clone()))
                .unwrap();
            assert!(outcome.success, "{outcome:?}");
            assert!(!outcome.timed_out);
            let line = cargo.command_line(u32::MAX, &argv).join(" ");
            assert_eq!(outcome.stdout.trim(), line);
            for (name, value) in cargo.environment(&scratch) {
                let pair = format!("{name}={value}");
                assert!(outcome.stderr.contains(&pair), "{pair}");
            }
            assert!(!outcome.stderr.contains("CARGO_MANIFEST_DIR"));
            for sub in ["home", "tmp", "target"] {
                assert!(scratch.join(sub).is_dir(), "{sub}");
            }
        }

        #[test]
        fn a_run_past_its_deadline_is_killed_with_its_children_and_reported() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("killed");
            let body = format!(
                "[ \"$1\" = kill-uid ] && echo \"$2\" > '{}' && exit 0\nsleep 600 & wait",
                log.display()
            );
            let helper = script(dir.path(), &body);
            let cargo = sandbox(helper, dir.path(), Duration::from_millis(200));
            let scratch = dir.path().join("scratch");
            let started = Instant::now();
            let outcome = cargo
                .exec
                .run_in(u32::MAX, &scratch, &ExecRequest::new(strings(&["x"])))
                .unwrap();
            assert!(started.elapsed() < Duration::from_secs(300));
            assert!(outcome.timed_out);
            assert!(!outcome.success);
            let killed = std::fs::read_to_string(log).unwrap();
            assert_eq!(killed.trim(), u32::MAX.to_string());
        }

        #[test]
        fn a_whole_run_freezes_only_a_committed_lockfile_and_cleans_up() {
            let dir = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let calls = dir.path().join("calls");
            let body = format!("echo \"$@\" >> '{}'", calls.display());
            let helper = script(dir.path(), &body);
            let cargo = sandbox(helper, workspace.path(), Duration::from_secs(60));
            let argv = strings(&["cargo", "check", "--offline"]);
            let lock = workspace.path().join("Cargo.lock");

            assert!(run_as(&cargo, u32::MAX, &argv).unwrap().success);
            assert!(!lock.exists());
            assert!(!scratch_of(u32::MAX).exists());

            std::fs::write(&lock, "committed").unwrap();
            assert!(run_as(&cargo, u32::MAX, &argv).unwrap().success);
            assert_eq!(std::fs::read_to_string(&lock).unwrap(), "committed");
            assert!(!scratch_of(u32::MAX).exists());

            let calls = std::fs::read_to_string(calls).unwrap();
            let lines: Vec<&str> = calls.lines().collect();
            assert_eq!(lines.len(), 4, "{calls}");
            assert!(lines[0].ends_with("-- cargo check --offline"), "{calls}");
            assert_eq!(lines[1], format!("kill-uid {}", u32::MAX));
            assert!(lines[2].ends_with("-- cargo check --frozen"), "{calls}");
        }

        #[test]
        fn a_run_that_cannot_start_the_helper_keeps_the_lockfile_and_removes_the_scratch() {
            without_root(|| {
                let workspace = tempfile::tempdir().unwrap();
                let lock = workspace.path().join("Cargo.lock");
                std::fs::write(&lock, "committed").unwrap();
                let helper = PathBuf::from("/nonexistent/helper");
                let cargo = sandbox(helper, workspace.path(), Duration::from_secs(60));
                let uid = UID_BASE + 7;
                let err = run_as(&cargo, uid, &strings(&["x"])).unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err:?}");
                assert_eq!(std::fs::read_to_string(&lock).unwrap(), "committed");
                assert!(!scratch_of(uid).exists());
                assert!(cargo.run_json(&strings(&["x"])).is_err());
            });
        }

        #[derive(Debug)]
        struct FakeSys {
            euid: u32,
            fail: Option<&'static str>,
            log: std::sync::Mutex<Vec<String>>,
        }

        impl FakeSys {
            fn root() -> Self {
                Self::failing(None)
            }

            fn failing(fail: Option<&'static str>) -> Self {
                Self {
                    euid: 0,
                    fail,
                    log: std::sync::Mutex::new(Vec::new()),
                }
            }

            fn step(&self, name: &'static str) -> i32 {
                self.log.lock().unwrap().push(name.to_string());
                i32::from(self.fail == Some(name))
            }

            fn calls(&self) -> Vec<String> {
                self.log.lock().unwrap().clone()
            }
        }

        impl Sys for FakeSys {
            fn euid(&self) -> u32 {
                self.euid
            }
            fn setgroups_none(&self) -> i32 {
                self.step("setgroups")
            }
            fn setresgid(&self, _id: u32) -> i32 {
                self.step("setresgid")
            }
            fn setresuid(&self, _id: u32) -> i32 {
                self.step("setresuid")
            }
            fn setrlimit(&self, resource: i32, _value: u64) -> i32 {
                if resource == libc::RLIMIT_CPU as i32 {
                    self.step("rlimit-cpu")
                } else if resource == libc::RLIMIT_FSIZE as i32 {
                    self.step("rlimit-fsize")
                } else {
                    self.step("rlimit-core")
                }
            }
            fn unshare(&self, flags: i32) -> i32 {
                let net = if flags & libc::CLONE_NEWNET != 0 {
                    "unshare-net"
                } else {
                    "unshare-host-net"
                };
                self.log.lock().unwrap().push(net.to_string());
                self.step("unshare")
            }
            fn make_mounts_private(&self) -> i32 {
                self.step("private")
            }
            fn mount_tmpfs(&self, _target: &std::ffi::CStr) -> i32 {
                self.step("hide")
            }
            fn prctl(&self, _option: i32, _arg: u64) -> i32 {
                self.step("no_new_privs")
            }
            fn kill_all(&self, signal: i32) -> i32 {
                assert_eq!(signal, libc::SIGKILL);
                self.step("kill")
            }
            fn chown(&self, _path: &std::ffi::CStr, _id: u32) -> i32 {
                self.step("chown")
            }
            fn chdir(&self, path: &Path) -> std::io::Result<()> {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("chdir {}", path.display()));
                if self.fail == Some("chdir") {
                    Err(std::io::Error::other("no such directory"))
                } else {
                    Ok(())
                }
            }
        }

        fn spec_hiding(dir: &Path, network: bool) -> RunSpec {
            RunSpec {
                uid: UID_BASE + 5,
                cpu_secs: 10,
                fsize_bytes: 20,
                hidden: vec![dir.to_path_buf(), dir.join("not-a-directory")],
                chdir: PathBuf::from("/work"),
                network,
                program: strings(&["x"]),
            }
        }

        #[test]
        fn a_root_helper_applies_every_step_in_order_and_skips_hiding_what_is_not_a_directory() {
            let dir = tempfile::tempdir().unwrap();
            let sys = FakeSys::root();

            enter_with(&sys, &spec_hiding(dir.path(), false)).unwrap();

            assert_eq!(
                sys.calls(),
                [
                    "rlimit-cpu",
                    "rlimit-fsize",
                    "rlimit-core",
                    "setgroups",
                    "setresgid",
                    "setresuid",
                    "unshare-net",
                    "unshare",
                    "private",
                    "hide",
                    "no_new_privs",
                    "chdir /work"
                ]
            );
        }

        #[test]
        fn a_helper_that_may_use_the_network_keeps_the_host_network_namespace() {
            let dir = tempfile::tempdir().unwrap();
            let sys = FakeSys::root();

            enter_with(&sys, &spec_hiding(dir.path(), true)).unwrap();

            assert!(sys.calls().contains(&"unshare-host-net".to_string()));
            assert!(!sys.calls().contains(&"unshare-net".to_string()));
        }

        #[test]
        fn every_failing_step_stops_the_helper_with_a_named_error_and_nothing_after_it() {
            let dir = tempfile::tempdir().unwrap();
            let order = [
                ("rlimit-cpu", "setrlimit"),
                ("rlimit-fsize", "setrlimit"),
                ("rlimit-core", "setrlimit"),
                ("setgroups", "setgroups"),
                ("setresgid", "setresgid"),
                ("setresuid", "setresuid"),
                ("unshare", "unshare"),
                ("private", "make mounts private"),
                ("hide", "hide"),
                ("no_new_privs", "no_new_privs"),
                ("chdir", "chdir"),
            ];
            for (step, label) in order {
                let sys = FakeSys::failing(Some(step));
                let error = enter_with(&sys, &spec_hiding(dir.path(), false)).unwrap_err();
                assert!(error.contains(label), "{step}: {error}");
                let calls = sys.calls();
                let last = calls.last().unwrap();
                assert!(
                    last == step || last.starts_with("chdir"),
                    "{step}: {calls:?}"
                );
            }
        }

        #[test]
        fn a_helper_without_root_refuses_before_changing_anything() {
            let sys = FakeSys {
                euid: 1000,
                ..FakeSys::root()
            };
            let dir = tempfile::tempdir().unwrap();

            let error = enter_with(&sys, &spec_hiding(dir.path(), false)).unwrap_err();

            assert!(error.contains("must start as root"));
            assert!(sys.calls().is_empty());
        }

        #[test]
        fn killing_a_uid_drops_to_it_first_and_signals_everything_it_can() {
            let sys = FakeSys::root();
            kill_all_as_with(&sys, UID_BASE + 1).unwrap();
            assert_eq!(sys.calls(), ["setgroups", "setresgid", "setresuid", "kill"]);

            let refused = FakeSys::failing(Some("setresuid"));
            assert!(kill_all_as_with(&refused, UID_BASE + 1).is_err());
            assert!(!refused.calls().contains(&"kill".to_string()));
        }

        #[test]
        fn ownership_is_changed_only_by_root_and_a_refused_change_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("f");
            std::fs::write(&file, "").unwrap();

            let user = FakeSys {
                euid: 1000,
                ..FakeSys::root()
            };
            chown_to_with(&user, &file, UID_BASE).unwrap();
            assert!(user.calls().is_empty());

            let root = FakeSys::root();
            chown_to_with(&root, &file, UID_BASE).unwrap();
            assert_eq!(root.calls(), ["chown"]);

            let refusing = FakeSys::failing(Some("chown"));
            assert!(chown_to_with(&refusing, &file, UID_BASE).is_err());

            let nul = Path::new(std::ffi::OsStr::from_bytes(b"a\0b"));
            assert!(chown_to_with(&FakeSys::root(), nul, UID_BASE).is_err());

            let scratch = dir.path().join("own/me");
            own_dir_with(&FakeSys::root(), &scratch, UID_BASE).unwrap();
            assert!(scratch.is_dir());
        }

        #[test]
        fn a_run_whose_lock_placeholder_cannot_be_owned_fails_and_leaves_no_lock_behind() {
            let dir = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let exec = SandboxedExec::new(
                fake_config(fake_helper(dir.path())),
                workspace.path().to_path_buf(),
                ExecProfile::Cargo,
            )
            .with_sys(std::sync::Arc::new(FakeSys::failing(Some("chown"))));

            let error = exec
                .run_leased(UID_BASE + 3, scratch.path(), &request(&["cargo", "check"]))
                .unwrap_err();

            assert!(!error.to_string().is_empty());
            assert!(!workspace.path().join("Cargo.lock").exists());
        }

        #[test]
        fn the_real_syscall_wrappers_do_nothing_harmful_without_root() {
            without_root(|| {
                let sys = RealSys;
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("f");
                std::fs::write(&file, "").unwrap();
                let path = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
                let uid = unsafe { libc::geteuid() };

                assert_eq!(sys.euid(), uid);
                assert_eq!(sys.setrlimit(libc::RLIMIT_CORE as i32, 0), 0);
                assert_eq!(sys.unshare(0), 0);
                assert_ne!(sys.make_mounts_private(), 0);
                assert_ne!(sys.mount_tmpfs(&path), 0);
                assert!(sys.prctl(libc::PR_GET_NO_NEW_PRIVS, 0) >= 0);
                let _ = sys.kill_all(0);
                let _ = sys.chown(&path, uid);
                sys.chdir(&std::env::current_dir().unwrap()).unwrap();
                assert!(sys.chdir(&dir.path().join("absent")).is_err());
            });
        }

        #[test]
        fn the_real_helper_refuses_without_root_and_reports_an_unrunnable_program() {
            without_root(|| {
                let spec = spec_hiding(Path::new("/"), false);
                assert!(RealHelper.enter(&spec).is_err());
                assert!(RealHelper.selftest().is_err());
                assert!(RealHelper.kill_uid(1).is_err());
                let error = RealHelper.exec(&mut Command::new("bad\0program"));
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            });
        }
    }

    #[derive(Default)]
    struct FakeHelper {
        enter: Option<String>,
        selftest: Option<String>,
        kill: Option<String>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl Helper for FakeHelper {
        fn enter(&self, spec: &RunSpec) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("enter {}", spec.uid));
            self.enter.clone().map_or(Ok(()), Err)
        }
        fn selftest(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("selftest".to_string());
            self.selftest.clone().map_or(Ok(()), Err)
        }
        fn kill_uid(&self, uid: u32) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("kill {uid}"));
            self.kill.clone().map_or(Ok(()), Err)
        }
        fn exec(&self, command: &mut Command) -> std::io::Error {
            self.calls
                .lock()
                .unwrap()
                .push(format!("exec {}", command.get_program().to_string_lossy()));
            std::io::Error::other("exec failed")
        }
    }

    #[test]
    fn the_helper_entry_point_dispatches_each_verb_and_maps_failures_to_exit_codes() {
        let ok = FakeHelper::default();
        assert_eq!(helper_main_with(&ok, &strings(&["selftest"])), 0);
        assert_eq!(helper_main_with(&ok, &strings(&["kill-uid", "20005"])), 0);
        assert_eq!(helper_main_with(&ok, &strings(&["kill-uid"])), 2);
        assert_eq!(helper_main_with(&ok, &strings(&["kill-uid", "x"])), 2);
        assert_eq!(
            helper_main_with(&ok, &strings(&["run", "--uid", "20005", "--", "prog", "a"])),
            127
        );
        assert_eq!(
            ok.calls.lock().unwrap().clone(),
            ["selftest", "kill 20005", "enter 20005", "exec prog"]
        );
        assert_eq!(
            helper_main_with(&ok, &strings(&["run", "--uid", "20005", "--"])),
            2
        );
        assert_eq!(
            helper_main_with(&ok, &strings(&["run", "--uid", "5", "--", "x"])),
            2
        );
        assert_eq!(helper_main_with(&ok, &strings(&["nope"])), 2);
        assert_eq!(helper_main_with(&ok, &[]), 2);

        let failing = FakeHelper {
            enter: Some("no".to_string()),
            selftest: Some("no".to_string()),
            kill: Some("no".to_string()),
            ..FakeHelper::default()
        };
        assert_eq!(helper_main_with(&failing, &strings(&["selftest"])), 1);
        assert_eq!(
            helper_main_with(&failing, &strings(&["kill-uid", "20005"])),
            1
        );
        assert_eq!(
            helper_main_with(&failing, &strings(&["run", "--uid", "20005", "--", "p"])),
            126
        );
    }

    #[test]
    fn the_selftest_wants_a_private_network_and_passes_the_entry_error_through() {
        let lo = || Ok(strings(&["lo"]));
        assert_eq!(selftest_with(|_| Ok(()), lo), Ok(()));
        let leaky = selftest_with(|_| Ok(()), || Ok(strings(&["lo", "eth0"])));
        assert!(leaky.unwrap_err().contains("not private"));
        assert_eq!(
            selftest_with(|_| Err("no root".to_string()), lo),
            Err("no root".to_string())
        );
        assert_eq!(
            selftest_with(|_| Ok(()), || Err("no proc".to_string())),
            Err("no proc".to_string())
        );
    }

    #[test]
    fn output_is_capped() {
        let big = vec![b'a'; OUTPUT_CAP * 2];
        let kept = drain(std::io::Cursor::new(big)).join().unwrap();
        assert_eq!(kept.len(), OUTPUT_CAP);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn fake_helper(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("nanna-sandbox");
        let script = r#"#!/bin/sh
dir=${0%/*}
case "$1" in
kill-uid) echo "kill $2" >> "$dir/log"; exit 0;;
run)
  shift
  while [ $# -gt 0 ]; do
    case "$1" in
      --uid) echo "run $2" >> "$dir/log"; shift 2;;
      --network) echo "network $2" >> "$dir/log"; shift 2;;
      --chdir) cd "$2" || exit 126; shift 2;;
      --) shift; break;;
      *) shift 2;;
    esac
  done
  exec "$@";;
esac
exit 2
"#;
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn fake_log(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn fake_config(helper: PathBuf) -> SandboxConfig {
        SandboxConfig {
            helper,
            cargo_home: PathBuf::from("/cargo"),
            path: std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
            hidden: Vec::new(),
            timeout: Duration::from_secs(20),
            cpu_secs: 60,
            fsize_bytes: 1 << 30,
        }
    }

    fn request(parts: &[&str]) -> ExecRequest {
        ExecRequest::new(strings(parts))
    }

    #[test]
    fn a_stack_config_without_a_cargo_home_uses_an_empty_one_and_needs_a_helper() {
        let mut env = crate::exec_capabilities::Environment {
            path_dirs: vec![PathBuf::from("/usr/bin")],
            cargo_home: None,
            cargo_home_read_only: false,
            offline: false,
            is_root: true,
            helper: Some(PathBuf::from("/bin/nanna-sandbox")),
            isolation: Ok(()),
            hidden: vec![PathBuf::from("/repos")],
        };
        let config = SandboxConfig::for_stack(&env).unwrap();
        assert_eq!(config.cargo_home, PathBuf::new());
        assert_eq!(config.helper, PathBuf::from("/bin/nanna-sandbox"));
        assert!(SandboxConfig::from_environment(&env).is_none());
        env.helper = None;
        assert!(SandboxConfig::for_stack(&env).is_none());
    }

    #[test]
    fn a_uid_is_signalled_only_inside_the_sandbox_range() {
        assert!(kill_uid_with(5, |_| Ok(()))
            .unwrap_err()
            .contains("outside"));
        assert_eq!(kill_uid_with(UID_BASE, |_| Ok(())), Ok(()));
        assert_eq!(
            kill_uid_with(UID_BASE + 1, |uid| Err(format!("no {uid}"))),
            Err(format!("no {}", UID_BASE + 1))
        );
    }

    #[test]
    fn an_exec_reports_the_workspace_it_runs_in() {
        let exec = SandboxedExec::new(config(), PathBuf::from("/w"), ExecProfile::Generic);
        assert_eq!(exec.workspace(), Path::new("/w"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cargo_run_as_json_carries_the_outcome_and_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cargo = SandboxedCargo::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
        );
        let report = cargo.run_json(&strings(&["echo", "built"])).unwrap();
        assert_eq!(report["success"], true);
        assert_eq!(report["stdout"], "built\n");
        assert_eq!(report["command"], "echo built");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_executable_is_retried_and_other_errors_are_not() {
        let mut calls = 0;
        let result = retry_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(result.unwrap(), 3);
        let mut other_calls = 0;
        let result: std::io::Result<()> = retry_busy(|| {
            other_calls += 1;
            Err(std::io::Error::from_raw_os_error(libc::ENOENT))
        });
        assert!(result.is_err());
        assert_eq!(other_calls, 1);
    }

    #[test]
    fn network_defaults_off_in_run_arguments() {
        let spec = parse_run(&strings(&["--uid", "20001", "--", "x"])).unwrap();
        assert!(!spec.network);
        let spec = parse_run(&strings(&[
            "--uid",
            "20001",
            "--network",
            "true",
            "--",
            "x",
        ]))
        .unwrap();
        assert!(spec.network);
        assert!(parse_run(&strings(&[
            "--uid",
            "20001",
            "--network",
            "maybe",
            "--",
            "x"
        ]))
        .is_err());
    }

    #[test]
    fn the_generic_environment_carries_no_cargo_variables() {
        let exec = SandboxedExec::new(config(), PathBuf::from("/w"), ExecProfile::Generic);
        let env = exec.environment(
            Path::new("/tmp/scratch"),
            &[("GOFLAGS".to_string(), "-mod=vendor".to_string())],
        );
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        for needed in ["PATH", "HOME", "TMPDIR", "LANG", "GOFLAGS"] {
            assert!(names.contains(&needed), "{needed}");
        }
        assert!(names.iter().all(|n| !n.starts_with("CARGO")), "{names:?}");
    }

    #[test]
    fn the_cargo_profile_environment_adds_the_cargo_variables() {
        let exec = SandboxedExec::new(config(), PathBuf::from("/w"), ExecProfile::Cargo);
        let env = exec.environment(Path::new("/tmp/scratch"), &[]);
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        for needed in [
            "CARGO_HOME",
            "CARGO_NET_OFFLINE",
            "CARGO_TARGET_DIR",
            "CARGO_INCREMENTAL",
        ] {
            assert!(names.contains(&needed), "{needed}");
        }
    }

    #[test]
    fn the_network_flag_needs_both_the_verb_and_the_caller() {
        let mut req = request(&["x"]);
        let denied = SandboxedExec::new(config(), PathBuf::from("/w"), ExecProfile::Generic);
        let allowed = denied.clone().with_network_allowed(true);
        let flag = |exec: &SandboxedExec, req: &ExecRequest| {
            parse_run(&exec.command_line(20001, req)[1..])
                .unwrap()
                .network
        };
        assert!(!flag(&denied, &req));
        assert!(!flag(&allowed, &req));
        req.network = true;
        assert!(!flag(&denied, &req));
        assert!(flag(&allowed, &req));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_generic_run_executes_the_argv_without_a_shell_and_captures_output() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let exec = SandboxedExec::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
            ExecProfile::Generic,
        );
        let outcome = exec
            .run(&request(&[
                "/bin/sh",
                "-c",
                "echo out; echo err >&2; pwd; exit 3",
            ]))
            .unwrap();
        assert!(!outcome.success);
        assert!(!outcome.timed_out);
        assert!(outcome.stdout.starts_with("out\n"));
        assert!(outcome
            .stdout
            .trim_end()
            .ends_with(work.path().file_name().unwrap().to_str().unwrap()));
        assert_eq!(outcome.stderr, "err\n");
        let literal = exec.run(&request(&["echo", "$HOME;", "`x`"])).unwrap();
        assert_eq!(literal.stdout, "$HOME; `x`\n");
        assert!(literal.success);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_generic_run_sees_only_the_scrubbed_environment_and_never_touches_the_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let exec = SandboxedExec::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
            ExecProfile::Generic,
        );
        let mut req = request(&["env"]);
        req.env.push(("STACK_VAR".to_string(), "1".to_string()));
        let outcome = exec.run(&req).unwrap();
        assert!(outcome.stdout.contains("STACK_VAR=1"));
        assert!(!outcome.stdout.contains("CARGO"));
        assert!(!work.path().join("Cargo.lock").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cargo_run_freezes_with_a_lockfile_and_removes_a_placeholder_one() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cargo = SandboxedCargo::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
        );
        let outcome = cargo
            .run(&strings(&["echo", "cargo", "--offline"]))
            .unwrap();
        assert_eq!(outcome.stdout, "cargo --offline\n");
        assert!(!work.path().join("Cargo.lock").exists());
        std::fs::write(work.path().join("Cargo.lock"), "x").unwrap();
        let outcome = cargo
            .run(&strings(&["echo", "cargo", "--offline"]))
            .unwrap();
        assert_eq!(outcome.stdout, "cargo --frozen\n");
        let env = cargo.run(&strings(&["env"])).unwrap().stdout;
        assert!(env.contains("CARGO_NET_OFFLINE=true"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_helper_is_asked_for_network_only_when_both_sides_allow_it() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let exec = SandboxedExec::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
            ExecProfile::Generic,
        )
        .with_network_allowed(true);
        let mut req = request(&["true"]);
        exec.run(&req).unwrap();
        assert!(!fake_log(dir.path())
            .iter()
            .any(|l| l.starts_with("network")));
        req.network = true;
        exec.run(&req).unwrap();
        assert!(fake_log(dir.path()).contains(&"network true".to_string()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_timeout_kills_the_run_and_the_uid() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let exec = SandboxedExec::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
            ExecProfile::Generic,
        );
        let mut req = request(&["sleep", "30"]);
        req.timeout = Some(Duration::from_millis(300));
        let started = Instant::now();
        let outcome = exec.run(&req).unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.success);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(fake_log(dir.path()).iter().any(|l| l.starts_with("kill ")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_leased_run_keeps_the_scratch_and_reuses_the_uid() {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let exec = SandboxedExec::new(
            fake_config(fake_helper(dir.path())),
            work.path().to_path_buf(),
            ExecProfile::Generic,
        );
        exec.run_leased(
            20007,
            scratch.path(),
            &request(&["/bin/sh", "-c", "echo kept > $TMPDIR/f"]),
        )
        .unwrap();
        let second = exec
            .run_leased(
                20007,
                scratch.path(),
                &request(&["/bin/sh", "-c", "cat $TMPDIR/f"]),
            )
            .unwrap();
        assert_eq!(second.stdout, "kept\n");
        let log = fake_log(dir.path());
        assert_eq!(log.iter().filter(|l| *l == "run 20007").count(), 2);
        assert_eq!(log.iter().filter(|l| *l == "kill 20007").count(), 2);
    }
}
