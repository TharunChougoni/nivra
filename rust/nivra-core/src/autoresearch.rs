//! The autonomous research loop's IST research-day budget, its working window
//! and the walk-forward fold statistics the arena gates read. Pure functions
//! only; the arena protocol itself is [`crate::research`].
use crate::time::{ist_date, ist_midnight_ms, ist_minute};
use serde::{Deserialize, Serialize};

pub mod qualification;

/// A lowercase slug: a family, a skill name, a mechanism key.
pub fn slug_ok(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text.as_bytes()[0].is_ascii_lowercase()
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Ceilings for one IST research day. Never targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayLimits {
    pub variants: u32,
    pub turns: u32,
    pub calls: u64,
    pub usd_micros: i64,
}

/// What one IST research day has used, counting open reservations at their
/// worst case.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaySpend {
    pub variants: u32,
    pub turns: u32,
    pub calls: u64,
    pub usd_micros: i64,
}

impl DayLimits {
    /// Why one more variant cannot start today, if it cannot.
    pub fn variant_refusal(&self, spent: &DaySpend) -> Option<&'static str> {
        (spent.variants >= self.variants).then_some("day_variants_exhausted")
    }
    /// Why one more turn reserving `calls` and `usd_micros` cannot start.
    pub fn turn_refusal(
        &self,
        spent: &DaySpend,
        calls: u64,
        usd_micros: i64,
    ) -> Option<&'static str> {
        if spent.turns >= self.turns {
            Some("day_turns_exhausted")
        } else if spent.calls.saturating_add(calls) > self.calls {
            Some("day_calls_exhausted")
        } else if spent.usd_micros.saturating_add(usd_micros) > self.usd_micros {
            Some("day_usd_exhausted")
        } else {
            None
        }
    }
}

/// Consecutive autonomous turns the model never answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModelOutage {
    pub turns: u32,
    pub last_ms: i64,
}

impl ModelOutage {
    const FIRST_RETRY_MS: i64 = 10 * 60_000;
    const MAX_RETRY_MS: i64 = 2 * 60 * 60_000;

    /// When the loop may ask the model again: 10 minutes after the first
    /// unanswered turn, doubling to two hours.
    pub fn retry_at_ms(&self) -> Option<i64> {
        let doublings = self.turns.checked_sub(1)?.min(16);
        let wait = (Self::FIRST_RETRY_MS << doublings).min(Self::MAX_RETRY_MS);
        Some(self.last_ms.saturating_add(wait))
    }
}

/// Convert a configured USD amount to whole micro-dollars, rounding up so a
/// reservation never understates cost.
pub fn usd_micros(usd: f64) -> i64 {
    if usd.is_finite() && usd > 0.0 {
        (usd * 1_000_000.0).ceil().min(i64::MAX as f64) as i64
    } else {
        0
    }
}

/// Whether the loop may work now. It runs from the seal until the pre-open
/// stop minute, and through the whole of a day without a session.
pub fn window(
    trading_today: bool,
    sealed_today: bool,
    minute: u32,
    stop_minute: u32,
) -> Result<(), &'static str> {
    if !trading_today || sealed_today || minute < stop_minute {
        Ok(())
    } else {
        Err("waiting_for_seal")
    }
}

/// When the research night that holds `now_ms` began: the last pre-open stop
/// minute at or before it. A night runs from one stop minute to the next, so a
/// 02:00 turn belongs to the night that began the previous morning.
pub fn night_start_ms(now_ms: i64, stop_minute: u32) -> i64 {
    let mut day = ist_date(now_ms);
    if ist_minute(now_ms) < stop_minute {
        day = day.pred_opt().unwrap_or(day);
    }
    ist_midnight_ms(day).saturating_add(i64::from(stop_minute) * 60_000)
}

/// When the loop may take its first step after a session's close: the close
/// minute the calendar names for that session plus the configured delay. The
/// wait is derived from the calendar on every step, so a restart keeps it.
///
/// `None` before the session has closed, on a day without a session and once
/// the delay has passed: a night that never opens never holds the loop.
pub fn close_delay_until(
    close_minute: Option<u32>,
    delay_minutes: u32,
    now_ms: i64,
) -> Option<i64> {
    let close = close_minute?;
    if ist_minute(now_ms) < close {
        return None;
    }
    let midnight = ist_midnight_ms(ist_date(now_ms));
    let opens =
        midnight.checked_add(i64::from(close.checked_add(delay_minutes)?).checked_mul(60_000)?)?;
    (now_ms < opens).then_some(opens)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn at 02:00 belongs to the night before, so the first turn at
    /// 23:00 that evening starts a new night.
    #[test]
    fn a_research_night_runs_from_one_stop_minute_to_the_next() {
        let at = |day: u32, hour: i64, minute: i64| {
            ist_midnight_ms(chrono::NaiveDate::from_ymd_opt(2026, 12, day).unwrap())
                + (hour * 60 + minute) * 60_000
        };
        let stop = 8 * 60 + 30;
        assert_eq!(night_start_ms(at(11, 2, 0), stop), at(10, 8, 30));
        assert_eq!(night_start_ms(at(11, 23, 0), stop), at(11, 8, 30));
        assert_eq!(night_start_ms(at(11, 8, 30), stop), at(11, 8, 30));
        assert!(at(11, 2, 0) < night_start_ms(at(11, 23, 0), stop));
    }

    #[test]
    fn budgets_reset_on_the_ist_day_and_the_window_follows_the_seal() {
        use chrono::NaiveDate;
        let midnight = ist_midnight_ms(NaiveDate::from_ymd_opt(2026, 11, 28).unwrap());
        let before = midnight - 60_000;
        let after = before + 120_000;
        assert_ne!(ist_date(before), ist_date(after));
        assert_eq!(ist_minute(before), 1439);
        let limits = DayLimits {
            variants: 1,
            turns: 2,
            calls: 10,
            usd_micros: usd_micros(0.5),
        };
        let mut spent = DaySpend::default();
        assert_eq!(limits.turn_refusal(&spent, 8, 400_000), None);
        spent.calls = 3;
        assert_eq!(
            limits.turn_refusal(&spent, 8, 400_000),
            Some("day_calls_exhausted")
        );
        spent.variants = 1;
        assert_eq!(
            limits.variant_refusal(&spent),
            Some("day_variants_exhausted")
        );
        let retry = |turns| ModelOutage { turns, last_ms: 7 }.retry_at_ms();
        assert_eq!(retry(0), None);
        assert_eq!(retry(1), Some(600_007));
        assert_eq!(retry(4), Some(4_800_007));
        assert_eq!(retry(5), Some(7_200_007));
        assert_eq!(retry(u32::MAX), Some(7_200_007));
        assert_eq!(window(true, false, 600, 510), Err("waiting_for_seal"));
        assert_eq!(window(true, true, 1200, 510), Ok(()));
        assert_eq!(window(true, false, 300, 510), Ok(()));
        assert_eq!(window(false, false, 700, 510), Ok(()));
        // After a 15:30 close the loop waits the configured delay: five hours
        // hold it until 20:30, and one minute later it steps.
        let close = Some(15 * 60 + 30);
        let open = ist_midnight_ms(NaiveDate::from_ymd_opt(2026, 11, 25).unwrap())
            + (20 * 60 + 30) * 60_000;
        assert_eq!(close_delay_until(close, 300, open - 60_000), Some(open));
        assert_eq!(close_delay_until(close, 300, open), None);
        // Before the close, a day without a session and a zero delay never hold
        // the loop: a session with no close must not wait forever.
        assert_eq!(
            close_delay_until(close, 300, open - 5 * 3_600_000 - 60_000),
            None
        );
        assert_eq!(close_delay_until(None, 300, open - 60_000), None);
        assert_eq!(close_delay_until(close, 0, open - 60_000), None);
    }
}
