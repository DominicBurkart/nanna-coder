use super::lock::{self, LockFile, LockMode};
use super::{
    ContainerRecord, LifecycleConfig, LifecycleError, LockDomain, ModelKey, ModelRuntime,
    RuntimeError, Timer, WatchdogRequest, DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL,
};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const CTL: &str = "ctl";
pub(super) const LEASE: &str = "lease";
pub(super) const WATCHDOG: &str = "watchdog";
const REMOVING: &str = "removing";
const STORE: &str = "store";
const CONFIG: &str = "config";

pub(super) struct Model<'a> {
    pub(super) domain: &'a LockDomain,
    pub(super) key: &'a ModelKey,
    pub(super) name: &'a str,
    pub(super) runtime: &'a dyn ModelRuntime,
    pub(super) config: &'a LifecycleConfig,
}

impl Model<'_> {
    pub(super) fn lock_ctl(&self, timer: &dyn Timer) -> Result<LockFile, LifecycleError> {
        lock::lock_within(
            &self.domain.file(self.name, CTL),
            LockMode::Exclusive,
            timer,
            self.config.lock_timeout,
        )
    }

    pub(super) fn is_unheld(&self) -> io::Result<bool> {
        lock::is_unheld(&self.domain.file(self.name, LEASE))
    }

    pub(super) fn owns(&self, record: &ContainerRecord) -> bool {
        let label = |name: &str| record.labels.get(name).map(String::as_str);
        record.name == self.name
            && label(MANAGED_LABEL) == Some("1")
            && label(DOMAIN_LABEL) == Some(self.domain.label().as_str())
            && label(MODEL_LABEL) == Some(self.key.as_str())
    }

    pub(super) fn pending_removal(&self) -> io::Result<Option<String>> {
        match fs::read_to_string(self.domain.file(self.name, REMOVING)) {
            Ok(id) if id.trim().is_empty() => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the removal record is empty",
            )),
            Ok(id) => Ok(Some(id.trim().to_string())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn finish_removal(&self) -> Result<Option<String>, LifecycleError> {
        let Some(id) = self.pending_removal()? else {
            return Ok(None);
        };
        let present = self
            .runtime
            .inspect(self.name)?
            .is_some_and(|found| found.id == id);
        self.remove_recorded(&id)?;
        Ok(present.then_some(id))
    }

    pub(super) fn remove(&self, id: &str) -> Result<(), LifecycleError> {
        let staged = self.domain.file(self.name, "removing.tmp");
        write_new(&staged, id)?;
        fs::rename(&staged, self.domain.file(self.name, REMOVING))?;
        self.remove_recorded(id)
    }

    fn remove_recorded(&self, id: &str) -> Result<(), LifecycleError> {
        let removal = self.runtime.remove(id, self.config.stop_grace);
        match (removal, self.is_listed(id)) {
            (_, Ok(false)) => {}
            (Err(error), _) | (Ok(()), Err(error)) => return Err(error.into()),
            (Ok(()), Ok(true)) => {
                return Err(RuntimeError::Failed {
                    command: format!("remove {id}"),
                    stderr: "the container still exists".to_string(),
                }
                .into())
            }
        }
        fs::remove_file(self.domain.file(self.name, REMOVING))?;
        Ok(())
    }

    fn is_listed(&self, id: &str) -> Result<bool, RuntimeError> {
        for query in [self.name, id] {
            if self
                .runtime
                .inspect(query)?
                .is_some_and(|found| found.id == id)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn publish_config(&self) -> io::Result<()> {
        let request = WatchdogRequest {
            lock_dir: self.domain.dir().to_path_buf(),
            model: self.key.clone(),
            config: self.config.clone(),
        };
        let staged = self.domain.file(self.name, "config.tmp");
        write_new(&staged, &request.to_args().join("\0"))?;
        fs::rename(&staged, self.domain.file(self.name, CONFIG))
    }

    pub(super) fn remove_owned(&self) -> Result<bool, LifecycleError> {
        let finished = self.finish_removal()?;
        match self.runtime.inspect(self.name)? {
            Some(found) if self.owns(&found) => {
                self.remove(&found.id)?;
                Ok(true)
            }
            _ => Ok(finished.is_some()),
        }
    }
}

pub(super) fn published_config(
    domain: &LockDomain,
    key: &ModelKey,
    name: &str,
) -> Option<LifecycleConfig> {
    let text = fs::read_to_string(domain.file(name, CONFIG)).ok()?;
    let args: Vec<String> = text.split('\0').map(str::to_string).collect();
    let request = WatchdogRequest::from_args(&args).ok()?;
    (request.lock_dir == domain.dir() && request.model == *key).then_some(request.config)
}

fn write_new(path: &Path, contents: &str) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()
}

fn record_store(domain: &LockDomain, path: &Path, identity: &str) -> io::Result<String> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let staged = domain.dir().join(format!(
        "{STORE}.tmp-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    write_new(&staged, identity)?;
    let linked = fs::hard_link(&staged, path);
    fs::remove_file(&staged)?;
    match linked {
        Ok(()) => Ok(identity.to_string()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => fs::read_to_string(path),
        Err(error) => Err(error),
    }
}

pub(super) fn check_store(
    domain: &LockDomain,
    runtime: &dyn ModelRuntime,
) -> Result<(), LifecycleError> {
    let found = runtime.store_identity()?;
    let path = domain.dir().join(STORE);
    let recorded = match fs::read_to_string(&path) {
        Ok(recorded) => recorded,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            record_store(domain, &path, &found)?
        }
        Err(error) => return Err(error.into()),
    };
    if recorded == found {
        Ok(())
    } else {
        Err(LifecycleError::StoreMismatch { recorded, found })
    }
}
