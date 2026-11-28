use crate::sidecar::RunOutput;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::process::Child;
use std::time::{Duration, Instant};

const CHUNK: usize = 64 * 1024;
const SLICE: Duration = Duration::from_millis(10);
const LINGER: Duration = Duration::from_millis(200);
const CHUNKS_AFTER_EXIT: u32 = 64;
const REAP_LIMIT: Duration = Duration::from_secs(5);
const HIGHEST_SCANNED: RawFd = 65_536;

struct Pipe<R> {
    source: Option<R>,
    captured: Vec<u8>,
}

impl<R: Read + AsRawFd> Pipe<R> {
    fn new(source: Option<R>) -> io::Result<Self> {
        if let Some(source) = &source {
            set_nonblocking(source.as_raw_fd())?;
        }
        Ok(Self {
            source,
            captured: Vec::new(),
        })
    }

    fn pump(&mut self, buffer: &mut [u8]) -> io::Result<bool> {
        let Some(source) = &mut self.source else {
            return Ok(false);
        };
        match source.read(buffer) {
            Ok(0) => {
                self.source = None;
                Ok(false)
            }
            Ok(read) => {
                self.captured.extend_from_slice(&buffer[..read]);
                Ok(true)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn descriptor(&self) -> Option<RawFd> {
        self.source.as_ref().map(AsRawFd::as_raw_fd)
    }
}

fn set_nonblocking(descriptor: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_readable(descriptors: impl Iterator<Item = RawFd>) {
    let mut polled: Vec<libc::pollfd> = descriptors
        .map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    if polled.is_empty() {
        std::thread::sleep(SLICE);
        return;
    }
    let millis = libc::c_int::try_from(SLICE.as_millis()).unwrap_or(libc::c_int::MAX);
    let ready = unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, millis) };
    if ready < 0 {
        std::thread::sleep(SLICE);
    }
}

trait Reapable: Send + 'static {
    fn exited(&mut self) -> io::Result<bool>;
    fn wait_out(&mut self) -> io::Result<()>;
}

impl Reapable for Child {
    fn exited(&mut self) -> io::Result<bool> {
        Ok(self.try_wait()?.is_some())
    }

    fn wait_out(&mut self) -> io::Result<()> {
        self.wait().map(drop)
    }
}

fn reap_within(mut child: impl Reapable, limit: Duration) {
    let start = Instant::now();
    loop {
        match child.exited() {
            Ok(true) => return,
            Ok(false) if start.elapsed() < limit => std::thread::sleep(SLICE),
            Ok(false) => break,
            Err(error) => {
                tracing::warn!(%error, "a child could not be polled");
                break;
            }
        }
    }
    let reaper = std::thread::Builder::new()
        .name("nanna-model-reaper".to_string())
        .spawn(move || {
            if let Err(error) = child.wait_out() {
                tracing::warn!(%error, "a child could not be reaped");
            }
        });
    if let Err(error) = reaper {
        tracing::warn!(%error, "a child will not be reaped");
    }
}

pub(super) fn close_inherited_on_exec() {
    const FIRST: RawFd = 3;
    #[cfg(target_os = "linux")]
    {
        let marked = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                FIRST as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if marked == 0 {
            return;
        }
    }
    mark_up_to_open_max(FIRST);
}

fn mark_up_to_open_max(first: RawFd) {
    let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let end = RawFd::try_from(open_max)
        .unwrap_or(HIGHEST_SCANNED)
        .clamp(first, HIGHEST_SCANNED);
    mark_close_on_exec(first..end);
}

fn mark_close_on_exec(descriptors: std::ops::Range<RawFd>) {
    for descriptor in descriptors {
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
        if flags >= 0 {
            unsafe {
                libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

pub(super) fn kill_and_reap(mut child: Child) {
    if matches!(child.try_wait(), Ok(None)) {
        if let Ok(group) = libc::pid_t::try_from(child.id()) {
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
        if let Err(error) = child.kill() {
            tracing::warn!(%error, "a child could not be killed");
        }
    }
    reap_within(child, REAP_LIMIT);
}

pub(super) fn collect(child: &mut Child, timeout: Duration) -> io::Result<RunOutput> {
    let mut out = Pipe::new(child.stdout.take())?;
    let mut err = Pipe::new(child.stderr.take())?;
    let mut buffer = vec![0_u8; CHUNK];
    let start = Instant::now();
    let mut quiet_since: Option<Instant> = None;
    loop {
        let status = child.try_wait()?;
        let read_out = out.pump(&mut buffer)?;
        let read_err = err.pump(&mut buffer)?;
        let progressed = read_out || read_err;
        let expired = start.elapsed() >= timeout;
        if let Some(status) = status {
            let closed = out.source.is_none() && err.source.is_none();
            let lingered = if progressed {
                quiet_since = None;
                false
            } else {
                quiet_since.get_or_insert_with(Instant::now).elapsed() >= LINGER
            };
            if closed || lingered || expired {
                return Ok(RunOutput {
                    success: status.success(),
                    stdout: String::from_utf8_lossy(&out.captured).into_owned(),
                    stderr: String::from_utf8_lossy(&err.captured).into_owned(),
                });
            }
        } else if expired {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the command outlived its deadline",
            ));
        }
        if !progressed {
            wait_readable(out.descriptor().into_iter().chain(err.descriptor()));
        }
    }
}

#[derive(Default)]
struct LineMatcher {
    line: Vec<u8>,
    overlong: bool,
}

impl LineMatcher {
    fn feed(&mut self, bytes: &[u8], wanted: &[u8]) -> bool {
        for byte in bytes {
            if *byte == b'\n' {
                if !self.overlong && self.line == wanted {
                    return true;
                }
                self.line.clear();
                self.overlong = false;
            } else if self.line.len() < wanted.len() {
                self.line.push(*byte);
            } else {
                self.overlong = true;
            }
        }
        false
    }
}

pub(super) fn await_line(child: &mut Child, wanted: &str, timeout: Duration) -> io::Result<()> {
    let mut pipe = Pipe::new(child.stdout.take())?;
    let mut buffer = vec![0_u8; CHUNK];
    let mut matcher = LineMatcher::default();
    let start = Instant::now();
    loop {
        let status = child.try_wait()?;
        let reads = if status.is_some() {
            CHUNKS_AFTER_EXIT
        } else {
            1
        };
        let mut progressed = false;
        for _ in 0..reads {
            if !pipe.pump(&mut buffer)? {
                break;
            }
            progressed = true;
            let found = matcher.feed(&pipe.captured, wanted.as_bytes());
            pipe.captured.clear();
            if found {
                return Ok(());
            }
        }
        if let Some(status) = status {
            return Err(io::Error::other(format!(
                "the watchdog exited before it was ready: {status}"
            )));
        }
        if start.elapsed() >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the watchdog did not report ready in time",
            ));
        }
        if !progressed {
            wait_readable(pipe.descriptor().into_iter());
        }
    }
}

pub(super) fn silence_stdout() -> io::Result<()> {
    let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver, Sender};

    struct Stuck {
        release: Receiver<()>,
        reaped: Sender<()>,
    }

    impl Reapable for Stuck {
        fn exited(&mut self) -> io::Result<bool> {
            Ok(false)
        }

        fn wait_out(&mut self) -> io::Result<()> {
            let _ = self.release.recv();
            let _ = self.reaped.send(());
            Ok(())
        }
    }

    #[test]
    fn the_fallback_marks_an_inheritable_descriptor_close_on_exec() {
        let null = std::fs::File::open("/dev/null").expect("open /dev/null");
        let inheritable = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 800) };
        assert!(inheritable >= 800, "{}", io::Error::last_os_error());
        let flags = || unsafe { libc::fcntl(inheritable, libc::F_GETFD) };
        assert_eq!(flags() & libc::FD_CLOEXEC, 0);
        mark_close_on_exec(inheritable..inheritable + 1);
        let marked = flags();
        unsafe {
            libc::close(inheritable);
        }
        assert_eq!(marked & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }

    struct Unpollable {
        waited: Sender<()>,
    }

    impl Reapable for Unpollable {
        fn exited(&mut self) -> io::Result<bool> {
            Err(io::Error::other("cannot poll"))
        }

        fn wait_out(&mut self) -> io::Result<()> {
            let _ = self.waited.send(());
            Err(io::Error::other("cannot wait"))
        }
    }

    #[test]
    fn a_child_that_cannot_be_polled_is_handed_to_the_reaper() {
        let (waited, done) = mpsc::channel();
        reap_within(Unpollable { waited }, Duration::from_secs(30));
        done.recv_timeout(Duration::from_secs(30))
            .expect("a reaper waits for the child");
    }

    #[test]
    fn a_child_still_running_at_the_limit_is_reaped_afterwards() {
        let child = std::process::Command::new("sleep")
            .arg("0.3")
            .spawn()
            .expect("spawn sleep");
        let status = std::path::PathBuf::from(format!("/proc/{}", child.id()));
        reap_within(child, Duration::ZERO);
        let start = Instant::now();
        while status.exists() {
            assert!(start.elapsed() < Duration::from_secs(30), "never reaped");
            std::thread::sleep(SLICE);
        }
    }

    struct Failing {
        descriptor: std::fs::File,
        kind: io::ErrorKind,
    }

    impl Read for Failing {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(self.kind.into())
        }
    }

    impl AsRawFd for Failing {
        fn as_raw_fd(&self) -> RawFd {
            self.descriptor.as_raw_fd()
        }
    }

    fn pump_failing(kind: io::ErrorKind) -> io::Result<bool> {
        let descriptor = std::fs::File::open("/dev/null").expect("open /dev/null");
        let mut pipe = Pipe::new(Some(Failing { descriptor, kind })).expect("pipe");
        pipe.pump(&mut [0; 8])
    }

    #[test]
    fn a_pipe_retries_transient_read_errors_and_reports_the_others() {
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::Interrupted] {
            assert!(matches!(pump_failing(kind), Ok(false)), "{kind:?}");
        }
        let failed = pump_failing(io::ErrorKind::BrokenPipe);
        assert_eq!(
            failed.map_err(|error| error.kind()),
            Err(io::ErrorKind::BrokenPipe)
        );
    }

    #[test]
    fn a_missing_pipe_yields_nothing() {
        let mut pipe = Pipe::<std::fs::File>::new(None).expect("pipe");
        assert!(matches!(pipe.pump(&mut [0; 8]), Ok(false)));
        assert_eq!(pipe.descriptor(), None);
    }

    #[test]
    fn an_invalid_descriptor_cannot_be_made_non_blocking() {
        assert!(set_nonblocking(-1).is_err());
    }

    fn in_own_process(variable: &str, test: &str) -> bool {
        if std::env::var_os(variable).is_some() {
            return true;
        }
        let name = format!("model_lifecycle::sys::tests::{test}");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", &name, "--test-threads=1"])
            .env(variable, "1")
            .output()
            .expect("run the isolated child");
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{printed}");
        assert!(printed.contains("1 passed"), "{printed}");
        false
    }

    #[test]
    fn a_rejected_poll_still_waits_one_slice() {
        if !in_own_process(
            "NANNA_ML_POLLING_CHILD",
            "a_rejected_poll_still_waits_one_slice",
        ) {
            return;
        }
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        limit.rlim_cur = 64;
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let count = RawFd::try_from(limit.rlim_cur).expect("descriptor limit") + 1;
        let start = Instant::now();
        wait_readable((0..count).map(|_| -1));
        assert!(start.elapsed() >= SLICE);
    }

    fn assert_marks_close_on_exec(floor: RawFd, mark: impl FnOnce()) {
        let null = std::fs::File::open("/dev/null").expect("open /dev/null");
        let inheritable = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, floor) };
        assert!(inheritable >= floor, "{}", io::Error::last_os_error());
        let flags = || unsafe { libc::fcntl(inheritable, libc::F_GETFD) };
        assert_eq!(flags() & libc::FD_CLOEXEC, 0);
        mark();
        let marked = flags();
        unsafe {
            libc::close(inheritable);
        }
        assert_eq!(marked & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }

    #[test]
    fn every_inherited_descriptor_becomes_close_on_exec() {
        if !in_own_process(
            "NANNA_ML_MARKING_CHILD",
            "every_inherited_descriptor_becomes_close_on_exec",
        ) {
            return;
        }
        assert_marks_close_on_exec(800, close_inherited_on_exec);
    }

    #[test]
    fn the_fallback_scan_reaches_up_to_the_descriptor_limit() {
        assert_marks_close_on_exec(900, || mark_up_to_open_max(900));
    }

    #[test]
    fn a_child_that_cannot_be_reaped_does_not_block_the_caller() {
        let (release, held) = mpsc::channel();
        let (reaped, done) = mpsc::channel();
        let (returned, back) = mpsc::channel();
        std::thread::spawn(move || {
            let child = Stuck {
                release: held,
                reaped,
            };
            reap_within(child, Duration::from_millis(100));
            let _ = returned.send(());
        });
        back.recv_timeout(Duration::from_secs(30))
            .expect("the caller returns although the child is stuck");
        assert!(done.try_recv().is_err(), "reaped before it could be");
        release
            .send(())
            .expect("a reaper still waits for the child");
        done.recv_timeout(Duration::from_secs(30))
            .expect("the child is reaped later");
    }
}
