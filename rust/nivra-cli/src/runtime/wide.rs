//! Dated cash-only scanner and single durable portfolio owner.
use super::*;
use super::{Fail, LIVE_ENABLED, failure_code};
use crate::alert::{Alerts, Event};
use nivra_cli::lock::AdvisoryLock;
use nivra_core::decision::{ProtectionReceipt, apply_protection_receipt};
use nivra_core::finance::{Amount, Price};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) mod alerts;
pub(in crate::runtime) mod controller;
mod equity;
pub(super) use controller::run;
mod operator;
pub(super) use operator::{
    config_apply, planner_recover, planner_recover_protection_only, resume, risk_reset, stop,
};
#[cfg(test)]
use operator::{planner_recover_checked, resume_preflight};
mod projection;
mod reads;
#[cfg(test)]
use reads::*;
mod shadow;
mod shutdown;
pub(in crate::runtime) mod strategy_run;
mod tape;
use projection::execution_projection;
use shadow::{ShadowScorer, ShadowSelection};
#[cfg(test)]
use shadow::{sandbox_failure_detail, shadow_regime_inputs};
pub(in crate::runtime) mod universe;
use alerts::{scanner_fresh_drop, scanner_fresh_drop_feed_ready};
use nivra_core::execution::{Portfolio, Scanner, a};
use nivra_core::feature_store::FeatureStore;
use universe::{Instrument, Universe};

fn session_features(c: &Config, config: Option<&planner::PlannerConfig>) -> Result<FeatureStore> {
    let settings = config
        .and_then(|c| c.discovery.as_ref())
        .map(|d| d.feature_store.clone())
        .unwrap_or_default();
    let mut store = FeatureStore::new(settings)?;
    let session_open_ms = chrono::NaiveTime::from_num_seconds_from_midnight_opt(
        c.execution.session_start_minute.saturating_mul(60),
        0,
    )
    .and_then(|time| {
        c.session
            .and_time(time)
            .and_local_timezone(nivra_core::time::ist_offset())
            .single()
    })
    .map(|stamp| stamp.timestamp_millis());
    store.reset_for_session_at(c.session, Some(millis()), session_open_ms);
    Ok(store)
}

pub(in crate::runtime) fn observe_feature(
    store: &mut FeatureStore,
    key: &str,
    price: Price,
    receipt: i64,
) {
    let price = price.amount().to_f64();
    if price.is_finite() {
        // Shadow-only rejection must never interrupt the financial path.
        let _ = store.observe(key, price, receipt);
    }
}

/// Read-only NSE index context for scanner/digest use. Index levels are never
/// tradeable: they never enter `Universe::instruments`, the cash scanner
/// ranking, or paper execution admission.
#[derive(Clone, Debug, Default)]
pub(in crate::runtime) struct IndexContext {
    observations: BTreeMap<String, IndexObservation>,
    regime: Option<IndexRegime>,
}

#[derive(Clone, Debug)]
struct IndexObservation {
    price: Price,
    source: i64,
    receipt: i64,
    prior_close: Option<Price>,
    change_bps: Option<f64>,
    fresh: bool,
}

#[derive(Clone, Debug)]
struct IndexRegime {
    label: String,
    inputs: nivra_core::regime::RegimeInputs,
}

impl IndexObservation {
    fn of(point: &super::market_feed::Point, fresh: bool) -> Self {
        let change_bps = point.prior_close.and_then(|prior| {
            let price = price_f64(point.price)?;
            let change = (price / price_f64(prior)? - 1.0) * 10_000.0;
            change.is_finite().then_some(change)
        });
        Self {
            price: point.price,
            source: point.source,
            receipt: point.receipt,
            prior_close: point.prior_close,
            change_bps,
            fresh,
        }
    }
}

impl IndexContext {
    /// Replace one captured index point with a newer tick.
    pub(in crate::runtime) fn refresh(&mut self, key: &str, point: &super::market_feed::Point) {
        if self
            .point(key)
            .is_none_or(|(_, _, receipt)| point.receipt > receipt)
        {
            self.observations
                .insert(key.to_owned(), IndexObservation::of(point, true));
        }
    }

    /// Capture configured index points from the existing feed snapshot. Missing
    /// keys stay missing; nothing is invented or promoted to a trade candidate.
    pub(super) fn capture(
        c: &Config,
        points: &BTreeMap<String, super::market_feed::Point>,
        store: &FeatureStore,
        settings: &super::market_feed::Settings,
        now: i64,
        activity: Option<i64>,
    ) -> Self {
        let fresh = activity.is_some_and(|at| {
            now.checked_sub(at)
                .is_some_and(|age| (0..=settings.scan_activity_timeout_ms).contains(&age))
        });
        let mut observations = BTreeMap::new();
        for key in &c.index_feeds.keys {
            let Some(point) = points.get(key) else {
                continue;
            };
            observations.insert(key.clone(), IndexObservation::of(point, fresh));
        }
        let regime = c
            .index_feeds
            .regime
            .as_ref()
            .and_then(|cfg| index_regime(cfg, &c.index_feeds.keys, points, store));
        Self {
            observations,
            regime,
        }
    }

    /// Price, source time and original receipt time of a captured index
    /// point. The caller applies its own freshness gate to the receipt.
    pub(super) fn point(&self, key: &str) -> Option<(Price, i64, i64)> {
        self.observations
            .get(key)
            .map(|o| (o.price, o.source, o.receipt))
    }

    /// Intraday regime facts when all inputs are finite.
    pub(in crate::runtime) fn regime_facts(&self) -> Option<crate::runtime::agent::RegimeFacts> {
        let r = self.regime.as_ref()?;
        let i = &r.inputs;
        (i.session_return.is_finite()
            && i.opening_gap.is_finite()
            && i.realised_volatility.is_finite()
            && i.breadth.is_finite())
        .then(|| crate::runtime::agent::RegimeFacts {
            source: "index",
            label: r.label.clone(),
            session_return: i.session_return,
            opening_gap: i.opening_gap,
            realised_volatility: i.realised_volatility,
            breadth: i.breadth,
            instrument_count: i.instrument_count,
            minute_count: i.minute_count,
        })
    }

    /// Additive digest/status projection. `tradeable: false` is explicit.
    pub(super) fn json(&self) -> serde_json::Value {
        let observations = self
            .observations
            .iter()
            .map(|(key, o)| {
                serde_json::json!({
                    "instrument_key": key,
                    "price": o.price.amount().to_string(),
                    "source_ms": o.source,
                    "receipt_ms": o.receipt,
                    "prior_close": o.prior_close.map(|p| p.amount().to_string()),
                    "change_bps": o.change_bps,
                    "fresh": o.fresh,
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "paper_only": true,
            "tradeable": false,
            "observations": observations,
            "regime": self.regime.as_ref().map(|r| serde_json::json!({
                "label": r.label,
                "advisory_only": true,
                "session_return": r.inputs.session_return,
                "opening_gap": r.inputs.opening_gap,
                "realised_volatility": r.inputs.realised_volatility,
                "breadth": r.inputs.breadth,
                "instrument_count": r.inputs.instrument_count,
                "minute_count": r.inputs.minute_count,
            })),
            "limitations": [
                "Index levels are non-tradeable context; they never enter the cash universe or paper execution",
                "Regime labels are advisory digest context and grant no trade authority"
            ]
        })
    }
}

fn price_f64(price: Price) -> Option<f64> {
    let value = price.amount().to_f64();
    value.is_finite().then_some(value)
}

/// Advisory index regime: session return/gap from the prior close and observed
/// session open, realised volatility from index minute returns. Context only.
fn index_regime(
    cfg: &nivra_core::regime::RegimeConfig,
    keys: &[String],
    points: &BTreeMap<String, super::market_feed::Point>,
    store: &FeatureStore,
) -> Option<IndexRegime> {
    let mut prior = Vec::new();
    let mut opening = Vec::new();
    let mut current = Vec::new();
    for key in keys {
        let point = points.get(key)?;
        let bars = store.bars(key)?;
        prior.push(price_f64(point.prior_close?)?);
        opening.push(bars.front()?.open());
        current.push(bars.back()?.close());
    }
    let minute_returns = store.market_minute_returns(1);
    let inputs =
        nivra_core::regime::compute_inputs(&prior, &opening, &current, &minute_returns).ok()?;
    let label = nivra_core::regime::classify(&inputs, cfg).label();
    Some(IndexRegime { label, inputs })
}
fn note_feed_health(store: &Arc<Mutex<FeatureStore>>, at: i64, healthy: bool) {
    if let Ok(mut store) = store.lock() {
        store.record_feed_health(at, healthy);
    }
}
pub(super) fn load_scanner(
    db: &Connection,
    preload_max_age: i64,
    now: i64,
    settings: &nivra_core::execution::ExecutionSettings,
) -> Result<Scanner> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS scanner(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);")?;
    let raw: Option<String> = db
        .query_row("SELECT body FROM scanner WHERE id=1", [], |r| r.get(0))
        .optional()?;
    match raw {
        Some(raw) => {
            if raw.len() > 16_000_000 {
                return Err("scanner_size".into());
            }
            // A checkpoint written by a release that stored market fields as
            // `f64` cannot restore its prices. Refuse it by code, so the
            // operator reads a step instead of a serde message.
            let mut s: Scanner = serde_json::from_str(&raw).map_err(|_| "scanner_state_invalid")?;
            s.settings = settings.clone();
            if s.samples.len() > 20000
                || s.ranking.len() > 20000
                || s.samples
                    .values()
                    .any(|v| v.history.len() > settings.history_max_samples)
            {
                return Err("scanner_bounds".into());
            }
            for sample in s.samples.values_mut() {
                sample.metadata_preloaded = preload_max_age > 0
                    && sample.market_fields.is_some()
                    && sample.market_fields_receipt.is_some_and(|at| {
                        now.checked_sub(at)
                            .is_some_and(|age| (0..=preload_max_age).contains(&age))
                    });
                if !sample.metadata_preloaded {
                    sample.market_fields = None;
                    sample.market_fields_receipt = None;
                }
                // A restored connection cannot supply current screening activity.
                sample.scan_activity = None;
            }
            Ok(s)
        }
        None => Ok(Scanner {
            settings: settings.clone(),
            ..Default::default()
        }),
    }
}
pub(super) fn checkpoint_scanner(db: &Connection, s: &Scanner) -> Result<()> {
    // In-process rollover opens a new book without the start-of-process load.
    // Creating the journal here keeps the first open-market scan from crashing.
    db.execute_batch("CREATE TABLE IF NOT EXISTS scanner(id INTEGER PRIMARY KEY CHECK(id=1),body TEXT NOT NULL);")?;
    db.execute(
        "INSERT INTO scanner VALUES(1,?) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
        [serde_json::to_string(s)?],
    )?;
    Ok(())
}
/// The book's persisted portfolio, reconciled; `None` before the first persist.
fn load_planner_config(c: &Config) -> Result<Option<planner::PlannerConfig>> {
    c.planner_config
        .as_deref()
        .map(|path| planner::PlannerConfig::load_for_session(path, c.session))
        .transpose()
}

pub(super) fn attach_risk_policy(
    c: &Config,
    p: &mut Portfolio,
    cfg: Option<&planner::PlannerConfig>,
) -> Result<()> {
    let Some(policy) = cfg.and_then(|cfg| cfg.risk.clone()) else {
        return Ok(());
    };
    let session = nivra_core::time::ExchangeDate::parse(&c.session.to_string())?;
    if p.closed {
        if p.risk
            .as_ref()
            .is_some_and(|state| state.session == session)
        {
            policy.validate()?;
            p.risk_policy = Some(policy);
        }
        return Ok(());
    }
    // Only a book that has never traded starts from its allocation baseline;
    // a running book adopts the policy from its current state.
    if p.risk.is_none() && p.fills.is_empty() && p.positions.is_empty() {
        p.risk = Some(nivra_core::risk::RiskState::new(session, &p.allocations)?);
    }
    p.attach_risk(policy, session)
}

/// Attach the runtime execution, sizing and per-segment fee policies from `c`
/// and ensure every held position has a configured segment fee schedule.
fn attach_runtime_policies(c: &Config, p: &mut Portfolio) -> Result<()> {
    let schedule = c.fee_schedule()?;
    let cash = schedule.cash().clone();
    p.settings = c.execution.clone();
    p.sizing = Some(c.sleeves.policies());
    p.costs = Some(cash);
    let needs_schedule = c.nifty_options.enabled
        || !c.paper_costs_by_segment.is_empty()
        || p.positions.keys().any(|key| {
            nivra_core::market::Segment::from_key(key) != Some(nivra_core::market::Segment::NseEq)
        });
    if needs_schedule {
        p.fee_schedule = Some(schedule);
    }
    for key in p.positions.keys() {
        p.fee_policy(key)?;
    }
    Ok(())
}

/// Reads only, so a read-only view of the live book can use it.
pub(super) fn stored_portfolio(db: &Connection, c: &Config) -> Result<Option<Portfolio>> {
    let record: Option<(String, String)> = db
        .query_row("SELECT binding,body FROM state WHERE id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let Some((binding, body)) = record else {
        return Ok(None);
    };
    if binding != book_binding(c)? {
        if super::cost_policy_only_change(c, db, &binding) {
            return Err("paper_cost_policy_changed".into());
        }
        return Err("state_binding_changed".into());
    }
    let mut p: Portfolio = serde_json::from_str(&body)?;
    p.settings = c.execution.clone();
    p.sizing = Some(c.sleeves.policies());
    p.reconcile()?;
    if c.paper_costs.is_none() || c.paper_costs != p.costs {
        return Err("paper_cost_policy_changed".into());
    }
    attach_runtime_policies(c, &mut p)?;
    if let Some(schedule) = &p.fee_schedule {
        schedule.validate()?;
    }
    let planner_cfg = load_planner_config(c)?;
    attach_risk_policy(c, &mut p, planner_cfg.as_ref())?;
    Ok(Some(p))
}

pub(super) fn pending_fresh_portfolio(c: &Config, now: i64) -> Result<Portfolio> {
    c.sleeves.validate(c.allocation()?)?;
    let mut p = Portfolio::with_allocations(c.sleeves.allocations(now));
    attach_runtime_policies(c, &mut p)?;
    let planner_cfg = load_planner_config(c)?;
    // Runtime authority comes from the explicit selector, not the offline legacy constructor.
    p.model_led = c.strategy == "model_planner_v1"
        && planner_cfg
            .as_ref()
            .is_none_or(|cfg| cfg.model_led != Some(false));
    attach_risk_policy(c, &mut p, planner_cfg.as_ref())?;
    Ok(p)
}

pub(super) fn load_wide(db: &mut Connection, c: &Config) -> Result<Portfolio> {
    if let Some(p) = stored_portfolio(db, c)? {
        return Ok(p);
    }
    let expected_binding = book_binding(c)?;
    let carry = c.directory.join("carry-over.json");
    if carry.exists() {
        let value: serde_json::Value = serde_json::from_slice(
            &crate::read_bounded(&carry, 16_000_000).map_err(|_| "carry_unreadable")?,
        )?;
        rollover::verify_carry(c, &value)?;
        if value["destination_binding"] != expected_binding {
            return Err("carry_binding".into());
        }
        let mut p: Portfolio = serde_json::from_value(value["portfolio"].clone())?;
        let halted_carry = !value["halted_carry"].is_null();
        if !p.model_led
            || p.closed
            || p.stopped
            || p.halted != halted_carry
            || (p.halted && (p.health != rollover::PROTECTIVE_HEALTH || p.positions.is_empty()))
        {
            return Err("carry_invalid".into());
        }
        if halted_carry {
            // One durable adoption record; protection-only entries stay blocked
            // until the reviewed planner-recover clears the carried halt.
            rollover::record_protective_carry(db, &value, millis())?;
        }
        // Cash keeps `paper_costs`; the schedule lookup is the single fee source.
        attach_runtime_policies(c, &mut p)?;
        p.reconcile()?;
        let planner_cfg = load_planner_config(c)?;
        attach_risk_policy(c, &mut p, planner_cfg.as_ref())?;
        return Ok(p);
    }
    if rollover::published_decision(c)["carry_required"] == true {
        return Err("carry_missing_no_capital_reset".into());
    }
    pending_fresh_portfolio(c, millis())
}
use rusqlite::OptionalExtension;
fn record_halt_transition(db: &Connection, p: &Portfolio, at: i64) -> Result<()> {
    if !p.halted {
        return Ok(());
    }
    let prior: Option<String> = db
        .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
        .optional()?;
    let already_halted = prior
        .as_deref()
        .map(serde_json::from_str::<Portfolio>)
        .transpose()?
        .is_some_and(|p| p.halted);
    if !already_halted {
        db.execute_batch("CREATE TABLE IF NOT EXISTS paper_halt_history(id INTEGER PRIMARY KEY,at INTEGER NOT NULL,reason TEXT NOT NULL,source TEXT NOT NULL);")?;
        db.execute(
            "INSERT INTO paper_halt_history(at,reason,source) VALUES(?,?,'state_transition')",
            rusqlite::params![at, p.health],
        )?;
    }
    Ok(())
}
pub(super) fn last_halt_reason(db: &Connection) -> Result<(String, &'static str)> {
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='paper_halt_history')", [], |r|r.get(0))?;
    if exists
        && let Some(reason) = db
            .query_row(
                "SELECT reason FROM paper_halt_history ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
    {
        return Ok((reason, "state_transition"));
    }
    Err("planner_recover_halt_not_eligible_halt_history_missing".into())
}
fn stopped_restart_warning(p: &Portfolio) -> Option<&'static str> {
    if !p.stopped || p.closed {
        return None;
    }
    Some(if p.halted {
        "stopped_open_session_restart_requires_review classification=halt_requires_review: paper book remains halted and stopped; inspect original halt before reviewed recovery"
    } else {
        "stopped_open_session_restart_requires_review classification=expected_not_failure: paper book remains operator-stopped; inspect and run resume --confirm-paper-review before starting the service"
    })
}
fn mark_operator_stopped(p: &mut Portfolio) {
    if !p.closed {
        p.stopped = true;
        if !p.halted {
            p.health = "operator_stopped".into();
        }
    }
}
pub(in crate::runtime) fn persist(
    db: &mut Connection,
    c: &Config,
    p: &Portfolio,
    at: i64,
    receipt: Option<i64>,
    raw: Option<&str>,
    event: &str,
) -> Result<()> {
    persist_bound(db, &book_binding(c)?, p, at, receipt, raw, event)
}

/// [`persist`] with the book binding the caller already hashed for this
/// dated book.
pub(super) fn persist_bound(
    db: &mut Connection,
    binding: &str,
    p: &Portfolio,
    at: i64,
    receipt: Option<i64>,
    raw: Option<&str>,
    event: &str,
) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    persist_state(&tx, binding, p, at, receipt, raw, event)?;
    tx.commit()?;
    Ok(())
}

fn persist_state(
    tx: &rusqlite::Transaction<'_>,
    binding: &str,
    p: &Portfolio,
    at: i64,
    receipt: Option<i64>,
    raw: Option<&str>,
    event: &str,
) -> Result<()> {
    p.reconcile()?;
    record_halt_transition(tx, p, at)?;
    tx.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?,?,?,?)",
        rusqlite::params![at, receipt, raw, event],
    )?;
    tx.execute(
        "INSERT INTO state VALUES(1,?,?) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
        rusqlite::params![binding, serde_json::to_string(p)?],
    )?;
    Ok(())
}

/// Tick event for a stretch the research quote tape could not cover: top-K
/// names a full depth batch left out, or a feed fallback that paused the
/// depth read. No receipt is invented for it.
pub(crate) const QUOTE_TAPE_GAP_EVENT: &str = "quote_tape_gap";

/// How a quote receipt is represented in the durable ledger. A receipt the
/// archive could not take becomes an explicit gap at its original time; it is
/// never published as an archive reference and no quote is invented for it.
pub(super) enum QuoteEvidence {
    /// The body to record: an archive reference, or a legacy inline receipt.
    Recorded(String),
    /// The body of an explicit gap and the reason it could not be archived.
    Gap { body: String, reason: String },
}

impl QuoteEvidence {
    pub(super) fn recorded(body: String) -> Self {
        Self::Recorded(body)
    }

    pub(super) fn gap(purpose: &str, receipt: i64, reason: String, raw: &str) -> Self {
        Self::Gap {
            body: serde_json::json!({
                "kind":"archive_quote_gap",
                "purpose":purpose,
                "received_ms":receipt,
                "reason":reason,
                "sha256":digest(raw.as_bytes())
            })
            .to_string(),
            reason,
        }
    }

    pub(super) fn body(&self) -> &str {
        match self {
            Self::Recorded(body) | Self::Gap { body, .. } => body,
        }
    }

    pub(super) fn archive_failure(&self) -> Option<&str> {
        match self {
            Self::Recorded(_) => None,
            Self::Gap { reason, .. } => Some(reason),
        }
    }

    fn event<'a>(&'a self, recorded: &'a str) -> &'a str {
        if self.archive_failure().is_some() {
            "archive_quote_gap"
        } else {
            recorded
        }
    }
}

/// What the buy path may take on one receipt. Protective exits and sells never
/// consult it.
#[derive(Clone, Copy)]
pub(super) enum BuyPolicy<'a> {
    /// Only these instrument keys passed the fresh-receipt screen. `None` is
    /// the legacy/test path with no screen.
    Screen(Option<&'a BTreeSet<String>>),
    /// New risk is refused with this code and never reaches the execution gate.
    Refuse(&'static str),
}

/// Why a saved plan action may not trade the session's dated instrument
/// master, if it may not. The date comes first: a plan sized on another day's
/// file is refused before the key is looked up, and a key the master lists as
/// suspended is refused by name instead of being skipped for want of a quote.
pub(super) fn authority_refusal(
    authority: Option<&nivra_core::instruments::SessionMaster>,
    session: NaiveDate,
    plan: &serde_json::Value,
    key: &str,
) -> Option<&'static str> {
    // The cash master authorises cash keys. An F&O key's date, lot and tick
    // come from the dated option catalogue the book itself checks.
    if nivra_core::market::Segment::from_key(key) != Some(nivra_core::market::Segment::NseEq) {
        return None;
    }
    let master = authority?;
    match master.tradeable(session, key) {
        Err(code) => Some(code),
        Ok(terms) => {
            // The plan's own snapshot holds the tick its sizing used.
            let recorded = plan["input"]["allowlist"]
                .as_array()?
                .iter()
                .find(|row| row["key"] == key)
                .and_then(|row| row["tick"].as_str())
                .and_then(|tick| Price::parse(tick).ok())?;
            (recorded != terms.tick).then_some("instrument_tick_authority_changed")
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)] // Explicit transaction inputs, including the injectable post-lock clock.
pub(super) fn commit_quotes(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    quotes: &BTreeMap<String, Quote>,
    receipt: i64,
    raw: &str,
    clock: impl FnOnce() -> i64,
) -> Result<()> {
    commit_quotes_screened(
        db,
        c,
        p,
        quotes,
        receipt,
        &QuoteEvidence::recorded(raw.to_owned()),
        clock,
        BuyPolicy::Screen(None),
        false,
    )?;
    Ok(())
}
#[allow(clippy::too_many_arguments)] // Runtime supplies the explicit revalidated buy screen; protection/sells bypass it.
fn commit_quotes_screened(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    quotes: &BTreeMap<String, Quote>,
    receipt: i64,
    evidence: &QuoteEvidence,
    clock: impl FnOnce() -> i64,
    buys: BuyPolicy<'_>,
    held_positions: bool,
) -> Result<BTreeMap<String, Quote>> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let now = clock();
    let mut next = p.clone();
    let mut remaining_quotes = apply_protection_receipt(
        &mut next,
        ProtectionReceipt {
            session: c.session,
            at_ms: now,
            expiry_cutoff_minute: held_positions
                .then(|| c.execution.session_end_minute.saturating_sub(30)),
        },
        quotes.clone(),
    )?
    .remaining_quotes;
    let protected = next.clone();
    let protected_quotes = remaining_quotes.clone();
    tx.execute_batch("SAVEPOINT planner_decision")?;
    let action_result = (|| -> Result<Option<serde_json::Value>> {
        ensure_actions(&tx)?;
        let saved_plan = redecision::active_plan(&tx, c)?;
        if let Some(plan) = &saved_plan
            && local(now).date_naive() == c.session
            && (c.execution.session_start_minute..c.execution.session_end_minute)
                .contains(&minute(now))
        {
            let decision = plan["decision_id"]
                .as_str()
                .ok_or("planner_saved_plan_invalid")?;
            // A1 intent binding: revalidate the book and policy revision the
            // intent was produced against. Missing values keep archived legacy
            // plans executable; present values must match exactly.
            let stale_portfolio = plan["portfolio_revision"].as_str().is_some_and(|expected| {
                redecision::portfolio_hash(&next).map_or(true, |current| current != expected)
            });
            let current_cfg = c
                .planner_config
                .as_deref()
                .and_then(|path| planner::PlannerConfig::load_for_session(path, c.session).ok());
            let policy_changed = plan["policy_sha256"].as_str().is_some_and(|expected| {
                current_cfg
                    .as_ref()
                    .and_then(|cfg| planner::policy_bytes(cfg).ok())
                    .map(|bytes| digest(&bytes))
                    .as_deref()
                    != Some(expected)
            });
            let binding_refusal = if stale_portfolio {
                Some("portfolio_changed")
            } else if policy_changed {
                Some("policy_changed")
            } else {
                None
            };
            let verdicts: Vec<planner::Verdict> = serde_json::from_value(plan["verdicts"].clone())?;
            for verdict in verdicts {
                let Some(action) = verdict.action else {
                    continue;
                };
                let done: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM planner_action WHERE decision=? AND idx=?)",
                    rusqlite::params![decision, verdict.index as i64],
                    |r| r.get(0),
                )?;
                if done {
                    continue;
                }
                if let Some(reason) = binding_refusal {
                    tx.execute(
                        "INSERT INTO planner_action VALUES(?,?,?)",
                        rusqlite::params![decision, verdict.index as i64, reason],
                    )?;
                    continue;
                }
                if plan["valid_until_ms"]
                    .as_i64()
                    .is_some_and(|deadline| now > deadline)
                {
                    tx.execute(
                        "INSERT INTO planner_action VALUES(?,?,'plan_expired')",
                        rusqlite::params![decision, verdict.index as i64],
                    )?;
                    continue;
                }
                let instrument: Instrument = serde_json::from_value(
                    plan["input"]["allowlist"]
                        .as_array()
                        .ok_or("planner_allowlist_missing")?
                        .iter()
                        .find(|v| v["key"] == action.instrument_key)
                        .ok_or("planner_instrument_missing")?
                        .clone(),
                )?;
                if matches!(action.side, planner::PlanSide::ReviseExit) {
                    let revised =
                        next.revise_exit(now, &instrument, &action.exit_intent, decision)?;
                    tx.execute(
                        "INSERT INTO planner_action VALUES(?,?,?)",
                        rusqlite::params![
                            decision,
                            verdict.index as i64,
                            if revised {
                                "exit_revised"
                            } else {
                                "exit_revision_rejected"
                            }
                        ],
                    )?;
                    continue;
                }
                let Some(q) = remaining_quotes.get_mut(&action.instrument_key) else {
                    continue;
                };
                if matches!(action.side, planner::PlanSide::Buy) {
                    if nivra_core::market::Segment::from_key(&action.instrument_key)
                        == Some(nivra_core::market::Segment::NseFo)
                        && !planner::option_entry_bound(
                            c,
                            &next,
                            &plan["input"],
                            &action.instrument_key,
                        )
                    {
                        tx.execute(
                            "INSERT INTO planner_action VALUES(?,?,'option_terms_changed')",
                            rusqlite::params![decision, verdict.index as i64],
                        )?;
                        continue;
                    }
                    if let BuyPolicy::Refuse(code) = buys {
                        tx.execute(
                            "INSERT INTO planner_action VALUES(?,?,?)",
                            rusqlite::params![decision, verdict.index as i64, code],
                        )?;
                        continue;
                    }
                    if let BuyPolicy::Screen(Some(keys)) = buys
                        && !keys.contains(&action.instrument_key)
                    {
                        tx.execute(
                            "INSERT INTO planner_action VALUES(?,?,'screen_rejected')",
                            rusqlite::params![decision, verdict.index as i64],
                        )?;
                        continue;
                    }
                    let sleeve = nivra_core::sleeve::Sleeve::of_key(&action.instrument_key);
                    let receipt = redecision::writer_receipt(plan, sleeve);
                    if let Some(reason) = nivra_store::sleeve_writer::refusal(
                        &tx,
                        sleeve,
                        redecision::PI_WRITER,
                        receipt.as_ref(),
                    )? {
                        tx.execute(
                            "INSERT INTO planner_action VALUES(?,?,?)",
                            rusqlite::params![decision, verdict.index as i64, reason],
                        )?;
                        continue;
                    }
                }
                let buy = matches!(action.side, planner::PlanSide::Buy);
                let max_price = action.max_price.ok_or("planner_action_max_price_missing")?;
                let before_action = next.fills.len();
                let outcome = next.execute_plan(
                    now,
                    &instrument,
                    q,
                    buy,
                    verdict.units,
                    max_price,
                    action.exit_intent,
                    decision,
                )?;
                let verdict_code = if outcome.is_ok() {
                    for fill in &next.fills[before_action..] {
                        q.consume(fill);
                    }
                    "filled"
                } else {
                    "execution_gate_rejected"
                };
                tx.execute(
                    "INSERT INTO planner_action VALUES(?,?,?)",
                    rusqlite::params![decision, verdict.index as i64, verdict_code],
                )?;
                if let Err(refused) = outcome {
                    tx.execute(
                        "INSERT INTO planner_refusal VALUES(?,?,?)",
                        rusqlite::params![decision, verdict.index as i64, refused.code()],
                    )?;
                    let refused_action = RefusedAction {
                        side: if buy { "buy" } else { "sell" },
                        instrument_key: &action.instrument_key,
                        units: verdict.units,
                        max_price: max_price.amount().to_string(),
                    };
                    record_refusal(
                        &tx,
                        now,
                        RefusalSource::Decision(decision),
                        verdict.index,
                        &refused_action,
                        &refused,
                    )?;
                }
            }
        }
        Ok(saved_plan)
    })();
    let saved_plan = match action_result {
        Ok(plan) => {
            tx.execute_batch("RELEASE planner_decision")?;
            plan
        }
        Err(_) => {
            tx.execute_batch("ROLLBACK TO planner_decision; RELEASE planner_decision")?;
            next = protected;
            remaining_quotes = protected_quotes;
            if !next.halted {
                next.health = "planner_authority_invalid_recovery_required".into();
            }
            next.halted = true;
            tx.execute("INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,NULL,'planner_authority_invalid')",[now])?;
            None
        }
    };
    record_halt_transition(&tx, &next, now)?;
    if !next.closed {
        next.risk_evaluate(now)?;
    }
    tx.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?,?,?,?)",
        rusqlite::params![now, receipt, evidence.body(), evidence.event("wide_quotes")],
    )?;
    tx.execute(
        "INSERT INTO state VALUES(1,?,?) ON CONFLICT(id) DO UPDATE SET body=excluded.body",
        rusqlite::params![book_binding(c)?, serde_json::to_string(&next)?],
    )?;
    tx.commit()?;
    *p = next;

    let audit_result = (|| -> Result<()> {
        if let Some(plan) = &saved_plan {
            let id = plan["decision_id"]
                .as_str()
                .ok_or("planner_saved_plan_invalid")?;
            let rows = db
            .prepare("SELECT a.idx,a.verdict,r.reason,e.body FROM planner_action a LEFT JOIN planner_refusal r ON r.decision=a.decision AND r.idx=a.idx LEFT JOIN execution_refusal e ON e.source='decision' AND e.source_id=a.decision AND e.idx=a.idx WHERE a.decision=? ORDER BY a.idx")?
            .query_map([id], |r| {
                let facts = r
                    .get::<_, Option<String>>(3)?
                    .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
                    .map(|body| body["facts"].clone());
                Ok(serde_json::json!({"index":r.get::<_,i64>(0)?,"verdict":r.get::<_,String>(1)?,"reason":r.get::<_,Option<String>>(2)?,"facts":facts}))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
            let audit = c.directory.join("model").join(id);
            if audit.is_dir() {
                rollover::atomic(&audit.join("execution.json"), &serde_json::json!(rows))?;
            }
        }
        Ok(())
    })();
    if audit_result.is_err() {
        planner_incident(db, c, p, now)?;
    }
    if saved_plan
        .as_ref()
        .is_some_and(|plan| !plan["strategy_attribution"].is_null())
        && let Some(path) = &c.planner_config
    {
        let config = planner::PlannerConfig::load_for_session(path, c.session)?;
        if let Some(settings) = &config.discovery {
            super::strategy_results::record_pipeline(settings, c, p, saved_plan.as_ref())?;
        }
    }
    Ok(remaining_quotes)
}
#[cfg(test)]
pub(super) fn check_closed_incident_guard(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    now: i64,
) {
    let original = p.clone();
    let ticks: i64 = db
        .query_row("SELECT count(*) FROM ticks", [], |r| r.get(0))
        .unwrap();
    planner_incident(db, c, p, now).unwrap();
    assert_eq!(*p, original);
    assert_eq!(
        db.query_row("SELECT count(*) FROM ticks", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        ticks
    );
}

fn planner_incident(db: &mut Connection, c: &Config, p: &mut Portfolio, now: i64) -> Result<()> {
    planner_incident_cause(db, c, p, now, None)
}
fn planner_incident_cause(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    now: i64,
    cause: Option<&str>,
) -> Result<()> {
    if closed_incident::closed_sealed(c, p) {
        return Ok(());
    }
    let mut check = match cause {
        Some("planner_event_configuration_changed" | "planner_configuration_failed") => {
            redecision::configuration_check(db, c)
        }
        Some(code) => serde_json::json!({"failed_check": code}),
        None => serde_json::json!({"failed_check": "planner_authority_invalid"}),
    };
    check["paper_only"] = serde_json::json!(true);
    check["live_enabled"] = serde_json::json!(LIVE_ENABLED);
    check["config_transition_command"] =
        serde_json::json!("nivra config-apply --config PAPER_CONFIG --confirm-paper-review");
    check["recovery_command"] = if p.closed {
        serde_json::json!("nivra planner-recover --config PAPER_CONFIG --confirm-paper-review")
    } else if p.model_led && !p.positions.is_empty() {
        serde_json::json!(
            "nivra planner-recover --config PAPER_CONFIG --protection-only --confirm-paper-review"
        )
    } else {
        serde_json::json!("nivra planner-recover --config PAPER_CONFIG --confirm-paper-review")
    };
    db.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,'planner_incident_check')",
        rusqlite::params![now, serde_json::to_string(&check)?],
    )?;
    if p.closed {
        // A closed book cannot trade or require protection. Never convert a
        // config edit into a fresh halt while it is sealed or awaiting review.
        return Ok(());
    }
    if !p.halted {
        p.health = "planner_authority_invalid_recovery_required".into();
    }
    p.halted = true;
    persist(db, c, p, now, None, None, "planner_authority_invalid")
}
pub(super) fn ensure_actions(db: &Connection) -> Result<()> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='planner_action')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        if redecision::has_authority(db)? {
            return Err("planner_action_journal_missing".into());
        }
        db.execute_batch("CREATE TABLE IF NOT EXISTS planner_action(decision TEXT,idx INTEGER,verdict TEXT NOT NULL,PRIMARY KEY(decision,idx));\n         CREATE TABLE IF NOT EXISTS planner_refusal(decision TEXT,idx INTEGER,reason TEXT NOT NULL,PRIMARY KEY(decision,idx));\n         CREATE TABLE IF NOT EXISTS execution_refusal(id INTEGER PRIMARY KEY,at INTEGER NOT NULL,source TEXT NOT NULL,source_id TEXT NOT NULL,idx INTEGER NOT NULL,reason TEXT NOT NULL,body TEXT NOT NULL,UNIQUE(source,source_id,idx));")?;
    } else {
        let refusal_present: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='execution_refusal')",
            [],
            |r| r.get(0),
        )?;
        if !refusal_present {
            db.execute_batch("CREATE TABLE IF NOT EXISTS planner_refusal(decision TEXT,idx INTEGER,reason TEXT NOT NULL,PRIMARY KEY(decision,idx));\n             CREATE TABLE IF NOT EXISTS execution_refusal(id INTEGER PRIMARY KEY,at INTEGER NOT NULL,source TEXT NOT NULL,source_id TEXT NOT NULL,idx INTEGER NOT NULL,reason TEXT NOT NULL,body TEXT NOT NULL,UNIQUE(source,source_id,idx));")?;
        }
    }
    Ok(())
}
/// Who proposed a refused action.
#[derive(Clone, Copy)]
pub(crate) enum RefusalSource<'a> {
    Decision(&'a str),
    /// A registered strategy's call on the observation taken at `observed_at`.
    Strategy {
        id: &'a str,
        observed_at: i64,
    },
}
impl RefusalSource<'_> {
    /// The kind and the id that is unique per proposal: a decision id, or a
    /// strategy id and its observation time as `<strategy_id>@<ms>`.
    fn parts(&self) -> (&'static str, String) {
        match self {
            Self::Decision(id) => ("decision", (*id).to_owned()),
            Self::Strategy { id, observed_at } => ("strategy", format!("{id}@{observed_at}")),
        }
    }
}
#[derive(serde::Serialize)]
pub(crate) struct RefusedAction<'a> {
    pub side: &'static str,
    pub instrument_key: &'a str,
    pub units: u64,
    pub max_price: String,
}
/// One gate refusal with the numbers its check used. The body holds the
/// action and those numbers only: no quote payload, credential or model text.
pub(crate) fn record_refusal(
    db: &Connection,
    at: i64,
    source: RefusalSource<'_>,
    index: usize,
    action: &RefusedAction<'_>,
    refused: &nivra_core::execution::Refused,
) -> Result<()> {
    let (kind, id) = source.parts();
    db.execute(
        "INSERT OR IGNORE INTO execution_refusal(at,source,source_id,idx,reason,body) VALUES(?,?,?,?,?,?)",
        rusqlite::params![
            at,
            kind,
            id,
            index as i64,
            refused.code(),
            serde_json::json!({"action":action,"reason_text":refused.reason.plain(),"facts":refused.facts})
                .to_string()
        ],
    )?;
    Ok(())
}
/// The latest gate refusals, newest first, as the decision brief states them.
/// A book written before this table existed has none.
pub(crate) fn recent_refusals(db: &Connection, limit: usize) -> Result<Vec<serde_json::Value>> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='execution_refusal')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(Vec::new());
    }
    let mut rows = db.prepare(
        "SELECT at,source,source_id,idx,reason,body FROM execution_refusal ORDER BY id DESC LIMIT ?",
    )?;
    let rows = rows
        .query_map([limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(at, source, id, index, code, body)| {
            let body: serde_json::Value = serde_json::from_str(&body)?;
            Ok(serde_json::json!({
                "at_ms":at,"source":{"kind":source,"id":id,"index":index},
                "action":body["action"],"reason":code,"reason_text":body["reason_text"],
                "facts":body["facts"],
            }))
        })
        .collect()
}
fn block_data_failure(db: &mut Connection, c: &Config, p: &mut Portfolio) {
    // The caller records the original read failure and current halted state next.
    if redecision::block(db, c, redecision::DATA_BLOCK).is_err() {
        p.halted = true;
    }
}
fn block_read_failure(db: &mut Connection, c: &Config, p: &mut Portfolio, reason: &str) {
    let block = if redecision::transient_read_failure(reason) {
        redecision::READ_TRANSIENT_BLOCK
    } else {
        redecision::DATA_BLOCK
    };
    if redecision::block(db, c, block).is_err() {
        p.halted = true;
    }
}
#[allow(clippy::too_many_arguments)] // Contain optional planner failure without replacing the financial book.
#[cfg(test)]
fn contain_event_error(
    result: Result<()>,
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    cfg: &mut Option<planner::PlannerConfig>,
    fallback: &mut Option<planner::PlannerConfig>,
    config_reason: &mut Option<&'static str>,
    now: i64,
) -> Result<()> {
    if let Err(error) = result {
        let code = failure_code(error.as_ref());
        if redecision::recoverable_block(&code)
            || matches!(
                code.as_str(),
                "planner_call_timeout"
                    | "harness_deadline_expired"
                    | "harness_turn_budget_exhausted"
                    | "harness_decision_tool_failed_no_entries"
            )
        {
            redecision::fail_pending(db, c, &code)?;
            return Ok(());
        }
        // A live config/prompt edit is an explicit config-apply transition, not
        // an integrity halt. Suspend the planner and keep protection running.
        if code == "planner_event_configuration_changed" {
            if let Some(config) = cfg.take() {
                *fallback = Some(config);
            }
            *config_reason = Some("planner_event_configuration_changed");
            redecision::block(db, c, &code)?;
            let mut check = redecision::configuration_check(db, c);
            check["paper_only"] = serde_json::json!(true);
            check["live_enabled"] = serde_json::json!(LIVE_ENABLED);
            check["recovery_command"] = serde_json::json!(
                "nivra config-apply --config PAPER_CONFIG --confirm-paper-review"
            );
            check["resume_command"] =
                serde_json::json!("nivra resume --config PAPER_CONFIG --confirm-paper-review");
            db.execute(
                "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,'planner_configuration_changed_apply_required')",
                rusqlite::params![now, serde_json::to_string(&check)?],
            )?;
            return Ok(());
        }
        if let Some(config) = cfg.take() {
            *fallback = Some(config);
        }
        *config_reason = Some("planner_integrity_failure");
        db.execute(
            "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,'planner_integrity_failure')",
            rusqlite::params![now, serde_json::json!({"reason":code}).to_string()],
        )?;
        planner_incident_cause(db, c, p, now, Some(&code))?;
    }
    Ok(())
}
mod history;
#[cfg(test)]
pub(super) use history::{
    HISTORY_ATTEMPT_RECOVERED, HISTORY_RECOVERY_RECEIPT_KIND, history_recovery_receipt_path,
};
pub(super) use history::{
    HistoryAttempts, history_attempt_window, history_recover, late_preparation_due,
};

pub(super) fn preparation_request(
    c: &Config,
    instruments: &[Instrument],
    now: i64,
    window: preparation::PreparationWindow,
) -> Result<preparation::PreparationRequest> {
    c.archive_settings()?;
    let (session, previous) = c.next_sessions(local(now).date_naive())?;
    if session != c.session {
        return Err("history_preparation_session_mismatch".into());
    }
    let mut dates = Vec::with_capacity(c.daily_history_sessions);
    let mut day = previous;
    for _ in 0..80 {
        if c.is_trading_day(day)? {
            dates.push(day);
        }
        if dates.len() == c.daily_history_sessions {
            break;
        }
        day = day.pred_opt().ok_or("history_preparation_date_range")?;
    }
    if dates.len() != c.daily_history_sessions {
        return Err("history_preparation_calendar_coverage".into());
    }
    dates.reverse();
    let deadline = window.deadline_ms(c, session, now)?;
    Ok(preparation::PreparationRequest {
        config: c.clone(),
        instruments: instruments.to_vec(),
        target_session: session,
        previous_session: previous,
        required_sessions: dates,
        window,
        deadline_ms: deadline,
    })
}
pub(super) fn history_admitted(c: &Config, history_status: &serde_json::Value) -> bool {
    !c.history_preparation_enabled
        || (history_status["target_session"] == c.session.to_string()
            && history_status["ready_instruments"]
                .as_u64()
                .is_some_and(|n| n > 0)
            && matches!(history_status["status"].as_str(), Some("READY" | "PARTIAL")))
}
pub(super) fn readiness_snapshot(
    c: &Config,
    p: &Portfolio,
    now: i64,
    history: &serde_json::Value,
) -> serde_json::Value {
    readiness_snapshot_for(c, p, now, history, None)
}

pub(super) fn readiness_snapshot_for(
    c: &Config,
    p: &Portfolio,
    now: i64,
    history: &serde_json::Value,
    pending_predecessor: Option<NaiveDate>,
) -> serde_json::Value {
    let models=readiness::report(c,now).unwrap_or_else(|_|serde_json::json!({"status":"model_roles_blocked","reason":"model_readiness_unavailable"}));
    let target = models["target_session"]
        .as_str()
        .and_then(|s| s.parse::<NaiveDate>().ok());
    let disposition = if let Some(predecessor) = pending_predecessor {
        serde_json::json!({"status":"pending_fresh_book","predecessor_session":predecessor})
    } else if let Some(day) = target.filter(|d| *d > c.session) {
        // Judge the next session at its pre-open, or now once that has passed,
        // so a late start reads ready and a passed late-start cutoff reads missed.
        let at = DateTime::parse_from_rfc3339(&format!("{day}T08:30:00+05:30"))
            .map(|v| v.timestamp_millis().max(now));
        match at.ok().and_then(|at| rollover::preview(c, at).ok()) {
            Some(v) => serde_json::json!({"status":v["status"],"reason":v["review"]["status"]}),
            None => {
                serde_json::json!({"status":"blocked","reason":"rollover_readiness_unavailable"})
            }
        }
    } else {
        serde_json::json!({"status":if p.halted||p.stopped||p.closed {"blocked"} else {"current_session"}})
    };
    let lifecycle_blocked = !matches!(
        disposition["status"].as_str(),
        Some("rollover_ready" | "current_session" | "pending_fresh_book")
    );
    let pending_fresh = disposition["status"] == "pending_fresh_book";
    let history_matches = target.is_some_and(|d| {
        history["target_session"] == d.to_string()
            && history["universe_session"]
                .as_str()
                .is_none_or(|s| s == d.to_string())
    });
    let history_ready = history_matches && history["status"] == "READY";
    let history_partial = history_matches
        && history["status"] == "PARTIAL"
        && history["ready_instruments"].as_u64().is_some_and(|n| n > 0);
    let state = if lifecycle_blocked
        || models["status"] == "model_roles_blocked"
        || (history_matches && history["status"] == "BLOCKED")
    {
        "blocked"
    } else if pending_fresh
        || models["status"] != "model_roles_ready"
        || (!history_ready && !history_partial)
    {
        "unknown"
    } else if history_partial {
        "partial"
    } else {
        "ready"
    };
    serde_json::json!({"status":state,"target_session":target,"models":models,"lifecycle":disposition,
        "history":history,"history_preparation_enabled":c.history_preparation_enabled,"checked_at_ms":now})
}

pub(super) fn history_instruments_with_session(c: &Config) -> Result<(Vec<Instrument>, NaiveDate)> {
    match universe::cached(c) {
        Ok(universe) => Ok((universe.instruments, universe.session)),
        Err(error) => {
            if !c.directory.join("wide-universe.json").exists()
                && !c.directory.join("paper.sqlite").exists()
                && let Some(pending) = rollover::pending_fresh_book(c)?
            {
                let universe = universe::cached(&pending.predecessor_config)?;
                return Ok((universe.instruments, universe.session));
            }
            Err(error)
        }
    }
}

pub(super) fn history_instruments(c: &Config) -> Result<Vec<Instrument>> {
    Ok(history_instruments_with_session(c)?.0)
}

pub(super) fn prepare_history_instruments(c: &Config) -> Result<Vec<Instrument>> {
    if c.session < local(millis()).date_naive() {
        return history_instruments(c);
    }
    let _lock = rollover::controller_lock(c)?;
    let client = data::Client::new(&c.market_data_transport)?;
    Ok(universe::prepare(&client, c)?.instruments)
}
#[cfg(test)]
mod tests;
