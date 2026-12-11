//! Release-mode hot-path benchmark for Nivra v2:
//! - 2,774-stock universe rank (`Scanner::clone`, `discovery::project`, `candidates`, `ranking`)
//! - `paper.sqlite` v2 incremental fill writes (`book_db::save_tx`), 30 s mark checkpoints
//!   (`book_db::checkpoint_marks`), `Portfolio::protect`, and `BookStore::reconcile_full`
//! - 252-session × 50-symbol CNC swing nightly replay (`archive_bars::plan`)
//! - Embedded Luau `ActionVm::on_observation` tick latency
//! - Process peak RSS (`VmHWM`) for AWS `t3.small` memory-budget checks

use super::{Config, Result, book_db, discovery, open_book};
use chrono::NaiveDate;
use nivra_core::{
    book::SleeveId,
    execution::{
        BidLevel, ExitIntent, Instrument, MarketFields, PlanOrder, Quote, Sample, Scanner,
    },
    finance::{Amount, CostStack, Price},
    time::ist_midnight_ms,
};
use nivra_luau::luau::action::{
    ActionBook, ActionBudget, ActionCosts, ActionObservation, ActionQuote, ActionSizing, ActionVm,
};
use nivra_research::archive_bars::plan::{SwingPlanInput, replay_swing_plan_from_batches};
use nivra_store::market_archive::Bar;
use rusqlite::TransactionBehavior;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, Instant},
};

pub(in crate::runtime) fn percentiles_us(mut samples: Vec<u128>) -> Value {
    samples.sort_unstable();
    let pick = |pct: usize| -> u128 {
        if samples.is_empty() {
            return 0;
        }
        let idx = ((samples.len() - 1) * pct) / 100;
        samples[idx]
    };
    let mean = if samples.is_empty() {
        0
    } else {
        samples.iter().sum::<u128>() / samples.len() as u128
    };
    json!({
        "samples": samples.len(),
        "mean_us": mean,
        "p50_us": pick(50),
        "p95_us": pick(95),
        "p99_us": pick(99),
        "max_us": samples.last().copied().unwrap_or(0),
    })
}

fn proc_memory_kb() -> Value {
    let text = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut vm_hwm_kb = None;
    let mut vm_rss_kb = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            vm_hwm_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            vm_rss_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        }
    }
    json!({
        "vm_hwm_mb": vm_hwm_kb.map(|k| (k as f64 / 1024.0 * 10.0).round() / 10.0),
        "vm_rss_mb": vm_rss_kb.map(|k| (k as f64 / 1024.0 * 10.0).round() / 10.0),
    })
}

/// The 2,774-name cash universe with one scanner sample each, observed at `now`.
fn universe_fixture(now: i64) -> Result<(Vec<Instrument>, Scanner)> {
    let tick = Price::parse("0.05")?;
    let mut instruments = Vec::with_capacity(2_774);
    let mut scan = Scanner::default();
    for i in 0..2_774_usize {
        let key = format!("NSE_EQ|INE{:09}", i + 1);
        let symbol = format!("SYM{i:04}");
        instruments.push(Instrument {
            key: key.clone(),
            symbol,
            series: "EQ".into(),
            tick,
            etf: false,
        });
        let base = 100 + (i % 900) as i64;
        let current_paise = base * 100 + ((i * 37) % 500) as i64;
        let last = Price::parse(&format!(
            "{}.{:02}",
            current_paise / 100,
            current_paise % 100
        ))?;
        let history = (0..20)
            .map(|step| {
                let p = base * 100 + ((step as i64 * ((i % 25) as i64)) / 2);
                Price::parse(&format!("{}.{:02}", p / 100, p % 100)).unwrap()
            })
            .collect();
        let fields = MarketFields {
            session_vwap: None,
            best_bid: None,
            best_bid_qty: None,
            best_ask: None,
            best_ask_qty: None,
            total_buy_quantity: None,
            total_sell_quantity: None,
            lower_circuit_limit: Amount::from_integer((base * 8) / 10),
            upper_circuit_limit: Amount::from_integer((base * 12) / 10),
            volume: 1_000_000,
        };
        scan.samples.insert(
            key,
            Sample {
                seen: now - 100,
                last: now - 100,
                source: Some(now - 150),
                scan_activity: Some(now - 100),
                fresh_for_ms: Some(15_000),
                history,
                current: Some(last),
                price_kind: Some("ltp".into()),
                reason: "eligible_no_signal".into(),
                diagnostic: None,
                market_fields: Some(fields),
                market_fields_receipt: Some(now - 500),
                metadata_preloaded: true,
                executable: None,
                ..Sample::default()
            },
        );
    }
    Ok((instruments, scan))
}

fn bench_universe_rank() -> Result<Value> {
    let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let now = ist_midnight_ms(day) + 10 * 3_600_000;
    let (instruments, scan) = universe_fixture(now)?;
    let settings: discovery::Settings =
        serde_json::from_value(json!({"max_scan_age_ms": 60_000, "max_prospects": 25}))?;
    let mut clone_us = Vec::with_capacity(20);
    let mut project_us = Vec::with_capacity(20);
    let mut total_us = Vec::with_capacity(20);
    let mut prospects = 0_usize;
    for _ in 0..20 {
        let t0 = Instant::now();
        let snapshot = scan.clone();
        let t1 = Instant::now();
        let proj = discovery::project(&snapshot, &instruments, &settings, now);
        let ranking = crate::runtime::agent::service::ranking(&proj);
        let cands = discovery::candidates(&proj);
        let t2 = Instant::now();
        prospects = cands.len().max(ranking.len());
        clone_us.push(t1.duration_since(t0).as_micros());
        project_us.push(t2.duration_since(t1).as_micros());
        total_us.push(t2.duration_since(t0).as_micros());
    }
    Ok(json!({
        "instruments": instruments.len(),
        "prospects": prospects,
        "scanner_clone": percentiles_us(clone_us),
        "project_and_rank": percentiles_us(project_us),
        "total": percentiles_us(total_us),
    }))
}

/// The example paper config on a temporary directory, with room for the
/// bench's round trips.
fn bench_config(dir: &Path, day: NaiveDate) -> Result<Config> {
    let mut raw: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/paper-current.example.json"
    ))?;
    raw["session"] = json!(day.to_string());
    raw["previous_session"] = json!(day.pred_opt().unwrap().to_string());
    raw["read_journal_device"] = json!(0);
    raw["read_journal_inode"] = json!(0);
    raw["directory"] = json!(dir);
    raw["market_archive"] = Value::Null;
    let costs_doc: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/paper-costs.fragment.json"
    ))?;
    raw["paper_costs"] = costs_doc["paper_costs"].clone();
    raw["sleeves"]["cash_intraday"]["capital"] = json!("500000");
    raw["sleeves"]["cash_intraday"]["sizing"]["max_positions"] = json!(10);
    raw["sleeves"]["cash_swing"]["capital"] = json!("500000");
    raw["sleeves"]["options"]["capital"] = json!("500000");
    raw["planner"]["risk"]["buys"]["actions"] = json!(500);
    raw["planner"]["risk"]["revisions"]["actions"] = json!(500);
    let mut c: Config = serde_json::from_value(raw)?;
    c.session = day;
    Ok(c)
}

fn bench_book_v2() -> Result<Value> {
    let dir = tempfile::tempdir()?;
    let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let open_ms = ist_midnight_ms(day) + 9 * 3_600_000 + 20 * 60_000;
    let c = bench_config(dir.path(), day)?;
    let mut db = open_book(&c)?;
    let binding = crate::runtime::book_binding(&c)?;
    let mut p = crate::runtime::wide::load_wide(&mut db, &c)?;
    let tick = Price::parse("0.05")?;
    let instruments: Vec<Instrument> = (0..5)
        .map(|i| Instrument {
            key: format!("NSE_EQ|BENCH{i}"),
            symbol: format!("BENCH{i}"),
            series: "EQ".into(),
            tick,
            etf: false,
        })
        .collect();
    let quote_at = |at: i64, bid: &str, ask: &str| Quote {
        bid: Price::parse(bid).unwrap(),
        ask: Price::parse(ask).unwrap(),
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units: 500,
        source: at,
        receipt: at,
    };

    let mut fill_exec_us = Vec::with_capacity(100);
    let mut save_tx_us = Vec::with_capacity(100);
    let mut protect_us = Vec::with_capacity(100);
    let mut mark_ckpt_us = Vec::with_capacity(100);

    // Seed 5 open positions for realistic protection and mark-checkpoint load.
    for (idx, inst) in instruments.iter().enumerate() {
        let at = open_ms + idx as i64 * 100;
        let q = quote_at(at, "499.95", "500.00");
        p.execute_plan(
            at,
            inst,
            &q,
            PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: Price::parse("501.00")?,
                exit: ExitIntent {
                    stop: Some(Price::parse("480.00")?),
                    target: Some(Price::parse("540.00")?),
                    time: None,
                },
                decision: "seed",
            },
        )?
        .map_err(|r| r.code())?;
    }
    {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        book_db::save_tx(&tx, &binding, &c, &p, open_ms + 500)?;
        tx.commit()?;
    }

    // 50 buy+sell round trips = 100 fills, measuring execute_plan, save_tx, protect, checkpoint_marks.
    let trade_inst = Instrument {
        key: "NSE_EQ|BENCH_RT".into(),
        symbol: "BENCH_RT".into(),
        series: "EQ".into(),
        tick,
        etf: false,
    };
    for i in 0..50_i64 {
        let at_buy = open_ms + 1_000 + i * 2_000;
        let mut seed_quotes = BTreeMap::new();
        for inst in &instruments {
            seed_quotes.insert(inst.key.clone(), quote_at(at_buy, "501.00", "501.05"));
        }
        p.protect(at_buy, &seed_quotes)?;
        let qb = quote_at(at_buy, "199.95", "200.00");
        let t0 = Instant::now();
        p.execute_plan(
            at_buy,
            &trade_inst,
            &qb,
            PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 5,
                max_price: Price::parse("201.00")?,
                exit: ExitIntent {
                    stop: Some(Price::parse("190.00")?),
                    target: Some(Price::parse("220.00")?),
                    time: None,
                },
                decision: "rt-buy",
            },
        )?
        .map_err(|r| r.code())?;
        let t1 = Instant::now();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        book_db::save_tx(&tx, &binding, &c, &p, at_buy)?;
        tx.commit()?;
        let t2 = Instant::now();
        fill_exec_us.push(t1.duration_since(t0).as_micros());
        save_tx_us.push(t2.duration_since(t1).as_micros());

        // Protection pass across all 6 held positions (no exit triggered).
        let mut quotes = BTreeMap::new();
        for inst in &instruments {
            quotes.insert(inst.key.clone(), quote_at(at_buy + 500, "501.00", "501.05"));
        }
        quotes.insert(
            trade_inst.key.clone(),
            quote_at(at_buy + 500, "200.50", "200.55"),
        );
        let tp0 = Instant::now();
        p.protect(at_buy + 500, &quotes)?;
        let tp1 = Instant::now();
        protect_us.push(tp1.duration_since(tp0).as_micros());

        let tm0 = Instant::now();
        book_db::checkpoint_marks(&mut db, &p)?;
        let tm1 = Instant::now();
        mark_ckpt_us.push(tm1.duration_since(tm0).as_micros());

        let at_sell = at_buy + 1_000;
        let qs = quote_at(at_sell, "200.10", "200.15");
        let ts0 = Instant::now();
        p.execute_plan(
            at_sell,
            &trade_inst,
            &qs,
            PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: false,
                units: 5,
                max_price: Price::parse("199.00")?,
                exit: ExitIntent::default(),
                decision: "rt-sell",
            },
        )?
        .map_err(|r| r.code())?;
        let ts1 = Instant::now();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        book_db::save_tx(&tx, &binding, &c, &p, at_sell)?;
        tx.commit()?;
        let ts2 = Instant::now();
        fill_exec_us.push(ts1.duration_since(ts0).as_micros());
        save_tx_us.push(ts2.duration_since(ts1).as_micros());
    }

    let tr0 = Instant::now();
    book_db::reconcile(&db)?;
    let reconcile_us = tr0.elapsed().as_micros();
    let db_bytes = fs::metadata(dir.path().join("paper.sqlite"))?.len();

    Ok(json!({
        "fills_total": p.fills.len(),
        "open_positions": p.positions.len(),
        "db_bytes": db_bytes,
        "execute_plan": percentiles_us(fill_exec_us),
        "save_tx_sqlite_fsync": percentiles_us(save_tx_us),
        "protect_6_lots": percentiles_us(protect_us),
        "checkpoint_marks_sqlite_fsync": percentiles_us(mark_ckpt_us),
        "reconcile_full_us": reconcile_us,
    }))
}

fn bench_swing_replay() -> Result<Value> {
    let costs_doc: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/paper-costs.fragment.json"
    ))?;
    let costs: CostStack = serde_json::from_value(costs_doc["paper_costs"].clone())?;
    let keys: Vec<String> = (0..50).map(|i| format!("NSE_EQ|SWING{i:03}")).collect();
    let mut batches = Vec::with_capacity(252);
    let mut day = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
    let mut basis = day;
    for d in 0..252_i64 {
        let at = ist_midnight_ms(day) + 9 * 3_600_000 + 15 * 60_000;
        let bars: Vec<Bar> = (0..50)
            .map(|i| {
                let base = 50_000 + (i as i64) * 1_000 + ((d * ((i % 7) as i64 + 1)) % 3_000);
                Bar::parse(i, base, base + 400, base - 300, base + 150, 100_000).unwrap()
            })
            .collect();
        batches.push((at, bars));
        basis = day;
        day = day.succ_opt().unwrap();
    }
    let source = r#"
function on_bars(at_ms, split, bars, execution, params, state)
    state.day = (state.day or 0) + 1
    state.held = state.held or {}
    local out = {}
    if #bars >= 5 then
        local pick = bars[(state.day % 5) + 1].id
        for id, _ in pairs(state.held) do
            if id ~= pick then
                table.insert(out, { id = id, units = 0 })
                state.held[id] = nil
            end
        end
        if not state.held[pick] then
            table.insert(out, { id = pick, units = 10 })
            state.held[pick] = 10
        end
    end
    return out
end
"#;
    let params = json!({});
    let live = BTreeMap::new();
    let input = SwingPlanInput {
        plan_date: basis.succ_opt().unwrap(),
        anchor_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
        basis_date: basis,
        strategy_id: "bench-swing-v1",
        source,
        params: &params,
        capital: Amount::from_integer(150_000),
        costs: &costs,
        sale_credit_bps: 8_000,
        wall_ms: 30_000,
        live_holdings: &live,
    };
    let t0 = Instant::now();
    let plan = replay_swing_plan_from_batches(&input, &keys, &batches)?;
    let elapsed_ms = t0.elapsed().as_millis();
    let total_bars = 252_u128 * 50;
    let bars_per_sec = (total_bars * 1_000)
        .checked_div(elapsed_ms)
        .unwrap_or(total_bars * 1_000);
    Ok(json!({
        "sessions": 252,
        "instruments": 50,
        "total_bars": total_bars,
        "elapsed_ms": elapsed_ms,
        "bars_per_sec": bars_per_sec,
        "plan_orders": plan.orders.len(),
    }))
}

fn bench_luau_action_vm() -> Result<Value> {
    let source = r#"
function on_observation(obs)
    local best_key = nil
    local best_spread = 1e9
    for k, q in pairs(obs.quotes) do
        if q.ask_paise and q.bid_paise then
            local spread = q.ask_paise - q.bid_paise
            if spread < best_spread and q.ask_paise > 0 then
                best_spread = spread
                best_key = k
            end
        end
    end
    return {}
end
"#;
    let mut vm = ActionVm::load(
        source,
        "{}",
        ActionBudget {
            startup: Duration::from_millis(200),
            call: Duration::from_millis(50),
        },
    )?;
    let keys: Vec<String> = (0..12).map(|i| format!("NSE_FO|NIFTY_{i}")).collect();
    let quotes: Vec<(&str, ActionQuote)> = keys
        .iter()
        .enumerate()
        .map(|(i, key)| {
            (
                key.as_str(),
                ActionQuote {
                    bid_paise: Some(12_000 + i as i64 * 100),
                    ask_paise: Some(12_025 + i as i64 * 100),
                    last_paise: Some(12_010 + i as i64 * 100),
                    bid_units: 650,
                    ask_units: 650,
                    at_ms: 1_765_340_000_010,
                },
            )
        })
        .collect();
    let obs = ActionObservation {
        at_ms: 1_765_340_000_020,
        prospects: Vec::new(),
        quotes,
        positions: Vec::new(),
        instruments: Vec::new(),
        book: ActionBook {
            sleeve: SleeveId::Options,
            equity_paise: 3_000_000,
            cash_paise: 3_000_000,
            open_positions: 0,
            max_positions: 2,
            realised_today_paise: 0,
            drawdown_bps: 0,
        },
        options: None,
        sizing: ActionSizing {
            risk_per_trade_bps: 200,
            max_position_bps: 2500,
            max_positions: 2,
        },
        costs: ActionCosts::default(),
    };
    let mut call_us = Vec::with_capacity(500);
    for _ in 0..500 {
        let t0 = Instant::now();
        let _ = vm.on_observation(&obs)?;
        call_us.push(t0.elapsed().as_micros());
    }
    Ok(json!({
        "quotes_per_obs": 12,
        "on_observation": percentiles_us(call_us),
    }))
}

/// The controller's own dashboard publish and scanner checkpoint, on a book
/// with 6 open lots and 105 fills and the full 2,774-name scanner.
fn bench_controller() -> Result<Value> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let now = super::millis();
    let day = super::local(now).date_naive();
    let sessions = dir.path().join("sessions");
    let mut c = bench_config(&sessions.join(day.to_string()), day)?;
    c.sessions_root = Some(sessions);
    c.dashboard_token_file = dir.path().join("dashboard-token");
    fs::write(&c.dashboard_token_file, "b".repeat(48))?;
    fs::set_permissions(&c.dashboard_token_file, fs::Permissions::from_mode(0o600))?;
    c.token_file = dir.path().join("not-read");
    c.read_journal = dir.path().join("not-read-journal");
    // An unreachable archive: the controller starts degraded and the restart
    // hydration reports it unavailable, as with an archive outage.
    c.market_archive = Some(serde_json::from_value(json!({
        "url": "postgresql://nivra@127.0.0.1:9/nivra",
        "password_file": dir.path().join("not-read-archive"),
    }))?);
    let mut planner = serde_json::to_value(c.planner()?.ok_or("bench_planner_required")?)?;
    let mut discovery: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/scanner-discovery.fragment.json"
    ))?;
    discovery["max_scan_age_ms"] = json!(60_000);
    discovery["max_prospects"] = json!(25);
    planner["discovery"] = discovery;
    // The pi lanes capture this evidence for every turn they start.
    let evidence: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/decision-evidence.fragment.json"
    ))?;
    planner["decision_evidence"] = evidence["decision_evidence"].clone();
    c.planner = Some(serde_json::from_value(planner)?);
    let (instruments, mut scan) = universe_fixture(now)?;
    // A session's scanner also carries the feed's full market fields, the
    // REST regime references, prepared volume and a depth touch per name.
    for sample in scan.samples.values_mut() {
        let price = sample.current.ok_or("bench_price_missing")?;
        if let Some(fields) = sample.market_fields.as_mut() {
            fields.session_vwap = Some(price);
            fields.best_bid = Some(price);
            fields.best_bid_qty = Some(1_200);
            fields.best_ask = Some(price);
            fields.best_ask_qty = Some(900);
            fields.total_buy_quantity = Some(250_000);
            fields.total_sell_quantity = Some(310_000);
        }
        sample.regime_references = Some((now - 60_000, price, price));
        sample.avg_daily_volume = Some(1_250_000.5);
        sample.avg_daily_volume_sessions = Some(20);
        sample.executable = Some(Quote {
            bid: price,
            ask: price,
            bid_units: 1_200,
            deeper_bids: vec![BidLevel { price, units: 800 }; 4],
            ask_units: 900,
            source: now - 400,
            receipt: now - 350,
        });
    }
    let seed = super::wide::controller::bench::Seed {
        instruments: instruments.clone(),
        scan,
    };
    // Book times sit inside the session's MIS entry window whatever the clock.
    let open_ms = ist_midnight_ms(day) + 9 * 3_600_000 + 20 * 60_000;
    super::wide::controller::bench::controller_passes(&c, seed, |p| {
        let quote = |at: i64, bid: &str, ask: &str| -> Result<Quote> {
            Ok(Quote {
                bid: Price::parse(bid)?,
                ask: Price::parse(ask)?,
                bid_units: 500,
                deeper_bids: Vec::new(),
                ask_units: 500,
                source: at,
                receipt: at,
            })
        };
        let order = |buy: bool, units: u64, max: &str| -> Result<PlanOrder<'static>> {
            Ok(PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy,
                units,
                max_price: Price::parse(max)?,
                exit: ExitIntent {
                    stop: buy.then(|| Price::parse("100.00")).transpose()?,
                    target: buy.then(|| Price::parse("900.00")).transpose()?,
                    time: None,
                },
                decision: "bench",
            })
        };
        for (i, instrument) in instruments.iter().take(5).enumerate() {
            let at = open_ms + i as i64 * 100;
            p.execute_plan(
                at,
                instrument,
                &quote(at, "499.95", "500.00")?,
                order(true, 10, "501.00")?,
            )?
            .map_err(|r| r.code())?;
        }
        let traded = &instruments[5];
        for i in 0..50_i64 {
            let at = open_ms + 1_000 + i * 2_000;
            // A buy needs every held mark inside the executable bound.
            let marks = instruments
                .iter()
                .take(5)
                .map(|held| Ok((held.key.clone(), quote(at, "501.00", "501.05")?)))
                .collect::<Result<BTreeMap<_, _>>>()?;
            p.protect(at, &marks)?;
            p.execute_plan(
                at,
                traded,
                &quote(at, "199.95", "200.00")?,
                order(true, 5, "201.00")?,
            )?
            .map_err(|r| r.code())?;
            let at = at + 1_000;
            p.execute_plan(
                at,
                traded,
                &quote(at, "200.10", "200.15")?,
                order(false, 5, "199.00")?,
            )?
            .map_err(|r| r.code())?;
        }
        Ok(())
    })
}

pub fn run() -> Result<Value> {
    let universe = bench_universe_rank()?;
    let book_v2 = bench_book_v2()?;
    let swing_replay = bench_swing_replay()?;
    let luau_action = bench_luau_action_vm()?;
    let memory = proc_memory_kb();
    let controller = bench_controller()?;
    Ok(json!({
        "universe_rank_2774": universe,
        "book_v2_hot_path": book_v2,
        "swing_plan_replay_252d": swing_replay,
        "luau_action_vm": luau_action,
        "memory": memory,
        "controller_2774": controller,
    }))
}
