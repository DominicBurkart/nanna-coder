use std::time::{Duration, Instant};

/// Source of time for waits and deadlines.
pub trait Timer: Send + Sync {
    /// Time passed since an arbitrary fixed origin.
    fn elapsed(&self) -> Duration;
    /// Blocks the calling thread for about `duration`.
    fn pause(&self, duration: Duration);
}

/// [`Timer`] over the monotonic clock.
///
/// ```
/// use harness::model_lifecycle::{MonotonicTimer, Timer};
/// use std::time::Duration;
///
/// let timer = MonotonicTimer::new();
/// let before = timer.elapsed();
/// timer.pause(Duration::from_millis(1));
/// assert!(timer.elapsed() >= before + Duration::from_millis(1));
/// ```
#[derive(Debug, Clone)]
pub struct MonotonicTimer {
    origin: Instant,
}

impl MonotonicTimer {
    /// A timer whose origin is now.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl Timer for MonotonicTimer {
    fn elapsed(&self) -> Duration {
        self.origin.elapsed()
    }

    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}
