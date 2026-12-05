//! Price-scale continuity between adjacent daily sessions.
//!
//! A provider that restates its history for a later split or bonus hands back
//! bars on the new scale. Bars archived before the action keep the old one, so
//! the join between them reads as a one-day crash that never happened. This
//! rule names that join. It never infers a ratio: a recorded action between
//! the two sessions restates the earlier price first, and whatever jump is
//! left is reported for the operator to explain with dated evidence.

use super::{RecordedAction, adjust_paise};
use chrono::NaiveDate;
use serde::Serialize;

/// A session keeps its scale when its price stays within this share of the
/// previous session's close, in either direction. NSE price bands stop a
/// normal session near 20%; a 35% gap is a scale change until evidence says
/// otherwise.
pub const SCALE_KEEP_PCT: i64 = 65;

/// One session's prices as the scale check reads them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionPrices {
    pub day: NaiveDate,
    pub open_paise: i64,
    pub close_paise: i64,
}

/// A join between two sessions that no recorded action explains.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ScaleBreak {
    pub prior_day: NaiveDate,
    /// The earlier close, restated by recorded actions between the two days.
    pub prior_close_paise: i64,
    pub day: NaiveDate,
    pub open_paise: i64,
    pub close_paise: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Jump {
    Down,
    Up,
}

fn jump(reference: i64, price: i64) -> Option<Jump> {
    let (reference, price) = (i128::from(reference), i128::from(price));
    let keep = i128::from(SCALE_KEEP_PCT);
    if price * 100 < reference * keep {
        Some(Jump::Down)
    } else if price * keep > reference * 100 {
        Some(Jump::Up)
    } else {
        None
    }
}

/// True when two prints of one session sit on different scales: the archive
/// holds one and a provider now returns the other.
pub fn rescaled(archived_paise: i64, provider_paise: i64) -> bool {
    jump(archived_paise, provider_paise).is_some()
}

/// The break between `prior` and `next`, if any. Actions with an ex-date in
/// `prior.day < ex_date <= next.day` restate the prior close first, so a
/// recorded split reads as continuity. A real move fades by the close; a
/// scale change moves the open and the close together, so both must jump the
/// same way.
pub fn scale_break(
    prior: SessionPrices,
    next: SessionPrices,
    actions: &[RecordedAction],
) -> Result<Option<ScaleBreak>, &'static str> {
    let between: Vec<RecordedAction> = actions
        .iter()
        .filter(|action| action.ex_date <= next.day)
        .cloned()
        .collect();
    let reference = adjust_paise(prior.close_paise, prior.day, &between)?;
    let open = jump(reference, next.open_paise);
    if open.is_none() || open != jump(reference, next.close_paise) {
        return Ok(None);
    }
    Ok(Some(ScaleBreak {
        prior_day: prior.day,
        prior_close_paise: reference,
        day: next.day,
        open_paise: next.open_paise,
        close_paise: next.close_paise,
    }))
}

/// Every break in one instrument's series, in day order. `actions` are that
/// instrument's recorded actions.
pub fn scale_breaks(
    series: &[SessionPrices],
    actions: &[RecordedAction],
) -> Result<Vec<ScaleBreak>, &'static str> {
    let mut breaks = Vec::new();
    for pair in series.windows(2) {
        if pair[0].day >= pair[1].day {
            return Err("scale_series_unordered");
        }
        breaks.extend(scale_break(pair[0], pair[1], actions)?);
    }
    Ok(breaks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corporate::{ActionKind, Rule, ShareRatio};

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn session(text: &str, open: i64, close: i64) -> SessionPrices {
        SessionPrices {
            day: day(text),
            open_paise: open,
            close_paise: close,
        }
    }

    fn bonus(ex_date: &str, before: u32, after: u32) -> RecordedAction {
        RecordedAction::new(
            "NSE_EQ|INE338H01029",
            day(ex_date),
            ActionKind::Bonus,
            Rule::Shares(ShareRatio::new(before, after).unwrap()),
        )
        .unwrap()
    }

    /// The archive held Concord Biotech through 10-29 on the old scale. A
    /// later download, already restated for the 1:1 bonus, joined it at 10-30.
    fn mixed_series() -> Vec<SessionPrices> {
        vec![
            session("2026-10-28", 122_500, 122_800),
            session("2026-10-29", 122_900, 123_060),
            session("2026-10-30", 61_600, 62_280),
            session("2026-11-03", 62_300, 62_400),
            session("2026-11-04", 62_450, 62_500),
        ]
    }

    #[test]
    fn only_a_join_no_recorded_action_explains_reads_as_a_scale_break() {
        let breaks = scale_breaks(&mixed_series(), &[]).unwrap();
        assert_eq!(
            breaks,
            [ScaleBreak {
                prior_day: day("2026-10-29"),
                prior_close_paise: 123_060,
                day: day("2026-10-30"),
                open_paise: 61_600,
                close_paise: 62_280,
            }]
        );
        // Recording NSE's ex-date restates every bar before 11-04, including
        // the ones the provider had already restated. The read is still broken,
        // now in two places, so the check keeps naming the series.
        let recorded = scale_breaks(&mixed_series(), &[bonus("2026-11-04", 1, 2)]).unwrap();
        assert_eq!(
            recorded
                .iter()
                .map(|found| (found.prior_day, found.day))
                .collect::<Vec<_>>(),
            [
                (day("2026-10-29"), day("2026-10-30")),
                (day("2026-11-03"), day("2026-11-04")),
            ]
        );
        // An action recorded where the archive's scale actually changes
        // restates the old close onto the new scale and the series continues.
        assert!(
            scale_breaks(&mixed_series(), &[bonus("2026-10-30", 1, 2)])
                .unwrap()
                .is_empty()
        );
        // Pashupati's 3:2 bonus: two shares became five.
        let pashupati = [
            session("2026-11-11", 8_700, 8_809),
            session("2026-11-12", 3_300, 3_348),
        ];
        assert_eq!(scale_breaks(&pashupati, &[]).unwrap().len(), 1);
        assert!(
            scale_breaks(&pashupati, &[bonus("2026-11-12", 2, 5)])
                .unwrap()
                .is_empty()
        );
        // A 20% band move and a gap down that recovers by the close are
        // ordinary sessions.
        let series = [
            session("2026-02-02", 10_000, 10_000),
            session("2026-02-03", 8_000, 8_000),
            session("2026-02-04", 5_000, 7_900),
        ];
        assert!(scale_breaks(&series, &[]).unwrap().is_empty());
        // An unrecorded consolidation doubles the price: a break upward.
        let consolidation = [
            session("2026-02-02", 10_000, 10_000),
            session("2026-02-03", 19_900, 20_100),
        ];
        assert_eq!(scale_breaks(&consolidation, &[]).unwrap().len(), 1);
        assert!(rescaled(123_060, 61_530));
        assert!(!rescaled(123_060, 123_000));
        assert_eq!(
            scale_breaks(&[series[1], series[0]], &[]).err(),
            Some("scale_series_unordered")
        );
    }
}
