use std::time::Duration;

use crate::tape::Message;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PaceMode {
    /// Sleep the recorded gap before each message, scaled and capped
    Recorded,
    /// Emit as fast as the client reads
    None,
}

#[derive(Debug, Clone, Copy)]
pub struct Pacer {
    pub mode: PaceMode,
    pub scale: f64,
    /// Upper bound on one gap; `0` means uncapped.
    pub cap_ms: u64,
}

impl Pacer {
    /// `(cur.t_offset_ms - prev.t_offset_ms) × scale`, clamped to `cap_ms`.
    /// Gaps, never absolute offsets, so the arithmetic composes whether the
    /// live client is faster or slower than the recorded one.
    #[must_use]
    pub fn gap(&self, prev: Option<&Message>, cur: &Message) -> Duration {
        let Some(prev) = prev else {
            return Duration::ZERO;
        };
        if self.mode == PaceMode::None {
            return Duration::ZERO;
        }
        // Offsets are milliseconds of one session, far below f64's exact
        // integer range.
        #[allow(clippy::cast_precision_loss)]
        let raw = cur.t_offset_ms.saturating_sub(prev.t_offset_ms) as f64 * self.scale;
        if raw <= 0.0 {
            return Duration::ZERO;
        }
        #[allow(clippy::cast_precision_loss)]
        let capped = if self.cap_ms > 0 {
            raw.min(self.cap_ms as f64)
        } else {
            raw
        };
        Duration::from_secs_f64(capped / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::Direction;

    fn at(t: u64) -> Message {
        Message::classify(0, t, Direction::AgentToClient, r#"{"method":"m"}"#)
    }

    #[test]
    fn scales_and_caps() {
        let pacer = Pacer {
            mode: PaceMode::Recorded,
            scale: 0.25,
            cap_ms: 100,
        };
        assert_eq!(pacer.gap(Some(&at(0)), &at(200)), Duration::from_millis(50));
        assert_eq!(
            pacer.gap(Some(&at(0)), &at(507_000)),
            Duration::from_millis(100)
        );
        assert_eq!(
            pacer.gap(Some(&at(50)), &at(40)),
            Duration::ZERO,
            "clock skew is not a sleep"
        );
        assert_eq!(pacer.gap(None, &at(40)), Duration::ZERO);
    }

    #[test]
    fn none_never_sleeps_and_zero_cap_is_uncapped() {
        let none = Pacer {
            mode: PaceMode::None,
            scale: 1.0,
            cap_ms: 0,
        };
        assert_eq!(none.gap(Some(&at(0)), &at(9_999)), Duration::ZERO);
        let uncapped = Pacer {
            mode: PaceMode::Recorded,
            scale: 1.0,
            cap_ms: 0,
        };
        assert_eq!(
            uncapped.gap(Some(&at(0)), &at(9_999)),
            Duration::from_millis(9_999)
        );
    }
}
