use crate::protocol::*;
use crate::protocol_contended::*;
use harness::model_lifecycle::fake::FakeOp;
use harness::model_lifecycle::{
    LifecycleConfig, LifecycleError, ModelKey, ModelLeaser, ModelSpec, RuntimeError,
    WatchdogRequest, WatchdogSpawner,
};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

impl World {
    pub(crate) fn assert_record(&self, key: &ModelKey, id: &str) {
        let record = fs::read_to_string(self.path(key, "removing")).expect("removal record");
        assert!(record.contains(id), "record {record:?} does not name {id}");
    }
}

#[derive(Default)]
pub(crate) struct NoopSpawner {
    pub(crate) calls: AtomicUsize,
}

impl WatchdogSpawner for NoopSpawner {
    fn spawn(&self, _request: &WatchdogRequest) -> Result<(), LifecycleError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

pub(crate) fn silent_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_interval: Duration::from_secs(150),
        ..config()
    }
}

impl Held {
    pub(crate) fn exclusive(path: &Path) -> Self {
        let file = open_lock(path);
        eventually("the test takes an exclusive lock", || {
            fs4::FileExt::try_lock(&file).is_ok()
        });
        Self(file)
    }
}

pub(crate) fn leave_pending_record(
    world: &World,
    leaser: &ModelLeaser,
    spec: &ModelSpec,
) -> String {
    let lease = acquire(leaser, spec);
    let id = lease.container_id().to_string();
    world.fs().fail_next(FakeOp::Remove, 1);
    let result = lease.release();
    assert!(
        matches!(
            result,
            Err(LifecycleError::Runtime(RuntimeError::Failed { .. }))
        ),
        "{result:?}"
    );
    id
}
