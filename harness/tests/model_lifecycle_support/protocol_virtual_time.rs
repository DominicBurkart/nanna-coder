use crate::protocol::*;
use harness::model_lifecycle::{LifecycleConfig, Timer};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

pub(crate) const MANUAL_REAL_STEP: Duration = Duration::from_micros(200);
pub(crate) const MANUAL_READ_STEP: Duration = Duration::from_millis(25);

#[derive(Default)]
pub(crate) struct ManualTimer {
    pub(crate) nanos: AtomicU64,
}

impl ManualTimer {
    pub(crate) fn advance(&self, duration: Duration) -> Duration {
        let step = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(
            self.nanos
                .fetch_add(step, Ordering::SeqCst)
                .saturating_add(step),
        )
    }
}

impl Timer for ManualTimer {
    fn elapsed(&self) -> Duration {
        self.advance(MANUAL_READ_STEP)
    }

    fn pause(&self, duration: Duration) {
        self.advance(duration);
        thread::sleep(MANUAL_REAL_STEP);
    }
}

pub(crate) fn virtual_config() -> LifecycleConfig {
    LifecycleConfig {
        startup_timeout: Duration::from_secs(30),
        lock_timeout: Duration::from_secs(30),
        poll_interval: Duration::from_secs(1),
        ..config()
    }
}
