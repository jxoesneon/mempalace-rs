//! Hybrid Logical Clock for RFC 004 op ordering.
//!
//! Ported from upstream `mempalace/hlc.py` at MemPalace/mempalace develop
//! v3.13.0. Rendered stamps are fixed-width and lexicographically sortable:
//! `<unix_ms:13 decimal digits>-<counter:6 hex digits>-<replica_id>`.

use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use regex::Regex;

static HLC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{13})-([0-9a-f]{6})-(.+)$").expect("valid HLC regex"));

pub const MAX_COUNTER: u32 = 0xFF_FFFF;
pub const MAX_FUTURE_DRIFT_MS: i64 = 60_000;

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Parse an HLC into `(milliseconds, counter, replica_id)`.
pub fn parse(hlc: &str) -> Result<(i64, u32, &str)> {
    let caps = HLC_RE
        .captures(hlc)
        .ok_or_else(|| anyhow!("not a valid HLC string: {hlc:?}"))?;
    let ms = caps[1].parse::<i64>()?;
    let counter = u32::from_str_radix(&caps[2], 16)?;
    Ok((ms, counter, caps.get(3).expect("third capture").as_str()))
}

pub fn render(ms: i64, counter: u32, replica_id: &str) -> String {
    format!("{ms:013}-{counter:06x}-{replica_id}")
}

/// Thread-safe-by-embedding HLC bound to one replica id. The clock itself is
/// deliberately small; callers generally guard it with the same mutex that
/// serializes local appends.
#[derive(Debug, Clone)]
pub struct HybridLogicalClock {
    replica_id: String,
    ms: i64,
    counter: u32,
}

impl HybridLogicalClock {
    pub fn new(replica_id: impl Into<String>, last: Option<&str>) -> Self {
        let replica_id = replica_id.into();
        let (mut ms, mut counter) = (0, 0);
        if let Some(last) = last {
            if let Ok((last_ms, last_counter, _)) = parse(last) {
                if last_ms <= unix_ms() + MAX_FUTURE_DRIFT_MS {
                    ms = last_ms;
                    counter = last_counter;
                }
            }
        }
        Self {
            replica_id,
            ms,
            counter,
        }
    }

    fn within_future_drift(ms: i64) -> bool {
        ms <= unix_ms() + MAX_FUTURE_DRIFT_MS
    }

    /// Stamp a new local op; strictly greater than everything already seen.
    pub fn tick(&mut self) -> String {
        let now = unix_ms();
        if now > self.ms {
            self.ms = now;
            self.counter = 0;
        } else if self.counter < MAX_COUNTER {
            self.counter += 1;
        } else {
            // Counter exhaustion within one millisecond is pathological; step
            // the physical component rather than wrapping and reordering.
            self.ms += 1;
            self.counter = 0;
        }
        render(self.ms, self.counter, &self.replica_id)
    }

    /// Absorb a remote op's instant so future local ticks sort after it.
    pub fn observe(&mut self, remote_hlc: &str) {
        let Ok((remote_ms, remote_counter, _)) = parse(remote_hlc) else {
            return;
        };
        if !Self::within_future_drift(remote_ms) {
            return;
        }
        if remote_ms > self.ms || (remote_ms == self.ms && remote_counter > self.counter) {
            self.ms = remote_ms;
            self.counter = remote_counter;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hlc_round_trips_and_orders_lexically() {
        let mut clock = HybridLogicalClock::new("rep_0123456789abcdef0123456789abcdef", None);
        let first = clock.tick();
        let second = clock.tick();
        assert!(first < second);
        let (ms, counter, replica) = parse(&first).expect("parse first");
        assert_eq!(replica, "rep_0123456789abcdef0123456789abcdef");
        assert!(ms > 0);
        assert!(counter <= MAX_COUNTER);
    }

    #[test]
    fn observe_absorbs_remote_instant() {
        let remote = render(unix_ms() + 10, 7, "rep_remote");
        let mut clock = HybridLogicalClock::new("rep_local", None);
        clock.observe(&remote);
        let local = clock.tick();
        assert!(local > remote);
    }

    #[test]
    fn malformed_is_rejected() {
        assert!(parse("not-an-hlc").is_err());
    }
}
