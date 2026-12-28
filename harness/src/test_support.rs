static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn hold_path_async() -> tokio::sync::MutexGuard<'static, ()> {
    PATH_LOCK.lock().await
}

#[cfg(unix)]
mod fake {
    use super::PATH_LOCK;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn settle_executable(bin: &Path) {
        for _ in 0..200 {
            match std::process::Command::new(bin)
                .arg("--settle")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
            {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => return,
            }
        }
    }

    pub(crate) struct FakePodman {
        dir: TempDir,
        old_path: Option<OsString>,
        guard: Option<tokio::sync::MutexGuard<'static, ()>>,
    }

    impl FakePodman {
        pub(crate) fn install(fail_on: Option<&str>) -> Self {
            Self::with_guard(PATH_LOCK.blocking_lock(), fail_on)
        }

        pub(crate) async fn install_async(fail_on: Option<&str>) -> Self {
            Self::with_guard(PATH_LOCK.lock().await, fail_on)
        }

        pub(crate) async fn install_without_runtime_async() -> Self {
            let guard = PATH_LOCK.lock().await;
            let dir = TempDir::new().unwrap();
            let old_path = std::env::var_os("PATH");
            std::env::set_var("PATH", dir.path());
            Self {
                dir,
                old_path,
                guard: Some(guard),
            }
        }

        pub(crate) async fn install_docker_only_async() -> Self {
            Self::install_isolated_async("docker", "echo \"$@\" >> \"${0%/*}/calls.log\"\nexit 0")
                .await
        }

        pub(crate) async fn install_isolated_async(name: &str, body: &str) -> Self {
            let guard = PATH_LOCK.lock().await;
            let dir = TempDir::new().unwrap();
            let bin = dir.path().join(name);
            std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
            settle_executable(&bin);
            let _ = std::fs::remove_file(dir.path().join("calls.log"));
            let old_path = std::env::var_os("PATH");
            std::env::set_var("PATH", dir.path());
            Self {
                dir,
                old_path,
                guard: Some(guard),
            }
        }

        pub(crate) async fn install_scripted_async(extra: &str) -> Self {
            Self::with_script(PATH_LOCK.lock().await, None, extra)
        }

        fn with_guard(guard: tokio::sync::MutexGuard<'static, ()>, fail_on: Option<&str>) -> Self {
            Self::with_script(guard, fail_on, "")
        }

        fn with_script(
            guard: tokio::sync::MutexGuard<'static, ()>,
            fail_on: Option<&str>,
            extra: &str,
        ) -> Self {
            let dir = TempDir::new().unwrap();
            let log = dir.path().join("calls.log");
            let env_log = dir.path().join("env.log");
            let fail_case = fail_on
                .map(|prefix| {
                    format!("case \"$*\" in \"{prefix}\"*) echo boom >&2; exit 1;; esac\n")
                })
                .unwrap_or_default();
            let script = format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> '{log}'\n\
                 prev=\n\
                 for a in \"$@\"; do\n\
                 if [ \"$prev\" = \"--env-file\" ]; then cat \"$a\" >> '{env_log}'; fi\n\
                 prev=$a\n\
                 done\n\
                 {fail_case}\
                 d=$(dirname \"$0\")\n\
                 {extra}\n\
                 exit 0\n",
                log = log.display(),
                env_log = env_log.display(),
            );
            let bin = dir.path().join("podman");
            std::fs::write(&bin, script).unwrap();
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
            settle_executable(&bin);
            let _ = std::fs::remove_file(&log);
            let _ = std::fs::remove_file(&env_log);

            let old_path = std::env::var_os("PATH");
            let mut paths = vec![dir.path().to_path_buf()];
            if let Some(old) = &old_path {
                paths.extend(std::env::split_paths(old));
            }
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            Self {
                dir,
                old_path,
                guard: Some(guard),
            }
        }

        pub(crate) fn dir(&self) -> &Path {
            self.dir.path()
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            read_lines(&self.dir.path().join("calls.log"))
        }

        pub(crate) fn env_file_contents(&self) -> Vec<String> {
            read_lines(&self.dir.path().join("env.log"))
        }
    }

    fn read_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(PathBuf::from(path))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    impl FakePodman {
        #[cfg(test)]
        fn finish(mut self) -> tokio::sync::MutexGuard<'static, ()> {
            self.guard.take().expect("guard is held until finish")
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum PathRestore {
        Set(OsString),
        Remove,
    }

    fn restore_action(old: Option<OsString>) -> PathRestore {
        match old {
            Some(old) => PathRestore::Set(old),
            None => PathRestore::Remove,
        }
    }

    fn apply_restore(name: &std::ffi::OsStr, action: PathRestore) {
        match action {
            PathRestore::Set(value) => std::env::set_var(name, value),
            PathRestore::Remove => std::env::remove_var(name),
        }
    }

    impl Drop for FakePodman {
        fn drop(&mut self) {
            apply_restore("PATH".as_ref(), restore_action(self.old_path.clone()));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn restore_action_removes_an_originally_absent_path() {
            assert_eq!(restore_action(None), PathRestore::Remove);
        }

        fn unique_var() -> OsString {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            OsString::from(format!("NANNA_TEST_RESTORE_{}_{n}", std::process::id()))
        }

        #[test]
        fn apply_restore_set_assigns_the_value() {
            let name = unique_var();
            apply_restore(&name, PathRestore::Set(OsString::from("v1")));
            let got = std::env::var_os(&name);
            std::env::remove_var(&name);
            assert_eq!(got, Some(OsString::from("v1")));
        }

        #[test]
        fn apply_restore_remove_unsets_the_variable() {
            let name = unique_var();
            std::env::set_var(&name, "present");
            apply_restore(&name, PathRestore::Remove);
            assert_eq!(std::env::var_os(&name), None);
        }

        #[test]
        fn restore_action_sets_an_originally_present_path() {
            assert_eq!(
                restore_action(Some(OsString::from("/usr/bin"))),
                PathRestore::Set(OsString::from("/usr/bin"))
            );
        }

        #[test]
        fn dropping_restores_the_original_path() {
            let guard = PATH_LOCK.blocking_lock();
            let original = std::env::var_os("PATH");
            let fake = FakePodman::with_guard(guard, None);
            assert_ne!(std::env::var_os("PATH"), original);
            let guard = fake.finish();
            let restored = std::env::var_os("PATH");
            drop(guard);
            assert_eq!(restored, original);
        }
    }
}

#[cfg(unix)]
pub(crate) use fake::FakePodman;

pub(crate) mod logs {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(crate) struct LogBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogBuf {
        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    pub(crate) fn capture() -> (LogBuf, tracing::subscriber::DefaultGuard) {
        let buf = LogBuf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (buf, tracing::subscriber::set_default(subscriber))
    }
}

pub(crate) mod escalation {
    use crate::escalation::{
        DeliveryOutcome, DeliveryReceipt, Escalation, EscalationError, EscalationLog,
        EscalationSink, Escalator,
    };
    use crate::leases::SystemClock;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    pub(crate) fn fenced_block_contains(body: &str, info: &str, needle: &str) -> bool {
        let lines: Vec<&str> = body.lines().collect();
        let Some(open) = lines.iter().position(|l| {
            let ticks = l.chars().take_while(|c| *c == '`').count();
            ticks >= 3 && l[ticks..].trim() == info
        }) else {
            return false;
        };
        let ticks = lines[open].chars().take_while(|c| *c == '`').count();
        let close = lines[open + 1..]
            .iter()
            .position(|l| {
                let run = l.chars().take_while(|c| *c == '`').count();
                run >= ticks && l[run..].trim().is_empty()
            })
            .map(|i| open + 1 + i);
        match close {
            Some(close) => lines[open + 1..close].iter().any(|l| l.contains(needle)),
            None => false,
        }
    }

    pub(crate) struct CapturingSink {
        pub(crate) seen: Mutex<Vec<Escalation>>,
        fail: bool,
    }

    impl CapturingSink {
        pub(crate) fn new(fail: bool) -> Arc<Self> {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
                fail,
            })
        }

        pub(crate) fn escalations(&self) -> Vec<Escalation> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl EscalationSink for Arc<CapturingSink> {
        fn name(&self) -> &str {
            "capturing"
        }

        async fn deliver(
            &self,
            escalation: &Escalation,
        ) -> Result<DeliveryReceipt, EscalationError> {
            self.seen.lock().unwrap().push(escalation.clone());
            if self.fail {
                return Err(EscalationError::Status {
                    origin: "capturing".to_string(),
                    status: 500,
                });
            }
            Ok(DeliveryReceipt {
                sink: "capturing".to_string(),
                reference: escalation.title(),
                outcome: DeliveryOutcome::Posted,
            })
        }
    }

    pub(crate) fn plane(sink: &Arc<CapturingSink>) -> crate::escalation::EscalationPlane {
        let log = Arc::new(EscalationLog::in_memory());
        crate::escalation::EscalationPlane::new(log, Arc::new(Arc::clone(sink)))
    }

    pub(crate) fn escalator(sink: &Arc<CapturingSink>) -> (Arc<Escalator>, Arc<EscalationLog>) {
        let log = Arc::new(EscalationLog::in_memory());
        let escalator = Escalator::new(
            Arc::clone(&log),
            Arc::new(Arc::clone(sink)),
            Arc::new(SystemClock),
            jiff::SignedDuration::from_mins(10),
        );
        (Arc::new(escalator), log)
    }
}
