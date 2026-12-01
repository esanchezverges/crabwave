//! Clock synchronisation and "where should playback be right now" math.

use std::collections::VecDeque;

use crate::protocol::{Anchor, HostMs, LocalMs};

/// How many recent ping samples to keep.
const WINDOW: usize = 8;

#[derive(Debug, Clone, Copy)]
struct Sample {
    offset: i64,
    rtt: i64,
}

/// Estimates `host_clock - local_clock` from Ping/Pong round trips (NTP-style).
///
/// Uses the sample with the lowest round-trip time from the last [`WINDOW`]
/// pings: the fastest round trip has the least room for asymmetric delay.
#[derive(Debug, Clone, Default)]
pub struct ClockSync {
    samples: VecDeque<Sample>,
}

impl ClockSync {
    pub fn new() -> Self {
        Self::default()
    }

    /// `host_time` comes from the network: saturating math, so a hostile value can't
    /// overflow.
    pub fn record(&mut self, sent_at: LocalMs, host_time: HostMs, received_at: LocalMs) {
        let rtt = received_at.saturating_sub(sent_at);
        if rtt < 0 {
            return;
        }
        let offset = host_time.saturating_sub(sent_at.saturating_add(rtt / 2));
        if self.samples.len() == WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample { offset, rtt });
    }

    pub fn offset(&self) -> Option<i64> {
        self.samples.iter().min_by_key(|s| s.rtt).map(|s| s.offset)
    }

    pub fn to_host(&self, local: LocalMs) -> Option<HostMs> {
        self.offset().map(|o| local.saturating_add(o))
    }

    /// Enough samples to slow down pinging.
    pub fn is_settled(&self) -> bool {
        self.samples.len() >= WINDOW
    }
}

/// What the player should be doing at a given moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expected {
    /// Paused (or waiting for a scheduled start) at this position.
    Hold(i64),
    /// Playing, currently at this position.
    Play(i64),
}

impl Expected {
    pub fn position(self) -> i64 {
        match self {
            Expected::Hold(p) | Expected::Play(p) => p,
        }
    }

    pub fn is_hold(self) -> bool {
        matches!(self, Expected::Hold(_))
    }
}

impl Anchor {
    /// Saturating: anchors come from the network.
    pub fn expected(&self, host_now: HostMs) -> Expected {
        if self.paused || host_now < self.at {
            Expected::Hold(self.position_ms)
        } else {
            Expected::Play(
                self.position_ms
                    .saturating_add(host_now.saturating_sub(self.at)),
            )
        }
    }

    pub fn position_at(&self, host_now: HostMs) -> i64 {
        self.expected(host_now).position()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_uses_lowest_rtt_sample() {
        let mut c = ClockSync::new();
        assert_eq!(c.offset(), None);
        // Host is 1000 ms ahead. Slow, asymmetric sample gives a bad estimate...
        c.record(0, 1_090, 200);
        // ...a fast one gives a good one, and wins.
        c.record(500, 1_510, 520);
        assert_eq!(c.offset(), Some(1_000));
        assert_eq!(c.to_host(42), Some(1_042));
    }

    #[test]
    fn anchor_holds_before_start_and_while_paused() {
        let a = Anchor {
            at: 1_000,
            position_ms: 0,
            paused: false,
        };
        assert_eq!(a.expected(900), Expected::Hold(0));
        assert_eq!(a.expected(1_250), Expected::Play(250));

        let p = Anchor {
            at: 1_000,
            position_ms: 7_000,
            paused: true,
        };
        assert_eq!(p.expected(5_000), Expected::Hold(7_000));
    }

    #[test]
    fn hostile_values_do_not_overflow() {
        let mut c = ClockSync::new();
        c.record(i64::MIN, i64::MAX, 0);
        c.record(-10, i64::MIN, 10);
        c.record(0, i64::MAX, 10);
        assert_eq!(c.to_host(i64::MAX), Some(i64::MAX));
        let a = Anchor {
            at: i64::MIN,
            position_ms: i64::MAX,
            paused: false,
        };
        assert_eq!(a.expected(i64::MAX), Expected::Play(i64::MAX));
    }
}
