use anyhow::Result;
use std::time::{Duration, Instant};

pub(crate) struct Throttle {
    start: Instant,
    baseline: u64,
    rate: u64,
}

impl Throttle {
    pub(crate) fn new(rate_kib: u64) -> Self {
        Self {
            start: Instant::now(),
            baseline: 0,
            rate: rate_kib,
        }
    }

    pub(crate) fn wait(
        &mut self,
        transferred: u64,
        rate_kib: u64,
        poll: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        poll()?;
        if rate_kib != self.rate {
            self.start = Instant::now();
            self.baseline = transferred;
            self.rate = rate_kib;
        }
        if self.rate == 0 {
            return Ok(());
        }
        let delta = transferred.saturating_sub(self.baseline);
        let due = Duration::try_from_secs_f64(delta as f64 / (self.rate as f64 * 1024.0))
            .unwrap_or(Duration::MAX);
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
        let mut throttle = Throttle::new(0);
        let start = Instant::now();
        throttle.wait(1024 * 1024 * 1024, 0, &|| Ok(())).unwrap();
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn throttle_propagates_cancellation() {
        let cancelled = std::cell::Cell::new(false);
        let mut throttle = Throttle::new(1);
        let result = throttle.wait(1024 * 1024, 1, &|| {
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

    #[test]
    fn raising_the_limit_to_unlimited_takes_effect_immediately() {
        let mut throttle = Throttle::new(1);
        let start = Instant::now();
        throttle.wait(16, 1, &|| Ok(())).unwrap();
        throttle.wait(4 * 1024 * 1024, 0, &|| Ok(())).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn lowering_the_limit_resets_the_baseline_without_a_long_stall() {
        let mut throttle = Throttle::new(0);
        let start = Instant::now();
        throttle.wait(4 * 1024 * 1024, 0, &|| Ok(())).unwrap();
        throttle.wait(4 * 1024 * 1024 + 16, 1, &|| Ok(())).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
