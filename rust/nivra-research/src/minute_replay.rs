//! Fast Explore proxy. A strategy observes completed minutes only. Its orders
//! execute at the first subsequent bar open at or after the latency deadline.
//! The intrabar path is for held protection only, never strategy input.
mod cache;
mod observe;
#[cfg(test)]
mod tests;
use crate::option_backtest::Script;
pub use crate::option_backtest::Strategy;
use chrono::NaiveDate;
use nivra_core::{
    book::SleeveId,
    corporate::PriceBasis,
    decision::{
        CONTRACT_REFUSALS, CurrentReceipt, Intent, ReceiptPolicy, SleeveDecision, SleeveMaster,
    },
    execution::{Fill, Instrument, Portfolio, Quote},
    finance::{Amount, CostClass, CostStack, Money, Price},
    hash::sha256_hex,
    research::{Evidence, InstrumentSplit, ScenarioScore, SpreadScenario, Tier},
    sleeve::{MisWindow, SizingPolicy, SleevePolicies},
    time::{ist_date, ist_minute},
};
use nivra_luau::luau::action::{
    ACTION_ABI, ActionBudget, ActionCosts, ActionSizing, action_runner_sha256, planner_actions,
};
use nivra_store::market_archive::{self, Bar, BarUnit, BarWindow, Client};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Quotes = BTreeMap<String, Quote>;
const SLEEVE: SleeveId = SleeveId::CashIntraday;

/// Increment the simulation revision when changing trading semantics.
pub fn evaluator_sha256() -> String {
    sha256_hex(format!("minute_replay\n{ACTION_ABI}\nsimulation=5\nT-1,close,eligible-open,OLHC,outward-bps,mis,forced-flat,daily-ctx=v2,signal-limit-parity\n{}",action_runner_sha256()).as_bytes())
}

pub struct Request {
    pub strategy: Strategy,
    pub budget: ActionBudget,
    pub capital: Amount,
    pub fees: CostStack,
    pub sizing: SizingPolicy,
    pub mis: MisWindow,
    pub decision_latency_ms: u64,
    /// Per-side offset, rounded out to the instrument tick.
    pub spread_bps: u32,
    pub universe_size: usize,
    pub instrument_split: Option<(InstrumentSplit, Tier)>,
    /// Pinned cash instrument master, including actual ticks.
    pub instruments: BTreeMap<String, Instrument>,
    /// Earlier batches warm up liquidity only.
    pub from: NaiveDate,
    pub to: NaiveDate,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub proxy: bool,
    pub abi: &'static str,
    pub evidence: Evidence,
    pub normal: Diagnostics,
    pub double: Diagnostics,
    pub fills: Vec<Fill>,
    pub double_spread_fills: Vec<Fill>,
    pub universes: BTreeMap<NaiveDate, Vec<String>>,
}

/// One scored session's ranked universe and minute batches, immutable and
/// shared between the parallel normal-spread and double-spread lanes.
pub(super) struct PreparedDay {
    pub(super) day: NaiveDate,
    pub(super) selected: Vec<String>,
    pub(super) day_keys: Vec<String>,
    pub(super) batches: Vec<(i64, Vec<Bar>)>,
}

/// Compact precomputed bid/ask paise for one selected instrument at one minute.
#[derive(Clone, Copy)]
pub(super) struct FastQuote {
    pub(super) bid_paise: i64,
    pub(super) ask_paise: i64,
    pub(super) units: u64,
}
/// The current minute's selected bars and the preceding completed minute's depth.
pub(super) struct MinuteData<'a> {
    pub(super) bars: &'a [Option<Bar>],
    pub(super) depth: &'a [u64],
}

/// Per-day dense lookup tables so the per-minute loop avoids string hashing,
/// Decimal tick divisions, and redundant lexicographic sorts.
pub(super) struct DayContext<'a> {
    pub(super) selected: &'a [String],
    pub(super) instruments: Vec<&'a Instrument>,
    pub(super) ticks: Vec<i64>,
    /// Indices into `0..selected.len()` ordered lexicographically by key.
    pub(super) lex_order: Vec<usize>,
    /// Map from `selected` key to its dense index in `0..selected.len()`.
    pub(super) key_to_selected: HashMap<&'a str, usize>,
}

impl<'a> DayContext<'a> {
    fn new(r: &'a Request, ticks_by_key: &HashMap<String, i64>, selected: &'a [String]) -> Self {
        let mut instruments = Vec::with_capacity(selected.len());
        let mut ticks = Vec::with_capacity(selected.len());
        let mut key_to_selected = HashMap::with_capacity(selected.len());
        for (idx, key) in selected.iter().enumerate() {
            instruments.push(&r.instruments[key]);
            ticks.push(ticks_by_key[key]);
            key_to_selected.insert(key.as_str(), idx);
        }
        let mut lex_order: Vec<usize> = (0..selected.len()).collect();
        lex_order.sort_unstable_by(|&a, &b| selected[a].cmp(&selected[b]));
        Self {
            selected,
            instruments,
            ticks,
            lex_order,
            key_to_selected,
        }
    }
}

fn validate_request(r: &Request) -> Result<HashMap<String, i64>> {
    r.fees.validate()?;
    r.sizing.validate()?;
    let rates = r
        .fees
        .stt
        .get(&CostClass::Equity)
        .ok_or("minute_replay_mis_required")?;
    if !rates.intraday_buy_bps.is_zero()
        || rates.intraday_sell_bps.amount() != Amount::parse("2.5")?
        || r.fees.stamp_duty_buy_bps.amount() != Amount::parse("0.3")?
    {
        return Err("minute_replay_mis_required".into());
    }
    if r.capital <= Amount::ZERO
        || r.from > r.to
        || r.universe_size == 0
        || r.instruments.is_empty()
        || !r.strategy.params.is_object()
        || r.mis.entry_cutoff_minute > r.mis.square_off_minute
        || !(556..930).contains(&r.mis.square_off_minute)
        || r.decision_latency_ms > 60_000
        || !(1..5000).contains(&r.spread_bps)
        || r.instrument_split
            .as_ref()
            .is_some_and(|(s, _)| !(1..10).contains(&s.explore_mod))
    {
        return Err("minute_replay_request_invalid".into());
    }
    let mut ticks = HashMap::with_capacity(r.instruments.len());
    for (key, i) in &r.instruments {
        let tick = Money::try_from(i.tick.amount())
            .ok()
            .and_then(|m| m.to_paise());
        if key != &i.key
            || !key.starts_with("NSE_EQ|")
            || i.etf
            || i.series != "EQ"
            || tick.is_none_or(|n| n <= 0)
        {
            return Err("minute_replay_request_invalid".into());
        }
        ticks.insert(key.clone(), tick.unwrap());
    }
    Ok(ticks)
}

/// Rank each session's causal top-N liquid universe from the prior session's
/// regular-hours turnover, then read and replay only those selected
/// instruments one session at a time so no Postgres `COPY` stays open during
/// Luau execution. Include at least one prior trading session in `warmup_from`.
///
/// Uses an immutable SHA-256-verified on-disk day cache keyed by the
/// authoritative public archive watermark, and runs the normal-spread and
/// double-spread lanes concurrently over shared `Arc<PreparedDay>` batches.
pub fn run_stoppable(
    db: &mut Client,
    request: &Request,
    warmup_from: NaiveDate,
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    let ticks = validate_request(request)?;
    if preempted() {
        return Err("decision_preempted".into());
    }
    let cache_setup = cache::cache_dir().and_then(|dir| {
        let wm = market_archive::bar_watermark(db).ok()?;
        let key = cache::cache_key(&wm, warmup_from, request);
        Some((dir, wm, key))
    });

    if let Some((ref dir, _, ref key)) = cache_setup {
        let path = cache::cache_path(dir, key);
        if path.exists() {
            match run_from_cache(&path, request, &ticks, preempted) {
                Ok(report) => return Ok(report),
                Err(CacheRunError::Preempted) => return Err("decision_preempted".into()),
                Err(CacheRunError::Engine(err)) => return Err(err),
                Err(CacheRunError::Corrupt) => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    run_from_db(db, request, &ticks, warmup_from, cache_setup, preempted)
}

enum CacheRunError {
    Preempted,
    Corrupt,
    Engine(Box<dyn std::error::Error>),
}

fn run_from_cache(
    path: &std::path::Path,
    request: &Request,
    ticks: &HashMap<String, i64>,
    preempted: &dyn Fn() -> bool,
) -> std::result::Result<Report, CacheRunError> {
    let mut reader = cache::CacheReader::open(path).map_err(|_| CacheRunError::Corrupt)?;
    let mut universes = BTreeMap::new();
    let result = run_parallel_lanes(request, ticks, preempted, |emit| {
        while reader.remaining() > 0 {
            if preempted() {
                return Err(ParallelFeedError::Preempted);
            }
            let day = match reader.next_day() {
                Ok(Some(day)) => day,
                Ok(None) | Err(_) => return Err(ParallelFeedError::CacheCorrupt),
            };
            universes.insert(day.day, day.selected.clone());
            emit(Arc::new(day))?;
        }
        reader
            .verify_footer()
            .map_err(|_| ParallelFeedError::CacheCorrupt)?;
        Ok(())
    });
    match result {
        Ok((normal, double)) => {
            assemble_report(request, universes, normal, double).map_err(CacheRunError::Engine)
        }
        Err(ParallelRunError::Preempted) => Err(CacheRunError::Preempted),
        Err(ParallelRunError::CacheCorrupt) => Err(CacheRunError::Corrupt),
        Err(ParallelRunError::Engine(msg)) => Err(CacheRunError::Engine(msg.into())),
    }
}

fn run_from_db(
    db: &mut Client,
    request: &Request,
    ticks: &HashMap<String, i64>,
    warmup_from: NaiveDate,
    cache_setup: Option<(
        std::path::PathBuf,
        market_archive::ArchiveBarWatermark,
        [u8; 32],
    )>,
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    let all_keys: Vec<String> = request.instruments.keys().cloned().collect();
    let daily_turnovers = market_archive::minute_daily_turnover(
        db,
        warmup_from,
        request.to,
        &all_keys,
        Duration::from_secs(120),
    )?;
    let mut plan: Vec<(NaiveDate, Vec<String>)> = Vec::new();
    let mut prev_turnovers: Option<Vec<(String, i128)>> = None;
    for (day, turnovers) in daily_turnovers {
        if preempted() {
            return Err("decision_preempted".into());
        }
        if day >= request.from {
            let mut ranked: Vec<_> = prev_turnovers
                .take()
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, v)| *v > 0)
                .collect();
            if ranked.is_empty() {
                return Err("minute_replay_liquidity_missing".into());
            }
            ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let selected: Vec<String> = ranked
                .into_iter()
                .filter(|(key, _)| {
                    request
                        .instrument_split
                        .as_ref()
                        .is_none_or(|(s, t)| s.admits(*t, key))
                })
                .take(request.universe_size)
                .map(|(key, _)| key)
                .collect();
            plan.push((day, selected));
        }
        prev_turnovers = Some(turnovers);
    }

    let mut writer = cache_setup
        .as_ref()
        .and_then(|(dir, _, key)| cache::CacheWriter::create(dir, key, plan.len()).ok());
    let mut universes = BTreeMap::new();
    let result = run_parallel_lanes(request, ticks, preempted, |emit| {
        for (day, selected) in plan {
            if preempted() {
                return Err(ParallelFeedError::Preempted);
            }
            universes.insert(day, selected.clone());
            let mut day_keys: Vec<String> = Vec::new();
            let mut day_batches: Vec<(i64, Vec<Bar>)> = Vec::new();
            if !selected.is_empty() {
                let window = BarWindow {
                    unit: BarUnit::Minute,
                    from: day,
                    to: day,
                    instruments: Some(selected.clone()),
                    price_basis: PriceBasis::Source,
                };
                market_archive::read_bar_batches(
                    db,
                    &window,
                    Duration::from_secs(60),
                    |at, keys, bars| {
                        if day_keys.is_empty() {
                            day_keys = keys.to_vec();
                        }
                        day_batches.push((at, bars.to_vec()));
                        Ok(())
                    },
                )
                .map_err(|e| ParallelFeedError::Engine(e.to_string()))?;
            }
            let prepared = PreparedDay {
                day,
                selected,
                day_keys,
                batches: day_batches,
            };
            if let Some(w) = writer.as_mut()
                && w.write_day(&prepared).is_err()
            {
                writer = None;
            }
            emit(Arc::new(prepared))?;
        }
        Ok(())
    });

    let (normal, double) = match result {
        Ok(pair) => pair,
        Err(ParallelRunError::Preempted) => return Err("decision_preempted".into()),
        Err(ParallelRunError::CacheCorrupt) => return Err("minute_replay_cache_corrupt".into()),
        Err(ParallelRunError::Engine(msg)) => return Err(msg.into()),
    };

    // Only commit the cache file if the public archive watermark did not move
    // while we streamed the days from PostgreSQL.
    if let (Some(w), Some((_, wm_before, _))) = (writer, cache_setup)
        && market_archive::bar_watermark(db)
            .ok()
            .is_some_and(|wm_after| wm_after == wm_before)
    {
        let _ = w.finish();
    }

    assemble_report(request, universes, normal, double)
}

enum ParallelFeedError {
    Preempted,
    CacheCorrupt,
    WorkerStopped,
    Engine(String),
}

enum ParallelRunError {
    Preempted,
    CacheCorrupt,
    Engine(String),
}

#[derive(Debug, Default, Serialize)]
pub struct Diagnostics {
    pub calls: u64,
    pub buy_signals: u64,
    pub superseded_exits: u64,
    pub strategy_failures: BTreeMap<String, u64>,
    pub entry_rejections: BTreeMap<String, u64>,
}

impl Diagnostics {
    fn failure(&mut self, code: &str) {
        *self.strategy_failures.entry(code.to_owned()).or_default() += 1;
    }
}

type LaneFinished = (Evidence, Vec<Fill>, Diagnostics);

fn run_parallel_lanes(
    request: &Request,
    ticks: &HashMap<String, i64>,
    preempted: &dyn Fn() -> bool,
    feed: impl FnOnce(
        &mut dyn FnMut(Arc<PreparedDay>) -> std::result::Result<(), ParallelFeedError>,
    ) -> std::result::Result<(), ParallelFeedError>,
) -> std::result::Result<(LaneFinished, LaneFinished), ParallelRunError> {
    let abort = AtomicBool::new(false);
    let (tx_normal, rx_normal) = mpsc::sync_channel::<Arc<PreparedDay>>(1);
    let (tx_double, rx_double) = mpsc::sync_channel::<Arc<PreparedDay>>(1);

    let (feed_res, normal_res, double_res) = std::thread::scope(|scope| {
        let abort_ref = &abort;
        let normal_handle =
            scope.spawn(move || run_lane_worker(request, ticks, 1, rx_normal, abort_ref));
        let double_handle =
            scope.spawn(move || run_lane_worker(request, ticks, 2, rx_double, abort_ref));

        let mut send_day = |day: Arc<PreparedDay>| -> std::result::Result<(), ParallelFeedError> {
            if preempted() {
                abort.store(true, Ordering::Release);
                return Err(ParallelFeedError::Preempted);
            }
            if abort.load(Ordering::Acquire) {
                return Err(ParallelFeedError::WorkerStopped);
            }
            if tx_normal.send(Arc::clone(&day)).is_err() || tx_double.send(day).is_err() {
                abort.store(true, Ordering::Release);
                return Err(ParallelFeedError::WorkerStopped);
            }
            Ok(())
        };
        let feed_res = feed(&mut send_day);
        if feed_res.is_err() {
            abort.store(true, Ordering::Release);
        }
        drop(tx_normal);
        drop(tx_double);

        let normal_res = normal_handle
            .join()
            .unwrap_or_else(|_| Err("minute_replay_worker_panic".to_owned()));
        let double_res = double_handle
            .join()
            .unwrap_or_else(|_| Err("minute_replay_worker_panic".to_owned()));
        (feed_res, normal_res, double_res)
    });

    if matches!(feed_res, Err(ParallelFeedError::Preempted)) || preempted() {
        return Err(ParallelRunError::Preempted);
    }
    match feed_res {
        Ok(()) => {}
        Err(ParallelFeedError::CacheCorrupt) => return Err(ParallelRunError::CacheCorrupt),
        Err(ParallelFeedError::Engine(msg)) => return Err(ParallelRunError::Engine(msg)),
        Err(ParallelFeedError::Preempted) => return Err(ParallelRunError::Preempted),
        Err(ParallelFeedError::WorkerStopped) => {}
    }
    let normal = normal_res.map_err(ParallelRunError::Engine)?;
    let double = double_res.map_err(ParallelRunError::Engine)?;
    Ok((normal, double))
}

fn run_lane_worker(
    request: &Request,
    ticks: &HashMap<String, i64>,
    scale: u32,
    rx: mpsc::Receiver<Arc<PreparedDay>>,
    abort: &AtomicBool,
) -> std::result::Result<LaneFinished, String> {
    let mut lane = Lane::new(request, ticks, scale).map_err(|e| {
        abort.store(true, Ordering::Release);
        e.to_string()
    })?;
    let mut last: Option<i64> = None;
    let mut dates: Vec<NaiveDate> = Vec::new();
    let mut seen: Vec<bool> = Vec::new();
    let mut minute_bars: Vec<Option<Bar>> = Vec::new();
    let mut depth: Vec<u64> = Vec::new();
    let mut close_buf: Vec<Option<FastQuote>> = Vec::new();

    while let Ok(prepared) = rx.recv() {
        if abort.load(Ordering::Acquire) {
            return Err("decision_preempted".into());
        }
        dates.push(prepared.day);
        lane.start_day(request).map_err(|e| {
            abort.store(true, Ordering::Release);
            e.to_string()
        })?;
        if prepared.selected.is_empty() {
            continue;
        }
        let day_ctx = DayContext::new(request, ticks, &prepared.selected);
        let mut scratch = observe::Scratch::new();
        let in_master: Vec<bool> = prepared
            .day_keys
            .iter()
            .map(|k| request.instruments.contains_key(k))
            .collect();
        let key_to_sel: Vec<Option<usize>> = prepared
            .day_keys
            .iter()
            .map(|k| day_ctx.key_to_selected.get(k.as_str()).copied())
            .collect();
        seen.resize(prepared.day_keys.len(), false);
        minute_bars.clear();
        minute_bars.resize(prepared.selected.len(), None);
        depth.clear();
        depth.resize(prepared.selected.len(), 0);
        close_buf.clear();
        close_buf.resize(prepared.selected.len(), None);

        for (at, bars) in &prepared.batches {
            if abort.load(Ordering::Acquire) {
                return Err("decision_preempted".into());
            }
            if ist_date(*at) > request.to {
                continue;
            }
            if *at % 60_000 != 0 || last.is_some_and(|t| t >= *at) {
                abort.store(true, Ordering::Release);
                return Err("minute_replay_clock_invalid".into());
            }
            if !(555..930).contains(&ist_minute(*at)) {
                continue;
            }
            last = Some(*at);
            seen.fill(false);
            minute_bars.fill(None);
            for bar in bars {
                let Some(&master_ok) = in_master.get(bar.instrument) else {
                    abort.store(true, Ordering::Release);
                    return Err("minute_replay_key_missing".into());
                };
                if !master_ok {
                    continue;
                }
                if bar.low <= 0
                    || bar.low > bar.open.min(bar.close)
                    || bar.high < bar.open.max(bar.close)
                    || bar.volume < 0
                    || seen[bar.instrument]
                {
                    abort.store(true, Ordering::Release);
                    return Err("minute_replay_bar_invalid".into());
                }
                seen[bar.instrument] = true;
                if let Some(sel_idx) = key_to_sel[bar.instrument] {
                    minute_bars[sel_idx] = Some(*bar);
                }
            }
            if ist_minute(*at) > request.mis.square_off_minute {
                continue;
            }
            lane.minute_dense(
                request,
                *at,
                &day_ctx,
                MinuteData {
                    bars: &minute_bars,
                    depth: &depth,
                },
                &mut close_buf,
                &mut scratch,
            )
            .map_err(|e| {
                abort.store(true, Ordering::Release);
                e.to_string()
            })?;
            for (sel_idx, bar) in minute_bars.iter().enumerate() {
                if let Some(b) = bar {
                    depth[sel_idx] = b.volume as u64;
                }
            }
        }
    }
    if abort.load(Ordering::Acquire) {
        return Err("decision_preempted".into());
    }
    lane.finish(request, &dates).map_err(|e| {
        abort.store(true, Ordering::Release);
        e.to_string()
    })
}

fn assemble_report(
    request: &Request,
    universes: BTreeMap<NaiveDate, Vec<String>>,
    (mut evidence, fills, normal): LaneFinished,
    (stress, double_spread_fills, double): LaneFinished,
) -> Result<Report> {
    let _ = request;
    evidence
        .scenarios
        .push((SpreadScenario::Double, stress.scenarios[0].1.clone()));
    Ok(Report {
        proxy: true,
        abi: ACTION_ABI,
        evidence,
        fills,
        double_spread_fills,
        normal,
        double,
        universes,
    })
}

/// Same streaming path for an already pinned, ordered minute tape.
pub fn replay(
    request: &Request,
    keys: &[String],
    batches: &[(i64, Vec<Bar>)],
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    let mut replay = Replay::new(request)?;
    for (at, bars) in batches {
        replay.batch(*at, keys, bars, preempted)?;
    }
    replay.finish()
}

struct Replay<'a> {
    request: &'a Request,
    ticks: HashMap<String, i64>,
    last: Option<i64>,
    turnover: BTreeMap<String, i128>,
    universes: BTreeMap<NaiveDate, Vec<String>>,
    selected: Vec<String>,
    depth: Vec<u64>,
    minute_bars: Vec<Option<Bar>>,
    close_buf: Vec<Option<FastQuote>>,
    lanes: [Lane; 2],
}

impl<'a> Replay<'a> {
    fn new(r: &'a Request) -> Result<Self> {
        let ticks = validate_request(r)?;
        let lanes = [Lane::new(r, &ticks, 1)?, Lane::new(r, &ticks, 2)?];
        Ok(Self {
            request: r,
            ticks,
            last: None,
            turnover: BTreeMap::new(),
            universes: BTreeMap::new(),
            selected: Vec::new(),
            depth: Vec::new(),
            minute_bars: Vec::new(),
            close_buf: Vec::new(),
            lanes,
        })
    }

    fn batch(
        &mut self,
        at: i64,
        keys: &[String],
        bars: &[Bar],
        stop: &dyn Fn() -> bool,
    ) -> Result<()> {
        if stop() {
            return Err("decision_preempted".into());
        }
        let r = self.request;
        let day = ist_date(at);
        if day > r.to {
            return Ok(());
        }
        if at % 60_000 != 0 || self.last.is_some_and(|t| t >= at) {
            return Err("minute_replay_clock_invalid".into());
        }
        if !(555..930).contains(&ist_minute(at)) {
            return Ok(());
        }
        let new_day = self.last.replace(at).is_none_or(|t| ist_date(t) != day);
        if new_day {
            let mut ranked: Vec<_> = std::mem::take(&mut self.turnover)
                .into_iter()
                .filter(|(_, v)| *v > 0)
                .collect();
            if day >= r.from {
                if ranked.is_empty() {
                    return Err("minute_replay_liquidity_missing".into());
                }
                ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                self.selected = ranked
                    .into_iter()
                    .filter(|(key, _)| {
                        r.instrument_split
                            .as_ref()
                            .is_none_or(|(s, t)| s.admits(*t, key))
                    })
                    .take(r.universe_size)
                    .map(|(key, _)| key)
                    .collect();
                self.universes.insert(day, self.selected.clone());
                self.depth.clear();
                self.depth.resize(self.selected.len(), 0);
                self.minute_bars.clear();
                self.minute_bars.resize(self.selected.len(), None);
                self.close_buf.clear();
                self.close_buf.resize(self.selected.len(), None);
                for lane in &mut self.lanes {
                    lane.start_day(r)?;
                }
            }
        }
        let mut rows = BTreeMap::new();
        for bar in bars {
            let key = keys
                .get(bar.instrument)
                .ok_or("minute_replay_key_missing")?;
            if !r.instruments.contains_key(key) {
                continue;
            }
            if bar.low <= 0
                || bar.low > bar.open.min(bar.close)
                || bar.high < bar.open.max(bar.close)
                || bar.volume < 0
                || rows.insert(key.as_str(), bar).is_some()
            {
                return Err("minute_replay_bar_invalid".into());
            }
            let value = self.turnover.entry(key.clone()).or_default();
            *value = value
                .checked_add(i128::from(bar.close) * i128::from(bar.volume))
                .ok_or("minute_replay_turnover_overflow")?;
        }
        if day < r.from || ist_minute(at) > r.mis.square_off_minute {
            return Ok(());
        }
        let day_ctx = DayContext::new(r, &self.ticks, &self.selected);
        self.minute_bars.fill(None);
        for (idx, key) in self.selected.iter().enumerate() {
            if let Some(&bar) = rows.get(key.as_str()) {
                self.minute_bars[idx] = Some(*bar);
            }
        }
        let mut scratch = observe::Scratch::new();
        for lane in &mut self.lanes {
            lane.minute_dense(
                r,
                at,
                &day_ctx,
                MinuteData {
                    bars: &self.minute_bars,
                    depth: &self.depth,
                },
                &mut self.close_buf,
                &mut scratch,
            )?;
        }
        for (idx, bar) in self.minute_bars.iter().enumerate() {
            if let Some(b) = bar {
                self.depth[idx] = b.volume as u64;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Report> {
        let dates: Vec<_> = self.universes.keys().copied().collect();
        let [normal, double] = self.lanes;
        let normal_out = normal.finish(self.request, &dates)?;
        let double_out = double.finish(self.request, &dates)?;
        assemble_report(self.request, self.universes, normal_out, double_out)
    }
}

struct Pending {
    due: i64,
    instruments: Vec<Instrument>,
    intents: Vec<Intent>,
    held_at_signal: std::collections::BTreeSet<String>,
}

struct Lane {
    spread: u32,
    script: Script,
    run: String,
    book: Portfolio,
    scanner: observe::FastScanner,
    pending: Option<Pending>,
    peak: Amount,
    drawdown: Amount,
    diagnostics: Diagnostics,
    fills: Vec<Fill>,
    trades: Vec<(NaiveDate, Amount)>,
    sizing: ActionSizing,
    costs: ActionCosts,
    ticks: HashMap<String, i64>,
    realised_fills_len: usize,
    realised_today_paise: i64,
}

fn book(r: &Request, cash: Amount) -> Result<Portfolio> {
    let mut book = Portfolio::with_capital(cash);
    book.model_led = true;
    book.mis = r.mis;
    book.costs = Some(r.fees.clone());
    book.sizing = Some(SleevePolicies::funded(&book, |s| {
        (s == SLEEVE).then(|| r.sizing.clone())
    })?);
    Ok(book)
}

#[inline]
fn spread_paise(raw_price: i64, tick: i64, spread_bps: u32) -> Result<(i64, i64)> {
    let tick128 = i128::from(tick);
    let p = i128::from(raw_price);
    let grid = 10_000 * tick128;
    let offset = i128::from(spread_bps);
    let bid = (p * (10_000 - offset) / grid).max(1) * tick128;
    let ask = ((p * (10_000 + offset) + grid - 1) / grid) * tick128;
    Ok((i64::try_from(bid)?, i64::try_from(ask)?))
}

#[inline]
fn quote_from_paise(bid_paise: i64, ask_paise: i64, units: u64, at: i64) -> Result<Quote> {
    Ok(Quote {
        bid: Price::try_from(Amount::from_paise(bid_paise))?,
        ask: Price::try_from(Amount::from_paise(ask_paise))?,
        bid_units: units,
        ask_units: units,
        deeper_bids: vec![],
        source: at,
        receipt: at,
    })
}

impl Lane {
    fn new(r: &Request, ticks: &HashMap<String, i64>, scale: u32) -> Result<Self> {
        let bps = |m: Money| m.amount().to_f64();
        let fees = &r.fees;
        Ok(Self {
            spread: r.spread_bps * scale,
            script: Script::new(&r.strategy.source, &r.strategy.params.to_string(), r.budget),
            run: sha256_hex(r.strategy.source.as_bytes()),
            book: book(r, r.capital)?,
            scanner: observe::FastScanner::default(),
            pending: None,
            peak: r.capital,
            drawdown: Amount::ZERO,
            diagnostics: Diagnostics::default(),
            fills: Vec::new(),
            trades: Vec::new(),
            sizing: ActionSizing {
                risk_per_trade_bps: r.sizing.risk_per_trade_bps.into(),
                max_position_bps: r.sizing.max_position_bps.into(),
                max_positions: r.sizing.max_positions.into(),
            },
            costs: ActionCosts {
                slippage_bps: bps(fees.slippage_bps),
                brokerage_bps: bps(fees.brokerage_bps),
                exchange_bps: bps(fees.exchange_bps),
                sebi_bps: bps(fees.sebi_bps),
                stamp_duty_buy_bps: bps(fees.stamp_duty_buy_bps),
                gst_bps: bps(fees.gst_bps),
                ..Default::default()
            },
            ticks: ticks.clone(),
            realised_fills_len: 0,
            realised_today_paise: 0,
        })
    }

    fn start_day(&mut self, r: &Request) -> Result<()> {
        self.close_day()?;
        self.book = book(r, self.book.cash)?;
        self.scanner.reset();
        self.pending = None;
        self.realised_fills_len = 0;
        self.realised_today_paise = 0;
        Ok(())
    }

    fn close_day(&mut self) -> Result<()> {
        if !self.book.positions.is_empty() {
            return Err("minute_replay_square_off_missing".into());
        }
        self.book.reconcile()?;
        for (f, pnl) in self.book.fills.iter().zip(self.book.realised_net_pnl()) {
            if !f.buy {
                self.trades
                    .push((ist_date(f.at), pnl.ok_or("minute_replay_pnl_missing")?));
            }
        }
        self.fills.append(&mut self.book.fills);
        Ok(())
    }

    fn mark(&mut self) -> Result<()> {
        let equity = self.book.equity()?;
        self.peak = self.peak.max(equity);
        self.drawdown = self.drawdown.max(self.peak.checked_sub(equity)?);
        Ok(())
    }

    fn minute_dense<'a>(
        &mut self,
        r: &'a Request,
        at: i64,
        day: &DayContext<'a>,
        data: MinuteData<'_>,
        close_buf: &mut [Option<FastQuote>],
        scratch: &mut observe::Scratch<'a>,
    ) -> Result<()> {
        let bars = data.bars;
        let depth = data.depth;
        // Never price an open from that minute's eventual volume. Use only
        // the preceding completed bar's depth until this minute closes.
        let square = ist_minute(at) == r.mis.square_off_minute;
        let due = self.pending.as_ref().is_some_and(|p| p.due <= at);
        if !self.book.positions.is_empty() || due {
            let mut open = self.quotes_dense(day, bars, depth, at, |b| b.open, false)?;
            self.protect(at, &mut open)?;
            if square && !self.book.positions.is_empty() {
                return Err("minute_replay_square_off_missing".into());
            }
            if due && !square {
                self.execute(at, open)?;
            }
        }
        if square {
            return Ok(());
        }
        // Fixed low-before-high path, independent of the close. A stop
        // always precedes a target if both would fire within one minute.
        for (offset, price) in [
            (20_000, (|b: &Bar| b.low) as fn(&Bar) -> i64),
            (40_000, |b: &Bar| b.high),
        ] {
            if self.book.positions.is_empty() {
                break;
            }
            let mut q = self.quotes_dense(day, bars, depth, at + offset, price, false)?;
            self.protect(at + offset, &mut q)?;
        }
        let end = at + 60_000;
        let mut any_close = false;
        for (idx, slot) in close_buf.iter_mut().enumerate() {
            if let Some(bar) = bars[idx]
                && bar.volume > 0
            {
                let (bid_paise, ask_paise) = spread_paise(bar.close, day.ticks[idx], self.spread)?;
                *slot = Some(FastQuote {
                    bid_paise,
                    ask_paise,
                    units: bar.volume as u64,
                });
                any_close = true;
            } else {
                *slot = None;
            }
        }
        // Mark the last print just before the boundary. Square-off uses
        // the next minute's opening receipt, never a carried close.
        if !self.book.positions.is_empty() {
            let mut last = Quotes::new();
            for (idx, q) in close_buf.iter().enumerate() {
                if let Some(q) = q {
                    last.insert(
                        day.selected[idx].clone(),
                        quote_from_paise(q.bid_paise, q.ask_paise, q.units, end - 1)?,
                    );
                }
            }
            self.protect(end - 1, &mut last)?;
        }
        self.scanner.record_bars(day, bars);
        if self.pending.is_none() && any_close && ist_minute(end) < r.mis.square_off_minute {
            self.observe_dense(r, end, day, close_buf, bars, scratch)?;
        }
        Ok(())
    }

    fn protect(&mut self, at: i64, quotes: &mut Quotes) -> Result<()> {
        let first = self.book.fills.len();
        self.book.protect(at, quotes)?;
        for f in &self.book.fills[first..] {
            quotes
                .get_mut(&f.instrument.key)
                .ok_or("minute_replay_quote_missing")?
                .consume(f);
        }
        self.mark()
    }

    fn execute(&mut self, at: i64, quotes: Quotes) -> Result<()> {
        let pending = self.pending.take().ok_or("minute_replay_pending_missing")?;
        let mut closed = pending.held_at_signal;
        closed.retain(|key| !self.book.positions.contains_key(key));
        let master = SleeveMaster::at(SLEEVE, at, &pending.instruments)?;
        let outcome = SleeveDecision {
            book: std::mem::take(&mut self.book),
            master,
            observed_quotes: quotes.clone(),
            intents: pending.intents,
            run: &self.run,
            buy_gate: None,
            decision_at_ms: at,
            receipt_policy: ReceiptPolicy::replay(),
        }
        .evaluate(
            |key| {
                quotes.get(key).map(|quote| CurrentReceipt {
                    quote,
                    available_at_ms: at,
                })
            },
            &|| at,
        )?;
        for action in &outcome.actions {
            // Protection runs before the delayed decision. Only one exit per
            // previously held key can be superseded by that protective fill.
            if matches!(
                action.outcome.as_str(),
                "action_sell_unheld" | "action_revise_unheld"
            ) && action.key.as_ref().is_some_and(|key| closed.remove(key))
            {
                self.diagnostics.superseded_exits += 1;
            } else if CONTRACT_REFUSALS.contains(&action.outcome.as_str()) {
                self.diagnostics.failure(&action.outcome);
            }
            if action.side == Some("buy") {
                self.diagnostics.buy_signals += 1;
                if action.outcome != "filled" {
                    *self
                        .diagnostics
                        .entry_rejections
                        .entry(action.outcome.clone())
                        .or_default() += 1;
                }
            }
        }
        self.book = outcome.book;
        self.mark()
    }

    fn quotes_dense(
        &self,
        day: &DayContext<'_>,
        bars: &[Option<Bar>],
        depth: &[u64],
        at: i64,
        price: fn(&Bar) -> i64,
        completed: bool,
    ) -> Result<Quotes> {
        let mut quotes = Quotes::new();
        for (idx, bar) in bars.iter().enumerate() {
            let Some(b) = bar else { continue };
            let units = if completed {
                b.volume as u64
            } else {
                depth[idx]
            };
            if units == 0 {
                continue;
            }
            let (bid, ask) = spread_paise(price(b), day.ticks[idx], self.spread)?;
            quotes.insert(
                day.selected[idx].clone(),
                quote_from_paise(bid, ask, units, at)?,
            );
        }
        Ok(quotes)
    }

    fn finish(mut self, r: &Request, dates: &[NaiveDate]) -> Result<LaneFinished> {
        self.close_day()?;
        let normal = ScenarioScore {
            net_pnl: self.book.cash.checked_sub(r.capital)?,
            max_drawdown_bps: i64::try_from(
                self.drawdown
                    .checked_mul(Amount::from_integer(10_000))?
                    .checked_floor_ratio(r.capital)?,
            )?,
            trades: self.trades.len() as u64,
            active_sessions: 0,
            failures: self.diagnostics.strategy_failures.values().sum(),
        };
        Ok((
            crate::evidence::intraday(r.capital, dates, self.trades, normal, 0)?,
            self.fills,
            self.diagnostics,
        ))
    }
}
