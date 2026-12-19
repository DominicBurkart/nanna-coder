use crate::protocol::*;
use crate::protocol_contended::*;
use harness::model_lifecycle::fake::{FakeEvent, FakeEventKind, FsRuntime};
use std::panic;
use std::sync::mpsc;

impl Dog {
    pub(crate) fn assert_running(&self) {
        match self.done.done.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("watchdog thread vanished"),
            Ok(Ok(result)) => panic!("watchdog returned early: {result:?}"),
            Ok(Err(payload)) => panic::resume_unwind(payload),
        }
    }

    pub(crate) fn running_until(&self, what: &str, mut condition: impl FnMut() -> bool) {
        eventually(what, || {
            self.assert_running();
            condition()
        });
    }
}

impl ThreadSpawner {
    pub(crate) fn spawned(&self) -> usize {
        locked(&self.requests).len()
    }
}

pub(crate) fn events_of(fs: &FsRuntime, kind: FakeEventKind) -> Vec<FakeEvent> {
    fs.events()
        .into_iter()
        .filter(|event| event.kind == kind)
        .collect()
}
