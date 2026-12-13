//! Swing shadow sessions: the dry-run parity of a version's plan. The plan
//! is built as the controller builds it before the open, from official daily
//! bars through the previous session, as if the live book held exactly the
//! replay book. Its orders are then executed at the session's official open
//! from the replay book's holdings and cash, with sells first, sale credit,
//! the shortfall gate, the cost stack's slippage and the live size-down, and
//! the book is marked at the official close against its value at the
//! previous close. An order the open could not fill is a
//! refusal: the simulated book then differs from the replay book the plan
//! targeted. The simulated book is kept after every session and the next
//! session starts from it, so refusals and drift compound as they would on
//! paper instead of resetting to the replay book each night.
use super::{Due, Key, Outcome, transient};
use crate::runtime::Result;
use crate::runtime::strategy_library::choice;
use nivra_core::book::{SleeveId, SwingOpenRun, simulate_swing_open};
use nivra_core::finance::Amount;
use nivra_core::qualification::{Evidence, ScoreboardRow, bps_of};
use nivra_store::market_archive::{BarUnit, BarWindow, read_source_batches};
use nivra_store::research_memory::{Store, SwingShadow};
use std::collections::BTreeMap;
use std::time::Duration;

const SLEEVE: SleeveId = SleeveId::CashSwing;

/// The swing versions still to score on the session, in roster order. None
/// without swing capital or a market archive.
pub(super) fn due(due: &Due<'_>, store: &Store) -> Result<Vec<String>> {
    if due.c.sleeves.cash_swing.capital <= Amount::ZERO || due.c.market_archive.is_none() {
        return Ok(Vec::new());
    }
    let mut versions = Vec::new();
    for entry in due.library.swing_entries()? {
        if due.library.swing_refusal(&entry)?.is_none() {
            versions.push(((entry.strategy_id, None), entry.registered_at_ms));
        }
    }
    // The version the sleeve runs is always scored, so it can be demoted.
    let running = due
        .cfg
        .sleeve_policy(SLEEVE)
        .ok()
        .and_then(|policy| choice::choose(due.library, &policy).ok()?.running)
        .filter(|running| !choice::is_fallback(&running.run_id()))
        .map(|running| (running.run_id(), None));
    let running: Vec<Key> = running.into_iter().collect();
    Ok(due
        .unscored(store, SLEEVE, versions, &running)?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

/// Dry-run one version on the session and record its row. Waits, recording
/// nothing, until the archive holds the session's daily bars.
pub(super) fn score(due: &Due<'_>, store: &mut Store, version: &str) -> Result<Outcome> {
    let c = due.c;
    let key: Key = (version.to_owned(), None);
    if !crate::runtime::autoresearch::cli::archive_covers(c, due.session).unwrap_or(false) {
        return Ok(Outcome::Wait("waiting_for_tape"));
    }
    let entry = due
        .library
        .swing_entry(version)?
        .ok_or("strategy_not_found")?;
    let basis = super::cash::previous_trading_day(c, due.session);
    let plan = match crate::runtime::swing::generate_plan_from_archive(
        c,
        &entry,
        due.session,
        basis,
        &BTreeMap::new(),
    ) {
        Ok(plan) => plan,
        Err(error) => {
            let code = crate::runtime::failure_code(error.as_ref());
            if transient(&code) {
                return Ok(Outcome::Wait("scoreboard_data_unavailable"));
            }
            // Only the strategy's own failure counts against it, and the log
            // names it; any other error leaves the session ungraded.
            let row = match error.downcast_ref::<nivra_luau::luau::LuauError>() {
                Some(failure) if failure.code.is_strategy_fault() => {
                    due.note_failure(version, None, failure.code.as_str());
                    ScoreboardRow {
                        inconclusive: None,
                        calls: 1,
                        failures: 1,
                        ..due.inconclusive(&key, SLEEVE, failure.code.as_str())
                    }
                }
                _ => due.inconclusive(&key, SLEEVE, &code),
            };
            store.record_score(&row)?;
            return Ok(Outcome::Scored("scoreboard_swing"));
        }
    };
    // The book the version held after the basis session, when the scoreboard
    // ran it then; otherwise its replay book.
    let kept: Option<ShadowBook> = store
        .swing_shadow(version)?
        .filter(|shadow| shadow.session == basis)
        .and_then(|shadow| serde_json::from_slice(&shadow.state).ok());
    let symbols: Vec<String> = plan
        .orders
        .iter()
        .map(|o| o.symbol.clone())
        .chain(plan.replay_holdings.keys().cloned())
        .chain(kept.iter().flat_map(|book| book.holdings.keys().cloned()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let bars = if symbols.is_empty() {
        Bars::default()
    } else {
        match session_bars(due, basis, symbols) {
            Ok(bars) => bars,
            Err(error) => {
                let code = crate::runtime::failure_code(error.as_ref());
                if transient(&code) {
                    return Ok(Outcome::Wait("scoreboard_data_unavailable"));
                }
                store.record_score(&due.inconclusive(&key, SLEEVE, &code))?;
                return Ok(Outcome::Scored("scoreboard_swing"));
            }
        }
    };
    let capital = c.sleeves.cash_swing.capital;
    let (holdings, cash_paise) = match kept {
        Some(book) => (book.holdings, book.cash_paise),
        None => (
            plan.replay_holdings.clone(),
            nivra_core::finance::Money::try_from(
                plan.replay_cash.checked_add(plan.replay_unsettled)?,
            )
            .ok()
            .and_then(|money| money.to_paise())
            .ok_or("swing_dry_run_invalid")?,
        ),
    };
    let costs = c.paper_costs.as_ref().ok_or("paper_costs_required")?;
    let result = simulate_swing_open(&SwingOpenRun {
        orders: &plan.orders,
        holdings: &holdings,
        cash_paise,
        basis_close: &bars.basis_close,
        bars: &bars.session,
        costs,
        sale_credit_bps: c.sleeves.cash_swing.sale_credit_bps,
        max_shortfall_bps: c.sleeves.cash_swing.max_shortfall_bps,
    })
    .map_err(|_| "swing_dry_run_invalid")?;
    let net = result.net_paise();
    store.record_score(&ScoreboardRow {
        version: version.to_owned(),
        sleeve: SLEEVE,
        slot: None,
        session: due.session,
        evidence: Evidence::SwingDryRun,
        net_pnl: Amount::from_paise(net),
        trades: result.fills,
        drawdown_bps: bps_of(Amount::from_paise((-net).max(0)), capital),
        actions: plan.orders.len() as u64,
        refusals: result.refusals,
        calls: 1,
        failures: 0,
        regime_tags: due.tags.clone(),
        inconclusive: None,
        report_sha256: Some(plan.plan_digest.clone()),
        recorded_at_ms: due.now,
    })?;
    store.save_swing_shadow(
        version,
        &SwingShadow {
            session: due.session,
            state: serde_json::to_vec(&ShadowBook {
                holdings: result.holdings,
                cash_paise: result.cash_paise,
            })?,
        },
        due.now,
    )?;
    Ok(Outcome::Scored("scoreboard_swing"))
}

/// A swing version's simulated book after a session.
#[derive(serde::Serialize, serde::Deserialize)]
struct ShadowBook {
    holdings: BTreeMap<String, u64>,
    cash_paise: i64,
}

/// The official daily bars the dry run reads, in paise.
#[derive(Default)]
pub(super) struct Bars {
    /// Each symbol's close on the basis session.
    pub(super) basis_close: BTreeMap<String, i64>,
    /// Each symbol's `(open, close)` on the shadow session.
    pub(super) session: BTreeMap<String, (i64, i64)>,
}

pub(super) fn session_bars(
    due: &Due<'_>,
    basis: chrono::NaiveDate,
    symbols: Vec<String>,
) -> Result<Bars> {
    let archive = due
        .c
        .market_archive
        .as_ref()
        .ok_or("archive_config_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)?;
    let window = BarWindow {
        unit: BarUnit::Day,
        from: basis,
        to: due.session,
        instruments: Some(symbols),
        price_basis: Default::default(),
    };
    let mut bars = Bars::default();
    read_source_batches(
        &mut db,
        None,
        &window,
        Duration::from_secs(60),
        |at, keys, rows| {
            let day = nivra_core::time::ist_date(at);
            for bar in rows {
                let Some(key) = keys.get(bar.instrument) else {
                    continue;
                };
                if day == due.session {
                    bars.session.insert(key.clone(), (bar.open, bar.close));
                } else if day == basis {
                    bars.basis_close.insert(key.clone(), bar.close);
                }
            }
            Ok(())
        },
    )?;
    Ok(bars)
}
