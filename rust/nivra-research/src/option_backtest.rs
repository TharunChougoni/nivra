//! Research-only candle backtest of a `strategy_actions_luau_v1` option
//! strategy over the option minute bars of a `research_history` release.
//!
//! Each usable session runs on its nearest usable expiry with that session's
//! official lot. The strategy sees the same observation shape as a paper
//! options call, built from the minute that just closed. Fills are modelled:
//! an entry or a strategy exit fills at the contract's next bar open, a time
//! exit at the first bar open at or after its time, and a stop or target at
//! its trigger price (or the open when the bar gapped through it). Every fill
//! pays the configured spread away from that price, stops are checked before
//! targets when one bar touches both, and fees come from the options sleeve's
//! cost stack. The same pass runs again with the spread doubled. Each call's
//! actions pass the live planner's checks (`ActionBook::check`) before any
//! fills, and a refusal that only a wrong script causes counts as a strategy
//! failure.
//!
//! A report is never evidence for live or paper trading: it says
//! `research_only: true` and names the pinned release it read.
mod acceptance;
mod engine;
mod evidence;
pub use acceptance::*;
pub use evidence::*;

#[cfg(test)]
mod tests;

use chrono::NaiveDate;
use nivra_core::hash::sha256_hex as sha256;
use nivra_core::{
    book::SlotWindow,
    execution::ExitIntent,
    finance::{Amount, CostStack, Price},
    sleeve::SizingPolicy,
    spread::{SpreadModel, SpreadScale},
};
use nivra_luau::luau::action::{ACTION_ABI, ActionBudget, ActionExitIntent};
use nivra_store::market_archive::{
    Client,
    research_history::{OptionSessionData, OptionSessionReader, OptionSessionRef, ReleaseRef},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use engine::Run;
pub(crate) use engine::Script;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// An exit in whole paise, as a strategy writes it, in the planner's prices.
pub(crate) fn exit_intent(exit: ActionExitIntent) -> Result<ExitIntent> {
    let price = |paise: Option<i64>| -> Result<Option<Price>> {
        Ok(paise
            .map(|paise| Price::try_from(Amount::from_paise(paise)))
            .transpose()?)
    };
    Ok(ExitIntent {
        target: price(exit.target_paise)?,
        stop: price(exit.stop_paise)?,
        time: exit.time_ms,
    })
}

/// A planner exit as a strategy reads it, in whole paise.
pub(crate) fn exit_paise(exit: &ExitIntent) -> Result<ActionExitIntent> {
    let paise = |price: Option<Price>| -> Result<Option<i64>> {
        price
            .map(|price| -> Result<i64> {
                Ok(i64::try_from(
                    price.amount().checked_floor_ratio(Amount::from_paise(1))?,
                )?)
            })
            .transpose()
    };
    Ok(ActionExitIntent {
        target_paise: paise(exit.target)?,
        stop_paise: paise(exit.stop)?,
        time_ms: exit.time,
    })
}

pub const ABI: &str = "option_candle_backtest_v1";
/// Nifty options trade on a five-paise grid.
pub const TICK_PAISE: i64 = 5;
/// Strikes each side of the money a strategy sees, as the paper view shows.
pub const STRIKES_NEAR: i64 = 3;
/// Sessions read ahead of each spread's run.
const SESSIONS_AHEAD: usize = 2;
/// The budget of one release read.
const READ_BUDGET: Duration = Duration::from_secs(60);

/// What each fill pays away from the price it fills at: a buy fills that
/// much above, a sell that much below, both rounded outward to the tick. The
/// quote a strategy sees is the bar close with the same offset each side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Spread {
    /// Basis points of the price, rounded up to a whole paisa.
    Bps(u32),
    Paise(u32),
}

impl Spread {
    pub fn validate(self) -> Result<()> {
        match self {
            Self::Bps(bps) if (1..=5_000).contains(&bps) => Ok(()),
            Self::Paise(paise) if (1..=100_000).contains(&paise) => Ok(()),
            _ => Err("option_backtest_spread_invalid".into()),
        }
    }

    pub fn doubled(self) -> Self {
        match self {
            Self::Bps(bps) => Self::Bps(bps * 2),
            Self::Paise(paise) => Self::Paise(paise * 2),
        }
    }

    fn offset(self, price_paise: i64) -> i64 {
        match self {
            Self::Bps(bps) => ceil_div(price_paise * i64::from(bps), 10_000).max(1),
            Self::Paise(paise) => i64::from(paise),
        }
    }

    /// A buy at `price_paise`.
    pub fn buy(self, price_paise: i64) -> i64 {
        ceil_div(price_paise + self.offset(price_paise), TICK_PAISE) * TICK_PAISE
    }

    /// A sell at `price_paise`; never below one tick.
    pub fn sell(self, price_paise: i64) -> i64 {
        ((price_paise - self.offset(price_paise)).div_euclid(TICK_PAISE) * TICK_PAISE)
            .max(TICK_PAISE)
    }
}

/// `value / divisor` rounded up, for a positive divisor.
pub(super) fn ceil_div(value: i64, divisor: i64) -> i64 {
    -(-value).div_euclid(divisor)
}

/// The deterministic book a backtest runs: the options sleeve's capital,
/// sizing and cost stack, the spread (flat or recorded spread model) and the
/// strategy's call budget.
#[derive(Clone, Debug)]
pub struct Settings {
    pub policy: Policy,
    pub spread: Spread,
    pub spread_model: Option<SpreadModel>,
    pub budget: ActionBudget,
}

/// The options sleeve's cost stack, sizing, capital and trading window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub fees: CostStack,
    pub sizing: SizingPolicy,
    pub capital: Amount,
    pub session_start_minute: u32,
    pub session_end_minute: u32,
    /// Optional options session slot window: entries in `entry_from..entry_until`,
    /// stops/targets through `flatten_at`, and forced `slot_end` exit at `flatten_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotWindow>,
}

impl Policy {
    pub fn validate(&self) -> Result<()> {
        self.fees.validate()?;
        self.sizing.validate()?;
        if self.capital <= Amount::ZERO {
            return Err("option_sleeve_capital_required".into());
        }
        if self.session_start_minute >= self.session_end_minute || self.session_end_minute > 1440 {
            return Err("option_backtest_session_invalid".into());
        }
        if let Some(slot) = self.slot
            && !(slot.entry_from < slot.entry_until
                && slot.entry_until <= slot.flatten_at
                && slot.flatten_at <= 1440)
        {
            return Err("slot_window_invalid".into());
        }
        Ok(())
    }
}

/// The strategy as shipped: its Luau source and its parameter object.
#[derive(Clone, Debug)]
pub struct Strategy {
    pub source: String,
    pub params: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub release: ReleaseRef,
    pub underlying: String,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub strategy: Strategy,
    pub settings: Settings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PinnedRelease {
    pub name: String,
    pub manifest_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StrategyIdentity {
    pub abi: &'static str,
    pub source_sha256: String,
    pub params_sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SessionCounts {
    /// Usable session-expiries of the release inside the window.
    pub usable_session_expiries: usize,
    /// Distinct sessions among them; each runs its nearest usable expiry.
    pub usable_sessions: usize,
    pub run: usize,
    pub run_dates: Vec<NaiveDate>,
    pub skipped: usize,
    pub skipped_reasons: BTreeMap<&'static str, usize>,
    /// Usable expiries left out because the same session had a nearer one.
    pub farther_expiries_not_run: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FillModel {
    pub spread_source: &'static str,
    pub spread: Spread,
    pub double_spread: Spread,
    pub tick_paise: i64,
    pub entry: &'static str,
    pub strategy_exit: &'static str,
    pub time_exit: &'static str,
    pub protective_exit: &'static str,
    pub ambiguous_bar: &'static str,
    pub session_end: &'static str,
    pub quote: &'static str,
    pub depth: &'static str,
    pub fees: &'static str,
}

impl FillModel {
    fn new(spread: Spread, uses_model: bool) -> Self {
        Self {
            spread_source: if uses_model {
                "recorded_spread_model"
            } else {
                "flat"
            },
            spread,
            double_spread: spread.doubled(),
            tick_paise: TICK_PAISE,
            entry: "next_bar_open_plus_spread_within_max_price",
            strategy_exit: "next_bar_open_minus_spread",
            time_exit: "first_bar_open_at_or_after_time_minus_spread",
            protective_exit: "trigger_or_gapped_open_minus_spread",
            ambiguous_bar: "stop_first",
            session_end: "last_close_minus_spread",
            quote: "bar_close_plus_minus_spread",
            depth: "bar_volume",
            fees: "options_sleeve_cost_stack_without_slippage_bps",
        }
    }
}

/// One closed round trip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Trade {
    pub session: NaiveDate,
    pub expiry: NaiveDate,
    pub instrument_key: String,
    pub lot_size: u32,
    pub units: u64,
    pub entry_ms: i64,
    pub entry_paise: i64,
    pub exit_ms: i64,
    pub exit_paise: i64,
    pub exit_reason: &'static str,
    pub fees: Amount,
    pub net_pnl: Amount,
}

/// What one spread's run did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Metrics {
    pub spread: Spread,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spread_scale: Option<SpreadScale>,
    pub observations: u64,
    /// Observations whose chain had rows but no row with one affordable lot.
    pub unaffordable_observations: u64,
    pub empty_chain_observations: u64,
    /// Strategy call failures and actions only a wrong script sends, by code.
    pub strategy_failures: BTreeMap<String, u64>,
    pub buy_signals: u64,
    pub entries: u64,
    pub trades: u64,
    pub wins: u64,
    pub losses: u64,
    pub exits: BTreeMap<&'static str, u64>,
    /// Buys refused because the sleeve could not pay for or risk one lot.
    pub affordability_rejections: u64,
    /// Buys whose next open plus spread was above the action's max price.
    pub price_limit_rejections: u64,
    /// Every refused buy by code, the two counts above included.
    pub entry_rejections: BTreeMap<String, u64>,
    /// Bars that touched both the stop and the target; each exited at the stop.
    pub ambiguous_bars: u64,
    pub starting_cash: Amount,
    pub ending_cash: Amount,
    pub gross_pnl: Amount,
    pub fees: Amount,
    pub net_pnl: Amount,
    pub return_bps: i64,
    pub max_drawdown: Amount,
    pub max_drawdown_bps: u64,
    /// The run split by the calendar year of each session, oldest first.
    pub yearly: Vec<YearMetrics>,
    /// The peak-to-trough fall behind `max_drawdown`; `None` without one.
    pub worst_drawdown: Option<DrawdownEpisode>,
    pub trade_log: Vec<Trade>,
}

/// One calendar year of a run. Its drawdown is measured from the highest
/// equity reached inside the year, starting with the equity it opened on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct YearMetrics {
    pub year: i32,
    pub sessions: u64,
    pub trades: u64,
    pub wins: u64,
    pub losses: u64,
    pub net_pnl: Amount,
    pub max_drawdown_bps: u64,
}

/// The session that set the equity peak and the session of the deepest fall
/// below it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DrawdownEpisode {
    pub peak_session: NaiveDate,
    pub trough_session: NaiveDate,
    pub drawdown_bps: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub abi: &'static str,
    pub research_only: bool,
    pub release: PinnedRelease,
    pub underlying: String,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub strategy: StrategyIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotWindow>,
    pub capital: Amount,
    pub sizing: SizingPolicy,
    pub fees: CostStack,
    pub fill_model: FillModel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spread_model_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spread_model_sessions: Option<Vec<NaiveDate>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spread_model_caveat: Option<String>,
    pub sessions: SessionCounts,
    pub normal_spread: Metrics,
    pub double_spread: Metrics,
    pub runtime_ms: u64,
}

impl Request {
    fn validate(&self) -> Result<()> {
        self.settings.policy.validate()?;
        self.settings.spread.validate()?;
        if let Some(model) = &self.settings.spread_model {
            model.validate()?;
        }
        if self.from > self.to {
            return Err("option_backtest_window_invalid".into());
        }
        if !self.strategy.params.is_object() {
            return Err("option_backtest_params_invalid".into());
        }
        Ok(())
    }

    fn identity(&self) -> Result<StrategyIdentity> {
        Ok(StrategyIdentity {
            abi: ACTION_ABI,
            source_sha256: sha256(self.strategy.source.as_bytes()),
            params_sha256: sha256(&serde_json::to_vec(&self.strategy.params)?),
        })
    }
}

/// Each session's nearest usable expiry, and how many farther ones it had.
pub fn nearest_expiries(refs: &[OptionSessionRef]) -> (Vec<OptionSessionRef>, usize) {
    let mut nearest: BTreeMap<NaiveDate, OptionSessionRef> = BTreeMap::new();
    for r in refs.iter().filter(|r| r.expiry >= r.session) {
        nearest
            .entry(r.session)
            .and_modify(|kept| {
                if r.expiry < kept.expiry {
                    *kept = *r;
                }
            })
            .or_insert(*r);
    }
    let kept: Vec<_> = nearest.into_values().collect();
    let farther = refs.len() - kept.len();
    (kept, farther)
}

/// Run the strategy over every usable session of the release in the window,
/// once with the spread and once with it doubled. The listing and every
/// session are read in one snapshot of the release it resolved first.
pub fn run(db: &mut Client, request: &Request) -> Result<Report> {
    run_stoppable(db, request, &|| false)
}
pub fn run_stoppable(
    db: &mut Client,
    request: &Request,
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    if preempted() {
        return Err("decision_preempted".into());
    }
    request.validate()?;
    let started = Instant::now();
    let mut reader =
        OptionSessionReader::open(db, &request.release, &request.underlying, READ_BUDGET)?;
    let refs = reader.sessions((request.from, request.to))?;
    let info = reader.release();
    let release = PinnedRelease {
        name: info.name.clone(),
        manifest_sha256: info.manifest_sha256.clone(),
    };
    let (chosen, farther) = nearest_expiries(&refs);
    let sessions = SessionCounts {
        usable_session_expiries: refs.len(),
        usable_sessions: chosen.len(),
        farther_expiries_not_run: farther,
        ..SessionCounts::default()
    };
    let data = chosen.into_iter().map(|session| reader.read(session));
    let mut report = replay_stoppable(request, release, sessions, data, preempted)?;
    reader.finish()?;
    report.runtime_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(report)
}

/// Run sessions already read, in order. `sessions` carries the counts of the
/// listing; this adds the run and skipped ones.
///
/// Each spread runs on its own thread over the same sessions, and this thread
/// reads and indexes the next session while they run. A failure is the one a
/// single pass would meet first: the earliest session, the normal spread
/// before the doubled one, and any run's failure before a later read's.
pub fn replay(
    request: &Request,
    release: PinnedRelease,
    sessions: SessionCounts,
    data: impl IntoIterator<Item = Result<OptionSessionData>>,
) -> Result<Report> {
    replay_stoppable(request, release, sessions, data, &|| false)
}

fn replay_stoppable(
    request: &Request,
    release: PinnedRelease,
    mut sessions: SessionCounts,
    data: impl IntoIterator<Item = Result<OptionSessionData>>,
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Only the archive reader owns the callback. Workers discard buffered
    // sessions on cancellation instead of draining the read-ahead queue.
    let cancelled = AtomicBool::new(false);

    request.validate()?;
    let started = Instant::now();
    let settings = &request.settings;
    let params = request.strategy.params.to_string();
    let lanes = [
        (settings.spread, SpreadScale::Normal),
        (settings.spread.doubled(), SpreadScale::Double),
    ]
    .map(|(spread, scale)| {
        let pricing = match &settings.spread_model {
            Some(model) => engine::SpreadPricing::Model {
                model: Box::new(model.clone()),
                scale,
            },
            None => engine::SpreadPricing::Flat(spread),
        };
        (spread, pricing)
    });
    let params = params.as_str();
    let (read_failure, [normal_spread, double_spread]) = std::thread::scope(|scope| {
        // The Luau VM stays on the thread that made it.
        let cancelled = &cancelled;
        let workers = lanes.map(|(spread, pricing)| {
            let (sender, sessions) = mpsc::sync_channel::<Arc<engine::Session>>(SESSIONS_AHEAD);
            let worker = scope.spawn(move || {
                let mut run = Run::new(&request.strategy.source, params, spread, pricing, settings);
                for (index, session) in sessions.into_iter().enumerate() {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    run.session(&session, &settings.policy)
                        .map_err(|error| (index, error.to_string()))?;
                }
                run.finish()
                    .map_err(|error| (usize::MAX, error.to_string()))
            });
            (sender, worker)
        });
        let mut read_failure = None;
        let mut data = data.into_iter();
        loop {
            if preempted() {
                cancelled.store(true, Ordering::Relaxed);
                break;
            }
            let Some(data) = data.next() else {
                break;
            };
            let data = match data {
                Ok(data) => data,
                Err(error) => {
                    read_failure = Some((sessions.run, error));
                    break;
                }
            };
            match engine::Session::new(data) {
                Ok(session) => {
                    sessions.run_dates.push(session.session_date());
                    let session = Arc::new(session);
                    // A send fails only when its run has stopped on a failure.
                    if workers
                        .iter()
                        .any(|(sender, _)| sender.send(Arc::clone(&session)).is_err())
                    {
                        break;
                    }
                    sessions.run += 1;
                }
                Err(reason) => {
                    sessions.skipped += 1;
                    *sessions.skipped_reasons.entry(reason).or_default() += 1;
                }
            }
        }
        let results = workers.map(|(sender, worker)| {
            drop(sender);
            worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
        (read_failure, results)
    });
    // Each run failed at a session it was sent, so before any later read; a
    // run's own end comes after every read.
    if cancelled.load(Ordering::Relaxed) || preempted() {
        return Err("decision_preempted".into());
    }
    let run_failure = [&normal_spread, &double_spread]
        .into_iter()
        .filter_map(|metrics| metrics.as_ref().err())
        .min_by_key(|(at, _)| *at);
    if let Some((read_at, error)) = read_failure
        && run_failure.is_none_or(|(at, _)| read_at < *at)
    {
        return Err(error);
    }
    if let Some((_, code)) = run_failure {
        return Err(code.as_str().into());
    }
    Ok(Report {
        abi: ABI,
        research_only: true,
        release,
        underlying: request.underlying.clone(),
        from: request.from,
        to: request.to,
        strategy: request.identity()?,
        slot: settings.policy.slot,
        capital: settings.policy.capital,
        sizing: settings.policy.sizing.clone(),
        fees: settings.policy.fees.clone(),
        fill_model: FillModel::new(settings.spread, settings.spread_model.is_some()),
        spread_model_version: settings.spread_model.as_ref().map(|m| m.version),
        spread_model_sessions: settings.spread_model.as_ref().map(|m| m.sessions.clone()),
        spread_model_caveat: settings.spread_model.as_ref().map(|m| m.caveat.clone()),
        sessions,
        normal_spread: normal_spread.map_err(|(_, code)| code)?,
        double_spread: double_spread.map_err(|(_, code)| code)?,
        runtime_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}
