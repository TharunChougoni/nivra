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
mod cache;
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

/// Hard-gate bounds checked on `normal_spread` before running `double_spread`.
/// When `normal_spread` already fails any bound, `double_spread` is skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoubleSpreadGate {
    pub min_trades: u64,
    pub min_active_sessions: u32,
    pub max_drawdown_bps: u64,
}

impl DoubleSpreadGate {
    pub fn passed(self, m: &Metrics) -> bool {
        if m.net_pnl <= Amount::ZERO
            || m.trades < self.min_trades
            || !m.strategy_failures.is_empty()
            || m.max_drawdown_bps > self.max_drawdown_bps
        {
            return false;
        }
        if self.min_active_sessions > 0 {
            let mut active = 0u32;
            let mut prev = None;
            for trade in &m.trade_log {
                if prev != Some(trade.session) {
                    active = active.saturating_add(1);
                    prev = Some(trade.session);
                    if active >= self.min_active_sessions {
                        break;
                    }
                }
            }
            if active < self.min_active_sessions {
                return false;
            }
        }
        true
    }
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
    /// Optional Explore fail-fast gate: run `normal_spread` first and skip
    /// `double_spread` when `normal_spread` already fails this hard gate.
    /// Always `None` for Validate, CLI, and acceptance checks.
    pub fail_fast_double_spread: Option<DoubleSpreadGate>,
}

/// The options sleeve's cost stack, sizing, capital and trading window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub fees: CostStack,
    pub sizing: SizingPolicy,
    pub capital: Amount,
    /// The sleeve's session daily loss limit, basis points of its session
    /// opening equity. `None` keeps the legacy uncapped gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_bps: Option<u32>,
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
        if self
            .loss_bps
            .is_some_and(|points| !(1..=10_000).contains(&points))
        {
            return Err("option_backtest_loss_bps_invalid".into());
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
    /// When the sleeve's daily loss latch first fired in the run, across its
    /// sessions; `None` when no session breached its `loss_bps` limit.
    pub latched_at_ms: Option<i64>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub double_spread_skipped: bool,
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

/// Each session's nearest future usable expiry (`expiry > session`), and how
/// many other session-expiry rows (same-day expiry or farther expiries) were
/// excluded. Matches live `PaperMandate::admit_option`, which never opens on
/// expiry day and rolls flat books to the next listed expiry.
pub fn nearest_expiries(refs: &[OptionSessionRef]) -> (Vec<OptionSessionRef>, usize) {
    let mut nearest: BTreeMap<NaiveDate, OptionSessionRef> = BTreeMap::new();
    for r in refs.iter().filter(|r| r.expiry > r.session) {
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
/// once with the spread and once with it doubled (unless `fail_fast_double_spread`
/// skips the doubled pass after `normal_spread` fails its hard gate). The
/// listing and every session are read in one snapshot of the release it
/// resolved first, with a verified immutable local cache keyed by release
/// manifest and session list.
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
    let info = reader.release().clone();
    reader.finish()?;
    let release = PinnedRelease {
        name: info.name.clone(),
        manifest_sha256: info.manifest_sha256.clone(),
    };
    let (chosen, farther) = nearest_expiries(&refs);
    let base_sessions = SessionCounts {
        usable_session_expiries: refs.len(),
        usable_sessions: chosen.len(),
        farther_expiries_not_run: farther,
        ..SessionCounts::default()
    };

    let key = cache::cache_key(&info, &request.underlying, STRIKES_NEAR, &chosen);
    let cache_loc = cache::cache_dir().map(|dir| {
        let path = cache::cache_path(&dir, &key);
        (dir, path)
    });

    let pinned_ref = ReleaseRef::pinned(info.name.clone(), info.manifest_sha256.clone());
    let settings = &request.settings;
    let normal_lane = lane_pricing(settings, settings.spread, SpreadScale::Normal);
    let double_lane = lane_pricing(settings, settings.spread.doubled(), SpreadScale::Double);

    let mut sessions = base_sessions.clone();
    let (normal_spread, double_spread, double_spread_skipped) =
        if let Some(gate) = settings.fail_fast_double_spread {
            let [normal] = run_from_cache_or_db(
                db,
                &pinned_ref,
                &info,
                request,
                &chosen,
                &key,
                cache_loc.as_ref(),
                [normal_lane],
                &mut sessions,
                true,
                preempted,
            )?;
            if gate.passed(&normal) {
                let mut ignored = SessionCounts::default();
                let [double] = run_from_cache_or_db(
                    db,
                    &pinned_ref,
                    &info,
                    request,
                    &chosen,
                    &key,
                    cache_loc.as_ref(),
                    [double_lane],
                    &mut ignored,
                    false,
                    preempted,
                )?;
                (normal, double, false)
            } else {
                let double = Run::empty_metrics(
                    double_lane.0,
                    double_lane.1.scale(),
                    settings.policy.capital,
                );
                (normal, double, true)
            }
        } else {
            let [normal, double] = run_from_cache_or_db(
                db,
                &pinned_ref,
                &info,
                request,
                &chosen,
                &key,
                cache_loc.as_ref(),
                [normal_lane, double_lane],
                &mut sessions,
                true,
                preempted,
            )?;
            (normal, double, false)
        };

    build_report(
        request,
        release,
        sessions,
        normal_spread,
        double_spread,
        double_spread_skipped,
        started,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_from_cache_or_db<const N: usize>(
    db: &mut Client,
    pinned_ref: &ReleaseRef,
    info: &nivra_store::market_archive::research_history::ReleaseInfo,
    request: &Request,
    chosen: &[OptionSessionRef],
    key: &[u8; 32],
    cache_loc: Option<&(std::path::PathBuf, std::path::PathBuf)>,
    lanes: [(Spread, engine::SpreadPricing); N],
    sessions: &mut SessionCounts,
    record_sessions: bool,
    preempted: &dyn Fn() -> bool,
) -> Result<[Metrics; N]> {
    if let Some((_, path)) = cache_loc
        && path.exists()
    {
        let mut attempt_sessions = sessions.clone();
        let mut corrupt = false;
        let cached = run_lanes(
            request,
            lanes.clone(),
            &mut attempt_sessions,
            record_sessions,
            preempted,
            |send| match cache::stream_cached(
                path,
                key,
                info,
                &request.underlying,
                chosen,
                preempted,
                |data| {
                    let _ = send(data);
                    Ok(())
                },
            ) {
                Ok(()) => Ok(()),
                Err(cache::CacheReadError::Corrupt) => {
                    corrupt = true;
                    Err("option_backtest_cache_corrupt".into())
                }
                Err(cache::CacheReadError::Consumer(error)) => Err(error),
            },
        );
        if !corrupt {
            *sessions = attempt_sessions;
            return cached;
        }
        let _ = std::fs::remove_file(path);
    }

    let mut owned_reader =
        OptionSessionReader::open(db, pinned_ref, &request.underlying, READ_BUDGET)?;
    let reader = &mut owned_reader;

    let mut writer =
        cache_loc.and_then(|(dir, _)| cache::CacheWriter::create(dir, key, chosen.len()).ok());
    let mut stopped_early = false;
    let result = run_lanes(
        request,
        lanes,
        sessions,
        record_sessions,
        preempted,
        |send| {
            let outcome = reader.stream_near(chosen, STRIKES_NEAR as usize, preempted, |data| {
                if let Some(w) = writer.as_mut()
                    && w.write_session(&data).is_err()
                {
                    writer = None;
                }
                if !send(data) {
                    stopped_early = true;
                    return Err("option_backtest_worker_stopped".into());
                }
                Ok(())
            });
            match outcome {
                Ok(()) => Ok(()),
                Err(_) if stopped_early => Ok(()),
                Err(error) => Err(error),
            }
        },
    );
    let finished = owned_reader.finish();
    if result.is_ok()
        && !stopped_early
        && let Some(w) = writer
    {
        let _ = w.finish();
    }
    let metrics = result?;
    finished?;
    Ok(metrics)
}

fn lane_pricing(
    settings: &Settings,
    spread: Spread,
    scale: SpreadScale,
) -> (Spread, engine::SpreadPricing) {
    let pricing = match &settings.spread_model {
        Some(model) => engine::SpreadPricing::Model {
            model: Box::new(model.clone()),
            scale,
        },
        None => engine::SpreadPricing::Flat(spread),
    };
    (spread, pricing)
}

fn build_report(
    request: &Request,
    release: PinnedRelease,
    sessions: SessionCounts,
    normal_spread: Metrics,
    double_spread: Metrics,
    double_spread_skipped: bool,
    started: Instant,
) -> Result<Report> {
    let settings = &request.settings;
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
        normal_spread,
        double_spread,
        double_spread_skipped,
        runtime_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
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
    request.validate()?;
    let started = Instant::now();
    let settings = &request.settings;
    let normal_lane = lane_pricing(settings, settings.spread, SpreadScale::Normal);
    let double_lane = lane_pricing(settings, settings.spread.doubled(), SpreadScale::Double);

    let (normal_spread, double_spread, double_spread_skipped) =
        if let Some(gate) = settings.fail_fast_double_spread {
            let mut buffered = Vec::new();
            let [normal] = run_lanes(
                request,
                [normal_lane],
                &mut sessions,
                true,
                preempted,
                |send| {
                    for item in data {
                        if preempted() {
                            return Err("decision_preempted".into());
                        }
                        let item = item?;
                        buffered.push(item.clone());
                        if !send(item) {
                            break;
                        }
                    }
                    Ok(())
                },
            )?;
            if gate.passed(&normal) {
                let mut ignored = SessionCounts::default();
                let [double] = run_lanes(
                    request,
                    [double_lane],
                    &mut ignored,
                    false,
                    preempted,
                    |send| {
                        for item in buffered {
                            if preempted() {
                                return Err("decision_preempted".into());
                            }
                            if !send(item) {
                                break;
                            }
                        }
                        Ok(())
                    },
                )?;
                (normal, double, false)
            } else {
                let double = Run::empty_metrics(
                    double_lane.0,
                    double_lane.1.scale(),
                    settings.policy.capital,
                );
                (normal, double, true)
            }
        } else {
            let [normal, double] = run_lanes(
                request,
                [normal_lane, double_lane],
                &mut sessions,
                true,
                preempted,
                |send| {
                    for item in data {
                        if preempted() {
                            return Err("decision_preempted".into());
                        }
                        let item = item?;
                        if !send(item) {
                            break;
                        }
                    }
                    Ok(())
                },
            )?;
            (normal, double, false)
        };

    build_report(
        request,
        release,
        sessions,
        normal_spread,
        double_spread,
        double_spread_skipped,
        started,
    )
}

fn run_lanes<const N: usize>(
    request: &Request,
    lanes: [(Spread, engine::SpreadPricing); N],
    sessions: &mut SessionCounts,
    record_sessions: bool,
    preempted: &dyn Fn() -> bool,
    drive: impl FnOnce(&mut dyn FnMut(OptionSessionData) -> bool) -> Result<()>,
) -> Result<[Metrics; N]> {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Only the archive reader owns the callback. Workers discard buffered
    // sessions on cancellation instead of draining the read-ahead queue.
    let cancelled = AtomicBool::new(false);
    let settings = &request.settings;
    let params = request.strategy.params.to_string();
    let params = params.as_str();
    let (read_failure, results) = std::thread::scope(|scope| {
        // The Luau VM stays on the thread that made it.
        let cancelled = &cancelled;
        let workers = lanes.map(|(spread, pricing)| {
            let (sender, rx) = mpsc::sync_channel::<Arc<engine::Session>>(SESSIONS_AHEAD);
            let worker = scope.spawn(move || {
                let mut run = Run::new(&request.strategy.source, params, spread, pricing, settings);
                for (index, session) in rx.into_iter().enumerate() {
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
        let mut sent = 0usize;
        let mut send_one = |data: OptionSessionData| -> bool {
            if preempted() {
                cancelled.store(true, Ordering::Relaxed);
                return false;
            }
            match engine::Session::new(data) {
                Ok(session) => {
                    if record_sessions {
                        sessions.run_dates.push(session.session_date());
                    }
                    let session = Arc::new(session);
                    // A send fails only when its run has stopped on a failure.
                    if workers
                        .iter()
                        .any(|(sender, _)| sender.send(Arc::clone(&session)).is_err())
                    {
                        return false;
                    }
                    sent += 1;
                    if record_sessions {
                        sessions.run += 1;
                    }
                    true
                }
                Err(reason) => {
                    if record_sessions {
                        sessions.skipped += 1;
                        *sessions.skipped_reasons.entry(reason).or_default() += 1;
                    }
                    true
                }
            }
        };
        let read_failure = match drive(&mut send_one) {
            Ok(()) => None,
            Err(error) if error.to_string() == "decision_preempted" => {
                cancelled.store(true, Ordering::Relaxed);
                None
            }
            Err(error) => Some((sent, error)),
        };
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
    let run_failure = results
        .iter()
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
    Ok(results.map(|r| r.expect("checked for errors above")))
}
