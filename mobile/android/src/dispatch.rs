//! Admission and cancellation for queued Java UI operations.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;

pub(crate) struct CallDeadline {
    deadline: Instant,
    state: AtomicU8,
}

impl CallDeadline {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            state: AtomicU8::new(QUEUED),
        }
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub(crate) fn start(&self) -> bool {
        self.state
            .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && self.check().is_ok()
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if self.state.load(Ordering::Acquire) != CANCELLED && !self.remaining().is_zero() {
            Ok(())
        } else {
            Err("Android UI operation timed out".into())
        }
    }

    pub(crate) fn cancel(&self) {
        self.state.store(CANCELLED, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caller_that_gave_up_prevents_queued_side_effects() {
        let call = CallDeadline::new(Duration::from_secs(5));
        call.cancel();
        assert!(!call.start());
        assert!(call.check().is_err());
    }

    #[test]
    fn deadline_admission_is_once_and_cancel_is_visible_to_running_work() {
        let expired = CallDeadline::new(Duration::ZERO);
        assert!(!expired.start());
        let call = CallDeadline::new(Duration::from_secs(5));
        assert!(call.start());
        assert!(!call.start());
        assert!(call.check().is_ok());
        call.cancel();
        assert!(call.check().is_err());
    }
}
