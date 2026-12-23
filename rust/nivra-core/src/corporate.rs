//! Recorded corporate actions and the price basis they give a replayed series.
//!
//! Nothing here infers an action. Every rule comes from a recorded ex-date and
//! the share ratio or cash amount its source stated. A series read over a
//! window is restated onto the scale of the window's last session, so a split
//! or a bonus never reads as a price drop and a dividend never reads as a loss.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

mod scale;
pub use scale::{SCALE_KEEP_PCT, ScaleBreak, SessionPrices, rescaled, scale_break, scale_breaks};

/// Which prices a bar or quote read carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceBasis {
    /// Prices restated onto the window's last session by the recorded actions
    /// whose ex-date falls inside the window.
    #[default]
    RecordedActionAdjusted,
    /// The archive's own prices, with no recorded action applied.
    Source,
}

impl PriceBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecordedActionAdjusted => "recorded_action_adjusted",
            Self::Source => "source",
        }
    }
}

/// The action kinds the archive records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Split,
    Bonus,
    Dividend,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::Bonus => "bonus",
            Self::Dividend => "dividend",
        }
    }

    /// Splits and bonuses restate the share count; a dividend pays cash.
    pub fn restates_shares(self) -> bool {
        match self {
            Self::Split | Self::Bonus => true,
            Self::Dividend => false,
        }
    }
}

/// A share restatement as the source states it: `before` shares become
/// `after`, so a price printed before the ex-date multiplies by
/// `before / after`. A 1:2 split and a 1:1 bonus both halve it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRatio {
    pub before: u32,
    pub after: u32,
}

impl ShareRatio {
    pub fn new(before: u32, after: u32) -> Result<Self, &'static str> {
        // A zero side states nothing, and an equal share count restates
        // nothing; neither is a ratio an operator recorded.
        if before == 0 || after == 0 || before == after {
            return Err("corporate_action_ratio_invalid");
        }
        Ok(Self { before, after })
    }
}

/// The price rule one recorded action states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Shares(ShareRatio),
    Cash { paise: i64 },
}

/// One recorded action. `kind` and `rule` must agree: a split or bonus states
/// a share ratio, a dividend states a cash amount per share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedAction {
    pub key: String,
    pub ex_date: NaiveDate,
    pub kind: ActionKind,
    pub rule: Rule,
}

impl RecordedAction {
    pub fn new(
        key: impl Into<String>,
        ex_date: NaiveDate,
        kind: ActionKind,
        rule: Rule,
    ) -> Result<Self, &'static str> {
        let key = key.into();
        if key.is_empty() || key.len() > 160 || key.chars().any(char::is_control) {
            return Err("corporate_action_instrument_invalid");
        }
        let restates_shares = kind.restates_shares();
        let matched = match rule {
            Rule::Shares(_) => restates_shares,
            Rule::Cash { paise } => !restates_shares && paise > 0,
        };
        if !matched {
            return Err("corporate_action_rule_mismatch");
        }
        Ok(Self {
            key,
            ex_date,
            kind,
            rule,
        })
    }
}

/// What a read applied, in the shape its report names it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedActions {
    /// Recorded actions inside the window, each of which restates at least one
    /// price the read returned.
    pub count: usize,
    pub ex_dates: Vec<NaiveDate>,
    pub kinds: Vec<String>,
}

impl AppliedActions {
    pub fn of(actions: &[RecordedAction]) -> Self {
        let mut ex_dates: Vec<NaiveDate> = actions.iter().map(|a| a.ex_date).collect();
        ex_dates.sort_unstable();
        ex_dates.dedup();
        // A fixed kind order keeps the report stable across reads.
        let kinds = [ActionKind::Split, ActionKind::Bonus, ActionKind::Dividend]
            .into_iter()
            .filter(|kind| actions.iter().any(|action| action.kind == *kind))
            .map(|kind| kind.as_str().to_owned())
            .collect();
        Self {
            count: actions.len(),
            ex_dates,
            kinds,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// The actions a read applies, or the refusal a source-price read needs. A
/// replay that would compare a pre-ex-date entry with a post-ex-date quote
/// must stop with `corporate_action_missing`, never report the break.
pub fn applied_for(
    basis: PriceBasis,
    recorded: &[RecordedAction],
) -> Result<&[RecordedAction], &'static str> {
    if basis == PriceBasis::Source && !recorded.is_empty() {
        return Err("corporate_action_missing");
    }
    Ok(recorded)
}

/// Restate one price printed on `day` onto the scale after every recorded
/// action whose ex-date is later than `day`. A price printed on or after an
/// ex-date is already on that scale and keeps its value.
///
/// Share ratios compose before any cash is subtracted, so one rounding
/// applies to a day with several actions. A result that is not a positive
/// price is an evidence error, never a price to invent.
pub fn adjust_paise(
    price_paise: i64,
    day: NaiveDate,
    actions: &[RecordedAction],
) -> Result<i64, &'static str> {
    if price_paise <= 0 {
        return Err("corporate_action_price_invalid");
    }
    let (mut numerator, mut denominator) = (1i128, 1i128);
    let mut cash = 0i64;
    for action in actions {
        if action.ex_date <= day {
            continue;
        }
        match action.rule {
            Rule::Shares(ratio) => {
                numerator = numerator
                    .checked_mul(i128::from(ratio.before))
                    .ok_or("corporate_action_adjustment_overflow")?;
                denominator = denominator
                    .checked_mul(i128::from(ratio.after))
                    .ok_or("corporate_action_adjustment_overflow")?;
            }
            Rule::Cash { paise } => {
                cash = cash
                    .checked_add(paise)
                    .ok_or("corporate_action_adjustment_overflow")?;
            }
        }
    }
    let scaled = i128::from(price_paise)
        .checked_mul(numerator)
        .ok_or("corporate_action_adjustment_overflow")?;
    // Paise are integers, so a ratio that does not divide exactly rounds half
    // up. The direction is fixed here so two reads of one window agree.
    let adjusted = i64::try_from(
        scaled
            .checked_add(denominator / 2)
            .ok_or("corporate_action_adjustment_overflow")?
            / denominator,
    )
    .map_err(|_| "corporate_action_adjustment_overflow")?;
    let net = adjusted
        .checked_sub(cash)
        .ok_or("corporate_action_adjustment_overflow")?;
    if net <= 0 {
        return Err("corporate_action_price_not_positive");
    }
    Ok(net)
}

/// Invert recorded share-ratio actions (`Split`, `Bonus`) whose `ex_date > day`
/// on a provider-restated price, restoring it to the unadjusted scale traded on
/// `day`. Cash dividends are ignored because providers do not rescale candle
/// prices for ordinary dividends.
pub fn unadjust_paise(
    price_paise: i64,
    day: NaiveDate,
    actions: &[RecordedAction],
) -> Result<i64, &'static str> {
    if price_paise <= 0 {
        return Err("corporate_action_price_invalid");
    }
    let (mut numerator, mut denominator) = (1i128, 1i128);
    for action in actions {
        if action.ex_date <= day {
            continue;
        }
        if let Rule::Shares(ratio) = action.rule {
            numerator = numerator
                .checked_mul(i128::from(ratio.after))
                .ok_or("corporate_action_adjustment_overflow")?;
            denominator = denominator
                .checked_mul(i128::from(ratio.before))
                .ok_or("corporate_action_adjustment_overflow")?;
        }
    }
    let scaled = i128::from(price_paise)
        .checked_mul(numerator)
        .ok_or("corporate_action_adjustment_overflow")?;
    let unadjusted = i64::try_from(
        scaled
            .checked_add(denominator / 2)
            .ok_or("corporate_action_adjustment_overflow")?
            / denominator,
    )
    .map_err(|_| "corporate_action_adjustment_overflow")?;
    if unadjusted <= 0 {
        return Err("corporate_action_price_not_positive");
    }
    Ok(unadjusted)
}

/// Invert recorded share-ratio actions (`Split`, `Bonus`) whose `ex_date > day`
/// on a provider-restated share volume, restoring it to the share count traded
/// on `day`.
pub fn unadjust_volume(
    volume: i64,
    day: NaiveDate,
    actions: &[RecordedAction],
) -> Result<i64, &'static str> {
    if volume < 0 {
        return Err("corporate_action_volume_invalid");
    }
    if volume == 0 {
        return Ok(0);
    }
    let (mut numerator, mut denominator) = (1i128, 1i128);
    for action in actions {
        if action.ex_date <= day {
            continue;
        }
        if let Rule::Shares(ratio) = action.rule {
            numerator = numerator
                .checked_mul(i128::from(ratio.before))
                .ok_or("corporate_action_adjustment_overflow")?;
            denominator = denominator
                .checked_mul(i128::from(ratio.after))
                .ok_or("corporate_action_adjustment_overflow")?;
        }
    }
    let scaled = i128::from(volume)
        .checked_mul(numerator)
        .ok_or("corporate_action_adjustment_overflow")?;
    i64::try_from(
        scaled
            .checked_add(denominator / 2)
            .ok_or("corporate_action_adjustment_overflow")?
            / denominator,
    )
    .map_err(|_| "corporate_action_adjustment_overflow")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn action(text: &str, kind: ActionKind, rule: Rule) -> RecordedAction {
        RecordedAction::new("NSE_EQ|SYNTHETIC", day(text), kind, rule).unwrap()
    }

    #[test]
    fn recorded_ratios_and_cash_restate_only_prices_before_the_ex_date() {
        let split = action(
            "2026-02-10",
            ActionKind::Split,
            Rule::Shares(ShareRatio::new(1, 2).unwrap()),
        );
        let dividend = action("2026-03-10", ActionKind::Dividend, Rule::Cash { paise: 25 });
        let actions = [split.clone(), dividend.clone()];
        // Before both ex-dates: 100.00 halved, then 0.25 off each share.
        assert_eq!(adjust_paise(10_000, day("2026-02-09"), &actions), Ok(4_975));
        // Between them: the split already happened.
        assert_eq!(adjust_paise(10_000, day("2026-02-10"), &actions), Ok(9_975));
        // On or after the last ex-date nothing is restated.
        assert_eq!(
            adjust_paise(10_000, day("2026-03-10"), &actions),
            Ok(10_000)
        );
        assert_eq!(adjust_paise(10_000, day("2026-03-11"), &[]), Ok(10_000));
        // A 1:1 bonus (one new share for each held) states 1 share becomes
        // 2, exactly as a 1:2 split does.
        let bonus = action(
            "2026-02-10",
            ActionKind::Bonus,
            Rule::Shares(ShareRatio::new(1, 2).unwrap()),
        );
        assert_eq!(
            adjust_paise(10_001, day("2026-02-09"), std::slice::from_ref(&bonus)),
            Ok(5_001)
        );
        // Un-adjusting restores a provider-restated pre-ex-date bar onto the
        // as-traded scale while leaving post-ex-date bars and dividends alone.
        assert_eq!(
            unadjust_paise(38_660, day("2026-02-09"), &actions),
            Ok(77_320)
        );
        assert_eq!(
            unadjust_paise(39_075, day("2026-02-10"), &actions),
            Ok(39_075)
        );
        assert_eq!(
            unadjust_volume(2_590_538, day("2026-02-09"), std::slice::from_ref(&bonus)),
            Ok(1_295_269)
        );
        assert_eq!(
            unadjust_volume(2_219_374, day("2026-02-10"), &[bonus]),
            Ok(2_219_374)
        );
        assert_eq!(unadjust_volume(0, day("2026-02-09"), &actions), Ok(0));
        assert_eq!(
            unadjust_paise(0, day("2026-02-09"), &actions),
            Err("corporate_action_price_invalid")
        );
        assert_eq!(
            unadjust_volume(-1, day("2026-02-09"), &actions),
            Err("corporate_action_volume_invalid")
        );
        let pashupati = action(
            "2026-11-12",
            ActionKind::Bonus,
            Rule::Shares(ShareRatio::new(2, 5).unwrap()),
        );
        assert_eq!(
            unadjust_paise(3_524, day("2026-11-11"), std::slice::from_ref(&pashupati)),
            Ok(8_810)
        );
        assert_eq!(
            adjust_paise(8_810, day("2026-11-11"), &[pashupati]),
            Ok(3_524)
        );
        assert_eq!(
            AppliedActions::of(&actions),
            AppliedActions {
                count: 2,
                ex_dates: vec![day("2026-02-10"), day("2026-03-10")],
                kinds: vec!["split".into(), "dividend".into()],
            }
        );
        assert!(AppliedActions::default().is_empty());
        assert_eq!(
            applied_for(PriceBasis::RecordedActionAdjusted, &actions),
            Ok(actions.as_slice())
        );
        assert_eq!(
            applied_for(PriceBasis::Source, &actions),
            Err("corporate_action_missing")
        );
        assert_eq!(applied_for(PriceBasis::Source, &[]), Ok([].as_slice()));
    }

    #[test]
    fn an_action_states_its_own_kind_and_never_an_invented_rule() {
        assert_eq!(
            ShareRatio::new(0, 2).err(),
            Some("corporate_action_ratio_invalid")
        );
        assert_eq!(
            ShareRatio::new(2, 2).err(),
            Some("corporate_action_ratio_invalid")
        );
        assert_eq!(
            RecordedAction::new(
                "NSE_EQ|A",
                day("2026-02-10"),
                ActionKind::Split,
                Rule::Cash { paise: 5 }
            )
            .err(),
            Some("corporate_action_rule_mismatch")
        );
        assert_eq!(
            RecordedAction::new(
                "NSE_EQ|A",
                day("2026-02-10"),
                ActionKind::Dividend,
                Rule::Shares(ShareRatio::new(1, 2).unwrap())
            )
            .err(),
            Some("corporate_action_rule_mismatch")
        );
        assert_eq!(
            RecordedAction::new(
                "",
                day("2026-02-10"),
                ActionKind::Dividend,
                Rule::Cash { paise: 5 }
            )
            .err(),
            Some("corporate_action_instrument_invalid")
        );
        // A dividend larger than the price leaves no positive price to report.
        let dividend = action(
            "2026-02-10",
            ActionKind::Dividend,
            Rule::Cash { paise: 10_000 },
        );
        assert_eq!(
            adjust_paise(9_999, day("2026-02-09"), &[dividend]),
            Err("corporate_action_price_not_positive")
        );
        assert_eq!(
            adjust_paise(0, day("2026-02-09"), &[]),
            Err("corporate_action_price_invalid")
        );
    }
}
