use anyhow::Result;
use std::time::{Duration, Instant};

/// Reusable bandwidth throttle for every transfer data phase (streaming,
/// resume verification, and full read-back verification).
///
/// The caller reports the cumulative bytes transferred since the phase
/// started; `wait` sleeps just enough to keep the running average within the
/// configured rate. A rate of zero means unlimited. Cancellation is polled
/// while sleeping so a throttled phase can still be stopped promptly.
pub(crate) struct Throttle {
    start: Instant,
    rate: u64,
}

impl Throttle {
    pub(crate) fn new(rate_kib: u64) -> Self {
        Self {
            start: Instant::now(),
            rate: rate_kib,
        }
    }

    pub(crate) fn wait(&self, transferred: u64, poll: &dyn Fn() -> Result<()>) -> Result<()> {
        poll()?;
        if self.rate == 0 {
            return Ok(());
        }
        let due = Duration::from_secs_f64(transferred as f64 / (self.rate as f64 * 1024.0));
        while self.start.elapsed() < due {
            let remaining = due
                .saturating_sub(self.start.elapsed())
                .min(Duration::from_millis(50));
            std::thread::sleep(remaining);
            poll()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_rate_does_not_delay() {
        let throttle = Throttle::new(0);
        let start = Instant::now();
        throttle.wait(1024 * 1024 * 1024, &|| Ok(())).unwrap();
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn throttle_propagates_cancellation() {
        let cancelled = std::cell::Cell::new(false);
        let throttle = Throttle::new(1);
        let result = throttle.wait(1024 * 1024, &|| {
            if cancelled.get() {
                Err(crate::error::error("TRANSFER_CANCELLED", "cancelled"))
            } else {
                cancelled.set(true);
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(
            crate::error::error_code(&result.unwrap_err()),
            "TRANSFER_CANCELLED"
        );
    }
}
