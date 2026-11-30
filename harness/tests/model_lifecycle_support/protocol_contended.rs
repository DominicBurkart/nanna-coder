use crate::protocol::*;
use harness::model_lifecycle::fake::FakeOp;
use harness::model_lifecycle::{
    run_watchdog, ContainerState, Launch, LifecycleConfig, LifecycleError, ModelKey, ModelSpec,
    WatchdogExit, WatchdogRequest,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

pub(crate) const MUTATIONS: [FakeOp; 3] = [FakeOp::Run, FakeOp::Remove, FakeOp::Heartbeat];

impl Spy {
    pub(crate) fn calls(&self) -> Vec<Call> {
        locked(&self.calls).clone()
    }

    pub(crate) fn count(&self, op: FakeOp) -> usize {
        locked(&self.calls)
            .iter()
            .filter(|call| call.op == op)
            .count()
    }

    pub(crate) fn count_for(&self, op: FakeOp, arg: &str) -> usize {
        locked(&self.calls)
            .iter()
            .filter(|call| call.op == op && call.arg == arg)
            .count()
    }

    pub(crate) fn mutations(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| MUTATIONS.contains(&call.op))
            .collect()
    }

    pub(crate) fn forget(&self) {
        locked(&self.calls).clear();
    }

    pub(crate) fn position(&self, op: FakeOp) -> Option<usize> {
        self.calls().iter().position(|call| call.op == op)
    }
}

impl World {
    pub(crate) fn assert_unheld(&self, key: &ModelKey) {
        assert!(
            is_free(&self.path(key, "lease")),
            "a lease on {} is still held",
            key.as_str()
        );
    }

    pub(crate) fn assert_held(&self, key: &ModelKey) {
        assert!(
            !is_free(&self.path(key, "lease")),
            "no lease on {} is held",
            key.as_str()
        );
    }

    pub(crate) fn labels(&self, spec: &ModelSpec) -> BTreeMap<String, String> {
        Launch::plan(&self.domain(), spec, &config())
            .expect("plan launch")
            .labels
    }

    pub(crate) fn plant(&self, spec: &ModelSpec, state: ContainerState) -> String {
        self.fs()
            .insert(&spec.model.container_name(), self.labels(spec), state)
    }

    pub(crate) fn request(&self, key: &ModelKey, config: LifecycleConfig) -> WatchdogRequest {
        WatchdogRequest {
            lock_dir: self.domain().dir().to_path_buf(),
            model: key.clone(),
            config,
        }
    }

    pub(crate) fn watch(&self, request: WatchdogRequest) -> Dog {
        let spy = Arc::clone(&self.spy);
        let timer = self.real_timer();
        let readies = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&readies);
        let (sender, done) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                run_watchdog(&request, &*spy, &*timer, &mut || {
                    counted.fetch_add(1, Ordering::SeqCst);
                })
            }));
            let _ = sender.send(result);
        });
        locked(&self.threads).push(handle);
        Dog {
            done: Pending { done },
            readies,
        }
    }
}

pub(crate) struct Dog {
    pub(crate) done: Pending<Result<WatchdogExit, LifecycleError>>,
    #[allow(dead_code)]
    pub(crate) readies: Arc<AtomicUsize>,
}

impl Dog {
    pub(crate) fn assert_finished(self) {
        let result = self.done.finish("watchdog");
        assert!(
            matches!(result, Ok(WatchdogExit::Finished)),
            "watchdog ended with {result:?}"
        );
    }
}

pub(crate) struct Held(pub(crate) File);

impl Held {
    pub(crate) fn shared(path: &Path) -> Self {
        let file = open_lock(path);
        eventually("the test takes a shared lock", || {
            fs4::FileExt::try_lock_shared(&file).is_ok()
        });
        Self(file)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.0);
    }
}
