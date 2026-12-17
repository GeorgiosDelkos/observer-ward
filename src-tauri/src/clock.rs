//! Time that keeps running while the computer sleeps.

use std::time::{Duration, SystemTime};

use tokio::time::Instant;

/// A point in time, read from two clocks: the monotonic one stops while a Mac
/// sleeps, and the wall clock can be set back.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Moment {
    running: Instant,
    wall: SystemTime,
}

impl Moment {
    pub(crate) fn now() -> Self {
        Self {
            running: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        Self::now().since(self)
    }

    /// The longer of what the two clocks say passed since `earlier`.
    pub(crate) fn since(&self, earlier: &Self) -> Duration {
        let running = self.running.saturating_duration_since(earlier.running);
        let wall = self.wall.duration_since(earlier.wall);
        running.max(wall.unwrap_or_default())
    }

    /// This moment, as if the computer had slept for `time` after it.
    #[cfg(test)]
    pub(crate) fn then_slept(self, time: Duration) -> Self {
        Self {
            running: self.running,
            wall: self.wall - time,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn sleep_counts_and_a_clock_set_back_does_not() {
        let start = Moment::now();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(start.elapsed().as_secs(), 5);

        let slept = start.then_slept(Duration::from_hours(8));
        assert!(slept.elapsed() >= Duration::from_hours(8));

        let set_back = Moment {
            running: start.running,
            wall: start.wall + Duration::from_hours(1),
        };
        assert_eq!(set_back.elapsed().as_secs(), 5);
    }
}
