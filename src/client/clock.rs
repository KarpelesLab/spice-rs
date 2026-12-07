//! Media-time clock: the server's multimedia time (`mm_time`, milliseconds,
//! from `MAIN_INIT` and `MULTI_MEDIA_TIME`) anchored to a local [`Instant`],
//! so audio and video timestamps can be scheduled locally.
//!
//! `mm_time` is a wrapping `u32`; differences are computed modulo 2³² and
//! interpreted as signed, so the clock keeps working across the wrap
//! (every ~49.7 days).

use std::sync::RwLock;
use std::time::{Duration, Instant};

/// The server multimedia clock. Shared (`Arc`) between channels.
#[derive(Debug)]
pub struct MediaClock {
    anchor: RwLock<(u32, Instant)>,
}

impl Default for MediaClock {
    fn default() -> Self {
        MediaClock::new()
    }
}

impl MediaClock {
    /// A clock reading 0 now.
    pub fn new() -> Self {
        MediaClock {
            anchor: RwLock::new((0, Instant::now())),
        }
    }

    /// Re-anchors the clock: the server time is `mm_time` now.
    pub fn set(&self, mm_time: u32) {
        self.set_at(mm_time, Instant::now());
    }

    /// Re-anchors the clock: the server time was `mm_time` at `at`.
    pub fn set_at(&self, mm_time: u32, at: Instant) {
        let mut a = self.anchor.write().unwrap_or_else(|e| e.into_inner());
        *a = (mm_time, at);
    }

    fn anchor(&self) -> (u32, Instant) {
        *self.anchor.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The current server multimedia time (Go `MediaTime`).
    pub fn mm_time(&self) -> u32 {
        self.mm_time_at(Instant::now())
    }

    /// The server multimedia time at local instant `at`.
    pub fn mm_time_at(&self, at: Instant) -> u32 {
        let (mm, stamp) = self.anchor();
        let ms = if at >= stamp {
            at.duration_since(stamp).as_millis() as i64
        } else {
            -(stamp.duration_since(at).as_millis() as i64)
        };
        mm.wrapping_add(ms as u32)
    }

    /// Signed milliseconds from now until server time `mm` (negative if
    /// it is already past).
    pub fn delta_ms(&self, mm: u32) -> i64 {
        i64::from(mm.wrapping_sub(self.mm_time()) as i32)
    }

    /// Time left until server time `mm` (Go `MediaTill`), or zero if it is
    /// already past.
    pub fn until(&self, mm: u32) -> Duration {
        let (base, stamp) = self.anchor();
        let off = i64::from(mm.wrapping_sub(base) as i32);
        if off <= 0 {
            return Duration::ZERO;
        }
        let target = stamp + Duration::from_millis(off as u64);
        target.saturating_duration_since(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mm_time_advances_and_wraps() {
        let c = MediaClock::new();
        let t0 = Instant::now();
        c.set_at(u32::MAX - 5, t0);
        assert_eq!(c.mm_time_at(t0), u32::MAX - 5);
        assert_eq!(c.mm_time_at(t0 + Duration::from_millis(10)), 4);
        assert!(c.until(10) > Duration::from_millis(5));
        assert_eq!(c.until(u32::MAX - 100), Duration::ZERO);
        assert!(c.delta_ms(u32::MAX - 1000) < 0);
        assert!(c.delta_ms(100) > 0);
    }

    #[test]
    fn until_future() {
        let c = MediaClock::new();
        c.set(1000);
        let d = c.until(1500);
        assert!(d <= Duration::from_millis(500) && d > Duration::from_millis(400));
        assert!(c.mm_time() >= 1000);
    }
}
