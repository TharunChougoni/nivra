//! Arena research protocol. All times, returns and calendar decisions come from callers.
use crate::book::{SessionSlot, SleeveId};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod gates;
mod night;
mod statistics;
pub use crate::autoresearch::qualification::Fold;
pub use gates::*;
pub use night::*;
pub use statistics::*;
#[cfg(test)]
mod tests;

macro_rules! names {
 ($name:ident {$($variant:ident => $label:literal),+ $(,)?}) => {
 #[derive(Debug,Copy,Clone,PartialEq,Eq,Ord,PartialOrd,Hash,Serialize,Deserialize)]
 pub enum $name { $(#[serde(rename=$label)] $variant),+ }
 impl $name {pub const fn as_str(self)-> &'static str { match self {$(Self::$variant=>$label),+} }}
 impl std::fmt::Display for $name {fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str(self.as_str())}}
 impl std::str::FromStr for $name {type Err=&'static str;fn from_str(s:&str)->Result<Self,Self::Err>{match s {$($label=>Ok(Self::$variant),)+ _=>Err("research_label_unknown")}}}
 };
}
names!(ArenaId {CashSwing=>"cash_swing",CashIntraday=>"cash_intraday",OptionsOpen=>"options:open",OptionsMidday=>"options:midday",OptionsAfternoon=>"options:afternoon"});
impl ArenaId {
    pub const ALL: [Self; 5] = [
        Self::CashSwing,
        Self::CashIntraday,
        Self::OptionsOpen,
        Self::OptionsMidday,
        Self::OptionsAfternoon,
    ];
    pub fn sleeve(self) -> SleeveId {
        match self {
            Self::CashSwing => SleeveId::CashSwing,
            Self::CashIntraday => SleeveId::CashIntraday,
            _ => SleeveId::Options,
        }
    }
    pub fn slot(self) -> Option<SessionSlot> {
        match self {
            Self::OptionsOpen => Some(SessionSlot::Open),
            Self::OptionsMidday => Some(SessionSlot::Midday),
            Self::OptionsAfternoon => Some(SessionSlot::Afternoon),
            _ => None,
        }
    }
    pub fn abi(self) -> &'static str {
        match self {
            Self::CashIntraday => "strategy_actions_luau_v1",
            Self::CashSwing => "archive_bars_luau_v1",
            _ => "option_candle_backtest_v1",
        }
    }
    pub fn engine(self) -> &'static str {
        match self {
            Self::CashSwing => "archive_bars",
            Self::CashIntraday => "minute_replay",
            _ => "option_backtest",
        }
    }
}
names!(Tier {Explore=>"explore",Validate=>"validate"});
names!(ResearchMove {NewFamily=>"new_family",MutateParent=>"mutate_parent",RepairFailure=>"repair_failure",Revalidate=>"revalidate"});
names!(NightKind {AfterSession=>"after_session",NonSession=>"non_session"});
names!(PromotionState {Forward=>"forward",Eligible=>"eligible",Probation=>"probation",Demoted=>"demoted",Retired=>"retired"});
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromotionEvent {
    Graduate,
    Warn,
    Recover,
    Demote,
    Retire,
}
pub fn transition(
    state: PromotionState,
    event: PromotionEvent,
) -> Result<PromotionState, &'static str> {
    use PromotionEvent::*;
    use PromotionState::*;
    match (state, event) {
        (Demoted | Retired, _) => Err("promotion_terminal"),
        (Forward, Graduate) | (Probation, Recover) => Ok(Eligible),
        (Eligible, Warn) => Ok(Probation),
        (_, Demote) => Ok(Demoted),
        (_, Retire) => Ok(Retired),
        _ => Err("promotion_transition_invalid"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstrumentSplit {
    pub salt: String,
    pub explore_mod: u8,
}
impl Default for InstrumentSplit {
    fn default() -> Self {
        Self {
            salt: "nivra".into(),
            explore_mod: 7,
        }
    }
}
impl InstrumentSplit {
    pub fn admits(&self, tier: Tier, instrument_key: &str) -> bool {
        let hash = Sha256::digest(format!("{}:{instrument_key}", self.salt));
        let bucket = hash
            .iter()
            .fold(0u16, |r, b| (r * 256 + u16::from(*b)) % 10);
        (bucket < u16::from(self.explore_mod)) == (tier == Tier::Explore)
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateRange {
    pub from: NaiveDate,
    pub to: NaiveDate,
}
impl DateRange {
    pub fn contains(self, day: NaiveDate) -> bool {
        (self.from..=self.to).contains(&day)
    }
    pub fn overlaps(self, other: Self) -> bool {
        self.from <= other.to && other.from <= self.to
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct PinnedRelease {
    pub name: String,
    pub manifest_sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PartitionSpec {
    pub arena: ArenaId,
    pub explore: DateRange,
    pub validate: Vec<DateRange>,
    pub instrument_split: Option<InstrumentSplit>,
    pub look_budget: u32,
    pub release_refs: Vec<PinnedRelease>,
    pub costs_sha256: String,
    pub gate_version: u32,
}
impl PartitionSpec {
    /// The separately pinned options release is an explicitly historical
    /// challenge. Its dates can never be reported as a fresh holdout.
    pub fn historical_challenge(&self, range: DateRange) -> bool {
        use chrono::Datelike;
        self.arena.slot().is_some()
            && range.from.year() >= 2017
            && range.to.year() <= 2020
            && self.release_refs.iter().any(|r| {
                r.name == "nifty_options_minute_2017"
                    && crate::hash::is_sha256_hex(&r.manifest_sha256)
            })
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.look_budget == 0 {
            return Err("look_budget_zero");
        }
        if self.explore.from > self.explore.to
            || self.validate.is_empty()
            || self.validate.iter().any(|r| r.from > r.to)
        {
            return Err("partition_range_invalid");
        }
        if self
            .instrument_split
            .as_ref()
            .is_some_and(|s| !(1..10).contains(&s.explore_mod))
        {
            return Err("instrument_split_invalid");
        }
        for (i, r) in self.validate.iter().enumerate() {
            if (self.instrument_split.is_none()
                && r.overlaps(self.explore)
                && !self.historical_challenge(*r))
                || self.validate[..i].iter().any(|v| v.overlaps(*r))
            {
                return Err("partition_overlap");
            }
        }
        Ok(())
    }
    pub fn admits(&self, tier: Tier, day: NaiveDate, instrument: &str) -> bool {
        let in_range = match tier {
            Tier::Explore => self.explore.contains(day),
            Tier::Validate => self.validate.iter().any(|r| r.contains(day)),
        };
        in_range
            && self
                .instrument_split
                .as_ref()
                .is_none_or(|s| s.admits(tier, instrument))
    }
    pub fn canonical_sha256(&self) -> String {
        let mut spec = self.clone();
        spec.validate.sort();
        spec.release_refs.sort();
        crate::hash::sha256_hex(&serde_json::to_vec(&spec).expect("serializable partition"))
    }
}
