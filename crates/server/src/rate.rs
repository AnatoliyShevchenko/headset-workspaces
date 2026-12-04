//! Adaptive bitrate (TZ M5): the client reports losses and queueing delay
//! twice a second (`Media::Stats`); a congested link cuts the encoders'
//! ceiling quickly, a clean one raises it slowly back to the maximum.
//!
//! Every change restarts the encoders (a key frame), so changes are
//! spaced out: at most one cut per second, one raise per few seconds.

use std::time::{Duration, Instant};

use headset_workspaces_protocol::Stats;

/// Losses above this (parts per million of frames) mean congestion.
const LOSS_PPM: u32 = 20_000;
/// Frames arriving this much later than at best: a queue on the path.
const QUEUE_US: u32 = 40_000;
/// Never below this (text must stay readable), kbit/s.
pub const FLOOR_KBPS: u32 = 1500;
/// Cut to 60 %, raise by 30 % (integer percent: no float rounding).
const CUT_PCT: u64 = 60;
const RAISE_PCT: u64 = 130;
const CUT_EVERY: Duration = Duration::from_secs(1);
/// After a change the new encoder's key frame queues up on a slow link by
/// itself: congestion signals this soon after are ours, not the link's.
const GRACE: Duration = Duration::from_secs(4);
/// Clean this long before raising; doubled (up to `RAISE_AFTER_MAX`) each
/// time a raise had to be taken back soon (`RAISE_STUCK`).
const RAISE_AFTER: Duration = Duration::from_secs(4);
const RAISE_AFTER_MAX: Duration = Duration::from_secs(64);
const RAISE_STUCK: Duration = Duration::from_secs(10);

pub struct RateController {
    max: u32,
    current: u32,
    last_change: Instant,
    clean_since: Option<Instant>,
    last_raise: Option<Instant>,
    raise_after: Duration,
}

impl RateController {
    pub fn new(max_kbps: u32) -> Self {
        Self {
            max: max_kbps,
            current: max_kbps,
            last_change: Instant::now(),
            clean_since: None,
            last_raise: None,
            raise_after: RAISE_AFTER,
        }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    /// Feeds one report; returns the new ceiling when it changes.
    pub fn on_stats(&mut self, s: &Stats, now: Instant) -> Option<u32> {
        let since_change = now.duration_since(self.last_change);
        let congested = s.loss_ppm > LOSS_PPM || s.queue_delay_us > QUEUE_US;
        if congested {
            self.clean_since = None;
            if since_change < GRACE.max(CUT_EVERY) || self.current <= FLOOR_KBPS {
                return None;
            }
            // A raise that didn't hold: wait longer before the next one.
            if self
                .last_raise
                .is_some_and(|t| now.duration_since(t) < RAISE_STUCK)
            {
                self.raise_after = (self.raise_after * 2).min(RAISE_AFTER_MAX);
            }
            self.last_raise = None;
            let next = ((self.current as u64 * CUT_PCT / 100) as u32).max(FLOOR_KBPS);
            return self.change(next, now);
        }
        // A raise that held: back to the quick pace.
        if self
            .last_raise
            .is_some_and(|t| now.duration_since(t) >= RAISE_STUCK)
        {
            self.raise_after = RAISE_AFTER;
            self.last_raise = None;
        }
        let since = *self.clean_since.get_or_insert(now);
        if self.current < self.max
            && now.duration_since(since) >= self.raise_after
            && since_change >= self.raise_after
        {
            let next = ((self.current as u64 * RAISE_PCT / 100) as u32).min(self.max);
            self.last_raise = Some(now);
            return self.change(next, now);
        }
        None
    }

    fn change(&mut self, kbps: u32, now: Instant) -> Option<u32> {
        (kbps != self.current).then(|| {
            self.current = kbps;
            self.last_change = now;
            kbps
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(loss_ppm: u32, queue_ms: u32) -> Stats {
        Stats {
            loss_ppm,
            rtt_us: 5000,
            queue_delay_us: queue_ms * 1000,
            frames: 30,
        }
    }

    #[test]
    fn cuts_fast_raises_slowly() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut r = RateController::new(20_000);
        // clean link: stays at the maximum
        assert_eq!(r.on_stats(&stats(0, 2), at(2000)), None);
        // a queue builds up: cut; the next 4 s are the new key frame's
        assert_eq!(r.on_stats(&stats(0, 80), at(4500)), Some(12_000));
        assert_eq!(r.on_stats(&stats(0, 80), at(6000)), None);
        assert_eq!(r.on_stats(&stats(50_000, 0), at(8600)), Some(7_200));
        // clean again: raise only after 4 s clean
        assert_eq!(r.on_stats(&stats(0, 1), at(9000)), None);
        assert_eq!(r.on_stats(&stats(0, 1), at(12_000)), None);
        assert_eq!(r.on_stats(&stats(0, 1), at(13_100)), Some(9_360));
        assert_eq!(r.on_stats(&stats(0, 1), at(14_000)), None);
        assert_eq!(r.on_stats(&stats(0, 1), at(17_200)), Some(12_168));
    }

    #[test]
    fn failed_raises_back_off() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut r = RateController::new(10_000);
        assert_eq!(r.on_stats(&stats(0, 80), at(5)), Some(6_000));
        // raise after 4 s clean, congested soon after: cut, next wait 8 s
        assert_eq!(r.on_stats(&stats(0, 1), at(6)), None);
        assert_eq!(r.on_stats(&stats(0, 1), at(10)), Some(7_800));
        assert_eq!(r.on_stats(&stats(0, 80), at(12)), None); // grace
        assert_eq!(r.on_stats(&stats(0, 80), at(15)), Some(4_680));
        assert_eq!(r.on_stats(&stats(0, 1), at(16)), None);
        assert_eq!(r.on_stats(&stats(0, 1), at(23)), None);
        assert_eq!(r.on_stats(&stats(0, 1), at(24)), Some(6_084));
        // this one holds for 10 s: back to the quick pace
        assert_eq!(r.on_stats(&stats(0, 1), at(34)), Some(7_909));
    }

    #[test]
    fn floor_and_ceiling() {
        let t0 = Instant::now();
        let mut r = RateController::new(3000);
        let mut t = t0;
        for _ in 0..10 {
            t += Duration::from_secs(2);
            r.on_stats(&stats(500_000, 500), t);
        }
        assert_eq!(r.current(), FLOOR_KBPS);
        for _ in 0..20 {
            t += Duration::from_secs(5);
            r.on_stats(&stats(0, 0), t);
        }
        assert_eq!(r.current(), 3000);
    }
}
