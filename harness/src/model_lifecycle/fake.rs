use super::{
    ContainerRecord, ContainerState, HealthProbe, Heartbeat, Launch, ModelKey, ModelRuntime,
    Readiness, RuntimeError, DOMAIN_LABEL,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FIRST_PORT: u64 = 20_000;
const PORT_SPAN: u64 = 40_000;
const PAUSE_POLL: Duration = Duration::from_millis(5);
const DEFAULT_STORE: &str = "fake-store";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FakeOp {
    StoreIdentity,
    Inspect,
    List,
    Run,
    Heartbeat,
    Remove,
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FakeEventKind {
    Ran,
    Removed,
    Beat,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FakeEvent {
    pub kind: FakeEventKind,
    pub name: String,
    pub id: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum StoredState {
    Running,
    Stopped,
    Paused,
    Unknown(String),
}

impl From<ContainerState> for StoredState {
    fn from(state: ContainerState) -> Self {
        match state {
            ContainerState::Running => Self::Running,
            ContainerState::Stopped => Self::Stopped,
            ContainerState::Paused => Self::Paused,
            ContainerState::Unknown(other) => Self::Unknown(other),
        }
    }
}

impl From<StoredState> for ContainerState {
    fn from(state: StoredState) -> Self {
        match state {
            StoredState::Running => Self::Running,
            StoredState::Stopped => Self::Stopped,
            StoredState::Paused => Self::Paused,
            StoredState::Unknown(other) => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum StoredReadiness {
    #[default]
    Ready,
    NotReady(String),
    ModelMissing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredContainer {
    id: String,
    state: StoredState,
    labels: BTreeMap<String, String>,
    port: Option<u16>,
    ttl_millis: Option<u64>,
    beat_millis: u64,
    expired: bool,
}

impl StoredContainer {
    fn endpoint(&self) -> Option<SocketAddr> {
        match self.state {
            StoredState::Running => self
                .port
                .map(|port| SocketAddr::from((Ipv4Addr::LOCALHOST, port))),
            _ => None,
        }
    }

    fn record(&self, name: &str) -> ContainerRecord {
        ContainerRecord {
            id: self.id.clone(),
            name: name.to_string(),
            state: self.state.clone().into(),
            labels: self.labels.clone(),
            endpoint: self.endpoint(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    sequence: u64,
    store: Option<String>,
    readiness: StoredReadiness,
    containers: BTreeMap<String, StoredContainer>,
    events: Vec<FakeEvent>,
    failures: BTreeMap<FakeOp, u32>,
    paused: BTreeSet<FakeOp>,
    waiting: Vec<(FakeOp, u32)>,
}

impl State {
    fn log(&mut self, kind: FakeEventKind, name: &str, id: &str) {
        self.events.push(FakeEvent {
            kind,
            name: name.to_string(),
            id: id.to_string(),
            pid: std::process::id(),
        });
    }

    fn expire_overdue(&mut self) {
        let now = now_millis();
        let overdue: Vec<(String, String)> = self
            .containers
            .iter()
            .filter(|(_, container)| matches!(container.state, StoredState::Running))
            .filter(|(_, container)| {
                container
                    .ttl_millis
                    .is_some_and(|ttl| now.saturating_sub(container.beat_millis) > ttl)
            })
            .map(|(name, container)| (name.clone(), container.id.clone()))
            .collect();
        for (name, id) in overdue {
            self.containers.remove(&name);
            self.log(FakeEventKind::Expired, &name, &id);
        }
    }

    fn create(
        &mut self,
        name: &str,
        labels: BTreeMap<String, String>,
        state: ContainerState,
        ttl: Option<Duration>,
    ) -> String {
        self.sequence += 1;
        let id = format!("fake-{:08}", self.sequence);
        let port = u16::try_from(FIRST_PORT + self.sequence % PORT_SPAN).ok();
        self.containers.insert(
            name.to_string(),
            StoredContainer {
                id: id.clone(),
                state: state.into(),
                labels,
                port,
                ttl_millis: ttl.map(|ttl| u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)),
                beat_millis: now_millis(),
                expired: false,
            },
        );
        id
    }

    fn name_of(&self, id: &str) -> Option<String> {
        self.containers
            .iter()
            .find(|(_, container)| container.id == id)
            .map(|(name, _)| name.clone())
    }

    fn take_failure(&mut self, op: FakeOp) -> bool {
        match self.failures.get_mut(&op) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Test double: a [`ModelRuntime`] and [`HealthProbe`] whose state lives in a
/// directory, so that several processes can share it.
///
/// ```
/// use harness::model_lifecycle::fake::FsRuntime;
/// use harness::model_lifecycle::{ContainerState, ModelRuntime};
///
/// let dir = std::env::temp_dir().join(format!("nanna-fake-doc-{}", std::process::id()));
/// let runtime = FsRuntime::open(&dir)?;
/// let id = runtime.insert("one", Default::default(), ContainerState::Running);
/// assert_eq!(runtime.inspect("one")?.map(|record| record.id), Some(id));
/// std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub struct FsRuntime {
    dir: PathBuf,
}

impl FsRuntime {
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        fs::create_dir_all(dir.as_ref())?;
        Ok(Self {
            dir: dir.as_ref().to_path_buf(),
        })
    }

    pub fn containers(&self) -> Vec<ContainerRecord> {
        self.control(|state| {
            state
                .containers
                .iter()
                .map(|(name, container)| container.record(name))
                .collect()
        })
    }

    pub fn container(&self, name: &str) -> Option<ContainerRecord> {
        self.control(|state| state.containers.get(name).map(|c| c.record(name)))
    }

    pub fn insert(
        &self,
        name: &str,
        labels: BTreeMap<String, String>,
        state: ContainerState,
    ) -> String {
        self.control(|stored| stored.create(name, labels, state, None))
    }

    pub fn set_state(&self, name: &str, state: ContainerState) {
        self.control(|stored| {
            if let Some(container) = stored.containers.get_mut(name) {
                container.state = state.into();
            }
        });
    }

    pub fn unpublish(&self, name: &str) {
        self.control(|state| {
            if let Some(container) = state.containers.get_mut(name) {
                container.port = None;
            }
        });
    }

    pub fn delete(&self, name: &str) {
        self.control(|state| {
            state.containers.remove(name);
        });
    }

    pub fn expire(&self, name: &str) {
        self.control(|state| {
            if let Some(container) = state.containers.get_mut(name) {
                container.expired = true;
            }
        });
    }

    pub fn set_readiness(&self, readiness: Readiness) {
        self.control(|state| {
            state.readiness = match readiness {
                Readiness::Ready => StoredReadiness::Ready,
                Readiness::NotReady(reason) => StoredReadiness::NotReady(reason),
                Readiness::ModelMissing => StoredReadiness::ModelMissing,
            };
        });
    }

    pub fn set_store_identity(&self, identity: &str) {
        self.control(|state| state.store = Some(identity.to_string()));
    }

    pub fn fail_next(&self, op: FakeOp, times: u32) {
        self.control(|state| {
            state.failures.insert(op, times);
        });
    }

    pub fn pause(&self, op: FakeOp) {
        self.control(|state| {
            state.paused.insert(op);
        });
    }

    pub fn resume(&self, op: FakeOp) {
        self.control(|state| {
            state.paused.remove(&op);
        });
    }

    pub fn waiting(&self, op: FakeOp) -> Vec<u32> {
        self.control(|state| {
            state
                .waiting
                .iter()
                .filter(|(blocked, _)| *blocked == op)
                .map(|(_, pid)| *pid)
                .collect()
        })
    }

    pub fn events(&self) -> Vec<FakeEvent> {
        self.control(|state| state.events.clone())
    }

    fn transact<T>(&self, change: impl FnOnce(&mut State) -> T) -> io::Result<T> {
        let lock: File = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("state.lock"))?;
        fs4::FileExt::lock(&lock)?;
        let path = self.dir.join("state.json");
        let mut state = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => State::default(),
            Err(error) => return Err(error),
        };
        state.expire_overdue();
        let result = change(&mut state);
        let staged = self.dir.join("state.json.tmp");
        fs::write(&staged, serde_json::to_vec(&state)?)?;
        fs::rename(&staged, &path)?;
        fs4::FileExt::unlock(&lock)?;
        Ok(result)
    }

    fn control<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        self.transact(change)
            .expect("fake runtime state is accessible")
    }

    fn wait_while_paused(&self, op: FakeOp) -> io::Result<()> {
        let me = (op, std::process::id());
        let paused = self.transact(|state| {
            let paused = state.paused.contains(&op);
            if paused {
                state.waiting.push(me);
            }
            paused
        })?;
        if !paused {
            return Ok(());
        }
        while self.transact(|state| state.paused.contains(&op))? {
            std::thread::sleep(PAUSE_POLL);
        }
        self.transact(|state| {
            if let Some(index) = state.waiting.iter().position(|entry| *entry == me) {
                state.waiting.remove(index);
            }
        })
    }

    fn operate<T>(
        &self,
        op: FakeOp,
        change: impl FnOnce(&mut State) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.wait_while_paused(op)?;
        self.transact(|state| {
            if state.take_failure(op) {
                return Err(RuntimeError::Failed {
                    command: format!("fake {op:?}"),
                    stderr: "injected failure".to_string(),
                });
            }
            change(state)
        })?
    }
}

impl ModelRuntime for FsRuntime {
    fn store_identity(&self) -> Result<String, RuntimeError> {
        self.operate(FakeOp::StoreIdentity, |state| {
            Ok(state
                .store
                .clone()
                .unwrap_or_else(|| DEFAULT_STORE.to_string()))
        })
    }

    fn inspect(&self, name: &str) -> Result<Option<ContainerRecord>, RuntimeError> {
        self.operate(FakeOp::Inspect, |state| {
            let by_name = state.containers.get_key_value(name);
            let by_id = || state.containers.iter().find(|(_, c)| c.id == name);
            Ok(by_name.or_else(by_id).map(|(name, c)| c.record(name)))
        })
    }

    fn list(&self, domain: &str) -> Result<Vec<String>, RuntimeError> {
        self.operate(FakeOp::List, |state| {
            Ok(state
                .containers
                .iter()
                .filter(|(_, c)| c.labels.get(DOMAIN_LABEL).is_some_and(|d| d == domain))
                .map(|(name, _)| name.clone())
                .collect())
        })
    }

    fn run(&self, launch: &Launch) -> Result<(), RuntimeError> {
        self.operate(FakeOp::Run, |state| {
            if state.containers.contains_key(&launch.name) {
                return Err(RuntimeError::NameInUse(launch.name.clone()));
            }
            let id = state.create(
                &launch.name,
                launch.labels.clone(),
                ContainerState::Running,
                Some(launch.heartbeat_ttl),
            );
            state.log(FakeEventKind::Ran, &launch.name, &id);
            Ok(())
        })
    }

    fn heartbeat(&self, id: &str) -> Result<Heartbeat, RuntimeError> {
        self.operate(FakeOp::Heartbeat, |state| {
            let Some(name) = state.name_of(id) else {
                return Ok(Heartbeat::Gone);
            };
            let Some(container) = state.containers.get_mut(&name) else {
                return Ok(Heartbeat::Gone);
            };
            if !matches!(container.state, StoredState::Running) {
                return Ok(Heartbeat::Gone);
            }
            if container.expired {
                return Ok(Heartbeat::Expired);
            }
            container.beat_millis = now_millis();
            state.log(FakeEventKind::Beat, &name, id);
            Ok(Heartbeat::Alive)
        })
    }

    fn remove(&self, id: &str, _grace: Duration) -> Result<(), RuntimeError> {
        self.operate(FakeOp::Remove, |state| {
            if let Some(name) = state.name_of(id) {
                state.containers.remove(&name);
                state.log(FakeEventKind::Removed, &name, id);
            }
            Ok(())
        })
    }
}

impl HealthProbe for FsRuntime {
    fn probe(&self, endpoint: SocketAddr, _model: &ModelKey) -> Readiness {
        let answer = self.operate(FakeOp::Probe, |state| {
            if !state
                .containers
                .values()
                .any(|c| c.endpoint() == Some(endpoint))
            {
                return Ok(Readiness::NotReady("nothing listens".to_string()));
            }
            Ok(match state.readiness.clone() {
                StoredReadiness::Ready => Readiness::Ready,
                StoredReadiness::NotReady(reason) => Readiness::NotReady(reason),
                StoredReadiness::ModelMissing => Readiness::ModelMissing,
            })
        });
        answer.unwrap_or_else(|error| Readiness::NotReady(error.to_string()))
    }
}
