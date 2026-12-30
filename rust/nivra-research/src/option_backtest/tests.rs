use super::*;
use nivra_core::{quant::OptionKind, sleeve::SizingPolicy};
use nivra_store::market_archive::research_history::{
    HistoryIndexBar, HistoryOptionBar, HistoryOptionContract, ReleaseInfo,
};

const SHA: &str = "ab0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";
const OPEN_MINUTE: i64 = 555;

/// Buy the at-the-money call, sized by the book, when the call's minute
/// starts, `headroom_paise` above its ask, with a fixed stop and target. A
/// positive `units` names the size, which the live planner refuses.
const BUY_AT_THE_MONEY: &str = r#"
function on_observation(obs)
    local p = obs.params
    if nivra.ist_minute(obs.at_ms) ~= p.buy_minute or next(obs.positions) ~= nil then
        return {}
    end
    for _, row in ipairs(obs.options.rows) do
        if row.option == "CE" and row.offset == 0 then
            local ask = obs.quotes[row.instrument_key].ask_paise
            return { {
                instrument_key = row.instrument_key,
                side = "buy",
                units = p.units > 0 and p.units or nil,
                max_price_paise = ask + p.headroom_paise,
                rationale = "test",
                exit_intent = {
                    target_paise = p.target_paise,
                    stop_paise = p.stop_paise,
                    time_ms = obs.at_ms + 3600000,
                },
            } }
        end
    end
    return {}
end
"#;

/// Buy the at-the-money call whenever flat, from `buy_minute` onward.
const BUY_WHEN_FLAT: &str = r#"
function on_observation(obs)
    local p = obs.params
    if nivra.ist_minute(obs.at_ms) < p.buy_minute or next(obs.positions) ~= nil then
        return {}
    end
    for _, row in ipairs(obs.options.rows) do
        if row.option == "CE" and row.offset == 0 then
            local ask = obs.quotes[row.instrument_key].ask_paise
            return { {
                instrument_key = row.instrument_key,
                side = "buy",
                units = p.units > 0 and p.units or nil,
                max_price_paise = ask + p.headroom_paise,
                rationale = "test",
                exit_intent = {
                    target_paise = p.target_paise,
                    stop_paise = p.stop_paise,
                    time_ms = obs.at_ms + 3600000,
                },
            } }
        end
    end
    return {}
end
"#;

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn at(session: NaiveDate, minute: i64) -> i64 {
    session
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
        + minute * 60_000
        - 19_800_000
}

/// Ten minutes of a Nifty session at 25,050 with three strikes. The
/// at-the-money call trades at 100 until the bar after the buy, which opens
/// at `open` and touches both 115 and 85.
fn session(on: &str, open: i64) -> OptionSessionData {
    let session = day(on);
    let contracts: Vec<_> = [2_500_000, 2_505_000, 2_510_000]
        .into_iter()
        .flat_map(|strike_paise| {
            [OptionKind::Call, OptionKind::Put].map(|kind| HistoryOptionContract {
                contract_id: 0,
                strike_paise,
                kind,
            })
        })
        .collect();
    let mut bars = Vec::new();
    let mut index_bars = Vec::new();
    for minute in OPEN_MINUTE..OPEN_MINUTE + 10 {
        let bar_ms = at(session, minute);
        index_bars.push(HistoryIndexBar {
            bar_ms,
            open: 2_505_000,
            high: 2_505_000,
            low: 2_505_000,
            close: 2_505_000,
        });
        for contract in 0..contracts.len() {
            let (open, high, low, close) = match (contract, minute - OPEN_MINUTE) {
                // The at-the-money call fills here, then hits both exits.
                (2, 6) => (open, open, open, open),
                (2, 7) => (10_000, 11_500, 8_500, 10_000),
                _ => (10_000, 10_000, 10_000, 10_000),
            };
            bars.push(HistoryOptionBar {
                contract,
                bar_ms,
                open,
                high,
                low,
                close,
                volume: 7_500,
                oi: Some(1_000),
            });
        }
    }
    OptionSessionData {
        release: ReleaseInfo {
            release_id: 1,
            name: "synthetic_options".into(),
            manifest_sha256: SHA.into(),
            complete: true,
        },
        underlying: "NIFTY".into(),
        session: OptionSessionRef {
            session,
            expiry: day("2026-01-08"),
        },
        lot_size: 75,
        contracts,
        bars,
        index_bars,
    }
}

fn request(capital: i64) -> Request {
    Request {
        release: ReleaseRef::pinned("synthetic_options", SHA),
        underlying: "NIFTY".into(),
        from: day("2026-01-05"),
        to: day("2026-01-06"),
        strategy: Strategy {
            source: BUY_AT_THE_MONEY.into(),
            params: serde_json::json!({
                // The decision at the end of the 09:20 minute; it fills at 09:21.
                "buy_minute": OPEN_MINUTE + 5,
                "units": 0,
                "headroom_paise": 100,
                "target_paise": 11_000,
                "stop_paise": 9_000,
            }),
        },
        settings: Settings {
            policy: Policy {
                fees: serde_json::from_str(include_str!(
                    "../../../../fixtures/paper-costs-zero.json"
                ))
                .unwrap(),
                // A tenth of ₹1,00,000 holds the buy to one lot of 75.
                sizing: SizingPolicy {
                    risk_per_trade_bps: 10_000,
                    max_position_bps: 1_000,
                    max_positions: 1,
                    min_order_rupees: Amount::ZERO,
                },
                capital: Amount::from_integer(capital),
                loss_bps: None,
                session_start_minute: OPEN_MINUTE as u32,
                session_end_minute: 930,
                slot: None,
            },
            spread: Spread::Paise(10),
            spread_model: None,
            budget: ActionBudget {
                startup: Duration::from_secs(2),
                call: Duration::from_millis(250),
            },
            fail_fast_double_spread: None,
        },
    }
}

fn replayed(capital: i64) -> Report {
    let release = PinnedRelease {
        name: "synthetic_options".into(),
        manifest_sha256: SHA.into(),
    };
    // The second session opens the call far above the buy's max price.
    let data = [session("2026-01-05", 10_000), session("2026-01-06", 10_500)];
    replay(
        &request(capital),
        release,
        SessionCounts::default(),
        data.map(Ok),
    )
    .unwrap()
}

#[test]
fn candle_fills_spreads_and_rejections_on_a_synthetic_session() {
    let report = replayed(100_000);
    let reads = std::cell::Cell::new(0);
    let data = std::iter::from_fn(|| {
        assert_eq!(reads.replace(1), 0, "read past cancellation");
        Some(Ok(session("2026-01-05", 10_000)))
    });
    let error = replay_stoppable(
        &request(100_000),
        report.release.clone(),
        SessionCounts::default(),
        data,
        &|| reads.get() == 1,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "decision_preempted");
    let evidence = report_evidence(&report).unwrap();
    assert_eq!(
        evidence.daily,
        vec![
            (day("2026-01-05"), report.normal_spread.net_pnl),
            (day("2026-01-06"), Amount::ZERO)
        ]
    );
    assert_eq!(evidence.active_sessions, 1);
    assert_eq!(
        evidence.scenarios[1].1.net_pnl,
        report.double_spread.net_pnl
    );
    // Zero headroom (max_price == observed ask) must be rejected at signal time
    // under positive slippage_bps even when the next bar opens lower.
    let mut tight = request(100_000);
    tight.strategy.params["headroom_paise"] = serde_json::json!(0);
    let costs: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/rust/paper-costs.fragment.json"
    )))
    .unwrap();
    tight.settings.policy.fees =
        serde_json::from_value(costs["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();
    let tight_report = replay(
        &tight,
        report.release.clone(),
        SessionCounts::default(),
        [Ok(session("2026-01-05", 9_900))],
    )
    .unwrap();
    assert_eq!(tight_report.normal_spread.entries, 0);
    assert_eq!(tight_report.normal_spread.price_limit_rejections, 1);

    let history = replay(
        &request(100_000),
        report.release.clone(),
        SessionCounts::default(),
        [Ok(session("2025-12-31", 10_000))],
    )
    .unwrap();
    let combined = super::evidence::combine(vec![report.clone(), history]).unwrap();
    assert_eq!(combined.evidence.daily[0].0, day("2025-12-31"));
    assert_eq!(combined.evidence.scenarios.len(), 4);
    assert_eq!(combined.evidence.trades, 2);
    assert_eq!(combined.evidence.folds.len(), 2);
    assert!(combined.blocks.iter().all(|b| !b.acceptance.passed));
    assert!(report.research_only);
    assert_eq!(report.release.manifest_sha256, SHA);
    assert_eq!((report.sessions.run, report.sessions.skipped), (2, 0));
    assert_eq!(report.fill_model.double_spread, Spread::Paise(20));
    // The quote a strategy sees is the close with the spread each side; the
    // buy fills at the next bar's open plus the spread; the bar that touches
    // both the target and the stop exits at the stop, less the spread.
    for (metrics, spread, entry, exit) in [
        (&report.normal_spread, Spread::Paise(10), 10_010, 8_990),
        (&report.double_spread, Spread::Paise(20), 10_020, 8_980),
    ] {
        assert_eq!(metrics.spread, spread);
        assert_eq!(
            (metrics.buy_signals, metrics.entries, metrics.trades),
            (2, 1, 1)
        );
        assert_eq!(metrics.ambiguous_bars, 1);
        assert_eq!(metrics.exits, BTreeMap::from([("stop", 1)]));
        assert_eq!(metrics.price_limit_rejections, 1);
        assert_eq!(metrics.affordability_rejections, 0);
        let trade = &metrics.trade_log[0];
        assert_eq!((trade.units, trade.lot_size), (75, 75));
        assert_eq!((trade.entry_paise, trade.exit_paise), (entry, exit));
        assert_eq!(trade.entry_ms, at(day("2026-01-05"), OPEN_MINUTE + 6));
        let loss = Amount::from_paise((exit - entry) * 75);
        assert_eq!(metrics.net_pnl, loss);
        assert_eq!(
            metrics.ending_cash,
            Amount::from_integer(100_000).checked_add(loss).unwrap()
        );
    }
    // One lot of the 100-rupee call needs 7,507.50; 7,000 cannot pay for it.
    let poor = replayed(7_000);
    for metrics in [&poor.normal_spread, &poor.double_spread] {
        assert_eq!(metrics.trades, 0);
        assert_eq!(metrics.affordability_rejections, 2);
        assert_eq!(
            metrics.entry_rejections,
            BTreeMap::from([("sleeve_cash_insufficient".to_owned(), 2)])
        );
        assert!(metrics.unaffordable_observations > 0);
        assert_eq!(metrics.ending_cash, Amount::from_integer(7_000));
    }

    // A strategy never sizes its own buy: the live planner refuses one that
    // names units, so the backtest counts it as the strategy's failure.
    let mut sized = request(100_000);
    sized.strategy.params["units"] = serde_json::json!(75);
    let data = [session("2026-01-05", 10_000), session("2026-01-06", 10_500)];
    let sized = replay(
        &sized,
        report.release.clone(),
        SessionCounts::default(),
        data.map(Ok),
    )
    .unwrap();
    assert_eq!(sized.normal_spread.entries, 0);
    assert_eq!(
        sized.normal_spread.strategy_failures,
        BTreeMap::from([("action_strategy_buy_units".to_owned(), 2)])
    );

    // Each session runs only its nearest strictly-future expiry (`expiry > session`),
    // skipping same-day expiry rows that `PaperMandate::admit_option` refuses.
    let same_day = OptionSessionRef {
        session: day("2026-01-05"),
        expiry: day("2026-01-05"),
    };
    let near = OptionSessionRef {
        session: day("2026-01-05"),
        expiry: day("2026-01-08"),
    };
    let far = OptionSessionRef {
        expiry: day("2026-01-15"),
        ..near
    };
    assert_eq!(nearest_expiries(&[same_day, far, near]), (vec![near], 2));

    // Flat runs omit spread_model provenance fields from JSON.
    let encoded = serde_json::to_value(&report).unwrap();
    assert_eq!(encoded["fill_model"]["spread_source"], "flat");
    assert!(encoded.get("spread_model_version").is_none());
    assert!(encoded.get("spread_model_sessions").is_none());
    assert!(encoded.get("spread_model_caveat").is_none());

    // A read that fails after a session ends the replay with the read's code.
    let data: [Result<OptionSessionData>; 2] = [
        Ok(session("2026-01-05", 10_000)),
        Err("research_history_release_mismatch".into()),
    ];
    let failed = replay(
        &request(100_000),
        report.release.clone(),
        SessionCounts::default(),
        data,
    );
    assert_eq!(
        failed.unwrap_err().to_string(),
        "research_history_release_mismatch"
    );
}

#[test]
fn recorded_spread_model_prices_1x_and_2x_and_emits_report_provenance() {
    use nivra_core::spread::{OptionQuoteSample, SPREAD_MODEL_VERSION, SpreadModel, SpreadScale};

    let recorded_session = day("2026-11-25");
    // ATM High-premium (~₹100), 3 DTE: 100 bps full spread -> 50 bps half at 1x, 100 bps half at 2x.
    // ATM Mid-premium (~₹90), 3 DTE: 200 bps full spread -> 100 bps half at 1x, 200 bps half at 2x.
    let model = SpreadModel::estimate(
        &[],
        &[
            OptionQuoteSample {
                session: recorded_session,
                strike_offset: 0,
                dte: 3,
                bid_paise: 9_950,
                ask_paise: 10_050,
            },
            OptionQuoteSample {
                session: recorded_session,
                strike_offset: 0,
                dte: 3,
                bid_paise: 8_910,
                ask_paise: 9_090,
            },
        ],
    );
    let mut req = request(100_000);
    req.settings.spread_model = Some(model.clone());
    let release = PinnedRelease {
        name: "synthetic_options".into(),
        manifest_sha256: SHA.into(),
    };
    let report = replay(
        &req,
        release,
        SessionCounts::default(),
        [Ok(session("2026-01-05", 10_000))],
    )
    .unwrap();

    assert_eq!(report.fill_model.spread_source, "recorded_spread_model");
    assert_eq!(report.spread_model_version, Some(SPREAD_MODEL_VERSION));
    assert_eq!(report.spread_model_sessions, Some(vec![recorded_session]));
    assert!(
        report
            .spread_model_caveat
            .as_deref()
            .is_some_and(|c| c.contains("few volatile days"))
    );

    // 1x: entry at 10,000 + 50 bps = 10,050; stop at 9,000 - 100 bps = 8,910.
    // 2x: entry at 10,000 + 100 bps = 10,100; stop at 9,000 - 200 bps = 8,820.
    assert_eq!(report.normal_spread.spread_scale, Some(SpreadScale::Normal));
    assert_eq!(report.double_spread.spread_scale, Some(SpreadScale::Double));
    let normal_trade = &report.normal_spread.trade_log[0];
    let double_trade = &report.double_spread.trade_log[0];
    assert_eq!(
        (normal_trade.entry_paise, normal_trade.exit_paise),
        (10_050, 8_910)
    );
    assert_eq!(
        (double_trade.entry_paise, double_trade.exit_paise),
        (10_100, 8_820)
    );
    assert!(report.double_spread.net_pnl < report.normal_spread.net_pnl);
}

/// The shipped options sleeve and NSE_FO cost stack of the example config.
fn shipped_policy() -> Policy {
    let config: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let sleeve: nivra_core::sleeve::SleeveConfig =
        serde_json::from_value(config["sleeves"]["options"].clone()).unwrap();
    Policy {
        fees: serde_json::from_value(config["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap(),
        sizing: sleeve.sizing.clone(),
        capital: sleeve.capital,
        loss_bps: Some(sleeve.loss_bps),
        session_start_minute: 555,
        session_end_minute: 930,
        slot: None,
    }
}

/// Run both shipped option strategies over the first sessions of each loaded
/// option release, twice, and check the report's accounting.
#[test]
#[ignore = "requires loaded releases at NIVRA_RESEARCH_HISTORY_TEST_URL"]
fn shipped_option_strategies_backtest_loaded_releases() {
    let Ok(url) = std::env::var("NIVRA_RESEARCH_HISTORY_TEST_URL") else {
        eprintln!("skipped: NIVRA_RESEARCH_HISTORY_TEST_URL is not set");
        return;
    };
    let mut db = Client::connect(&url, postgres::NoTls).unwrap();
    let strategies = [
        (
            "nifty_option_orb_vwap",
            include_str!("../../../../strategies/nifty_option_orb_vwap.luau"),
            include_str!("../../../../strategies/nifty_option_orb_vwap.params.json"),
        ),
        (
            "nifty_option_momentum_pullback",
            include_str!("../../../../strategies/nifty_option_momentum_pullback.luau"),
            include_str!("../../../../strategies/nifty_option_momentum_pullback.params.json"),
        ),
    ];
    let report_dir = std::env::var_os("NIVRA_OPTION_BACKTEST_REPORT_DIR");
    for (name, from, to) in [
        ("nifty_options_minute_2017", "2017-01-01", "2017-02-28"),
        ("nifty_options_minute", "2024-01-01", "2024-02-29"),
    ] {
        for (strategy, source, params) in strategies {
            let params: serde_json::Value = serde_json::from_str(params).unwrap();
            let request = Request {
                release: ReleaseRef::active(name),
                underlying: "NIFTY".into(),
                from: day(from),
                to: day(to),
                strategy: Strategy {
                    source: source.into(),
                    params: params["params"].clone(),
                },
                settings: Settings {
                    policy: shipped_policy(),
                    spread: Spread::Bps(10),
                    ..request(1).settings
                },
            };
            let report = run(&mut db, &request).unwrap();
            if let Some(dir) = &report_dir {
                // Without the timing and the source digest, so a change to
                // the engine or a strategy's code can be checked for parity.
                let mut value = serde_json::to_value(&report).unwrap();
                value["runtime_ms"] = 0.into();
                value["strategy"]["source_sha256"] = "".into();
                let path = std::path::Path::new(dir).join(format!("{name}-{strategy}.json"));
                std::fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
            }
            let again = run(&mut db, &request).unwrap();
            assert!(report.research_only);
            assert_eq!(report.release.name, name);
            assert_eq!(report.release.manifest_sha256.len(), 64);
            let sessions = &report.sessions;
            assert!(sessions.run > 0);
            assert_eq!(sessions.run + sessions.skipped, sessions.usable_sessions);
            assert_eq!(
                sessions.usable_sessions + sessions.farther_expiries_not_run,
                sessions.usable_session_expiries
            );
            for (metrics, repeat) in [
                (&report.normal_spread, &again.normal_spread),
                (&report.double_spread, &again.double_spread),
            ] {
                assert_eq!(metrics, repeat, "a rerun must match");
                assert!(metrics.strategy_failures.is_empty());
                assert_eq!(metrics.trades, metrics.exits.values().sum::<u64>());
                assert_eq!(metrics.trades, metrics.trade_log.len() as u64);
                assert_eq!(metrics.entries, metrics.trades);
                assert_eq!(
                    metrics.ending_cash,
                    metrics.starting_cash.checked_add(metrics.net_pnl).unwrap()
                );
                assert!(
                    metrics
                        .trade_log
                        .iter()
                        .all(|t| t.units % u64::from(t.lot_size) == 0)
                );
            }
            eprintln!(
                "{name} {}: {} sessions, trades {}/{}, affordability {}/{}, \
                 net {}/{} in {} ms",
                &report.strategy.source_sha256[..8],
                sessions.run,
                report.normal_spread.trades,
                report.double_spread.trades,
                report.normal_spread.affordability_rejections,
                report.double_spread.affordability_rejections,
                report.normal_spread.net_pnl,
                report.double_spread.net_pnl,
                report.runtime_ms
            );
        }
    }
}

#[test]
fn yearly_split_and_worst_drawdown_episode_follow_the_sessions() {
    let release = PinnedRelease {
        name: "synthetic_options".into(),
        manifest_sha256: SHA.into(),
    };
    // A stopped-out trade in each year, then a session the buy cannot fill.
    let data = [
        session("2025-12-31", 10_000),
        session("2026-01-05", 10_000),
        session("2026-01-06", 10_500),
    ];
    let report = replay(
        &request(100_000),
        release,
        SessionCounts::default(),
        data.map(Ok),
    )
    .unwrap();
    let m = &report.normal_spread;
    let years: Vec<_> = m
        .yearly
        .iter()
        .map(|y| (y.year, y.sessions, y.trades, y.wins, y.losses))
        .collect();
    assert_eq!(years, [(2025, 1, 1, 0, 1), (2026, 2, 1, 0, 1)]);
    assert_eq!(m.yearly[0].net_pnl, m.trade_log[0].net_pnl);
    assert_eq!(m.yearly[1].net_pnl, m.trade_log[1].net_pnl);
    assert!(m.yearly[0].net_pnl < Amount::ZERO);
    // Each year's drawdown starts from its own opening equity, so neither
    // year reaches the run's drawdown, which spans both losses.
    assert!(m.yearly.iter().all(|y| y.max_drawdown_bps > 0));
    assert!(
        m.yearly
            .iter()
            .all(|y| y.max_drawdown_bps < m.max_drawdown_bps)
    );
    assert_eq!(
        m.worst_drawdown,
        Some(DrawdownEpisode {
            peak_session: day("2025-12-31"),
            trough_session: day("2026-01-05"),
            drawdown_bps: m.max_drawdown_bps,
        })
    );
    let json = serde_json::to_value(m).unwrap();
    assert_eq!(json["yearly"][1]["year"], 2026);
    assert_eq!(json["worst_drawdown"]["trough_session"], "2026-01-05");

    // Slot window enforcement: entries only in entry_from..entry_until,
    // forced slot_end flatten at flatten_at before the stop fires.
    let mut slotted = request(100_000);
    let slot_window = nivra_core::book::SlotWindow {
        slot: nivra_core::book::SessionSlot::Open,
        entry_from: OPEN_MINUTE as u32 + 5,
        entry_until: OPEN_MINUTE as u32 + 7,
        flatten_at: OPEN_MINUTE as u32 + 8,
    };
    slotted.settings.policy.slot = Some(slot_window);
    // Keep stop/target far so flatten_at triggers slot_end.
    slotted.strategy.params["stop_paise"] = serde_json::json!(1_000);
    slotted.strategy.params["target_paise"] = serde_json::json!(90_000);
    let release = PinnedRelease {
        name: "synthetic_options".into(),
        manifest_sha256: SHA.into(),
    };
    let slot_report = replay(
        &slotted,
        release.clone(),
        SessionCounts::default(),
        [Ok(session("2026-01-05", 10_000))],
    )
    .unwrap();
    assert_eq!(slot_report.slot, Some(slot_window));
    assert_eq!(slot_report.normal_spread.trades, 1);
    assert_eq!(
        slot_report.normal_spread.trade_log[0].exit_reason,
        "slot_end"
    );

    // Buy minute outside entry_from..entry_until produces zero trades.
    let mut outside = slotted;
    outside.settings.policy.slot = Some(nivra_core::book::SlotWindow {
        slot: nivra_core::book::SessionSlot::Midday,
        entry_from: OPEN_MINUTE as u32 + 12,
        entry_until: OPEN_MINUTE as u32 + 15,
        flatten_at: OPEN_MINUTE as u32 + 16,
    });
    let outside_report = replay(
        &outside,
        release,
        SessionCounts::default(),
        [Ok(session("2026-01-05", 10_000))],
    )
    .unwrap();
    assert_eq!(outside_report.normal_spread.trades, 0);
}

#[test]
fn daily_loss_room_caps_size_and_latch_refuses_later_buys() {
    let mut gapped = session("2026-01-05", 10_000);
    let gap_at = at(day("2026-01-05"), OPEN_MINUTE + 7);
    for bar in &mut gapped.bars {
        if bar.contract == 2 && bar.bar_ms == gap_at {
            // The bar gaps through the 90-rupee stop but closes back at 100
            // so a later buy signal is still valid to send.
            bar.open = 7_000;
            bar.high = 10_000;
            bar.low = 6_500;
            bar.close = 10_000;
        }
    }
    let mut capped = request(100_000);
    capped.strategy.source = BUY_WHEN_FLAT.into();
    capped.settings.policy.loss_bps = Some(100);
    capped.settings.policy.sizing.max_position_bps = 10_000;
    let mut uncapped = capped.clone();
    uncapped.settings.policy.loss_bps = None;
    let release = PinnedRelease {
        name: "synthetic_options".into(),
        manifest_sha256: SHA.into(),
    };
    let run = |request: &Request| {
        replay(
            request,
            release.clone(),
            SessionCounts::default(),
            [Ok(gapped.clone())],
        )
        .unwrap()
    };

    // The 100-bps (1,000-rupee) room fits one lot's 832.50-rupee stop loss
    // rather than the position cap's many lots. The gap loses 2,265 rupees,
    // firing the latch; later buy signals are refused with no room left.
    let capped = run(&capped);
    let metrics = &capped.normal_spread;
    assert_eq!((metrics.entries, metrics.trades), (1, 1));
    assert_eq!(metrics.trade_log[0].units, 75);
    assert_eq!(metrics.latched_at_ms, Some(gap_at));
    assert!(
        metrics.strategy_failures.is_empty(),
        "{:?}",
        metrics.strategy_failures
    );
    assert!(
        metrics
            .entry_rejections
            .get("sleeve_loss_room_insufficient")
            .copied()
            .unwrap_or(0)
            > 0
    );
    assert!(metrics.affordability_rejections > 0);

    // Without the sleeve limit the same book sizes far larger and re-enters
    // after the stop instead of staying latched.
    let uncapped = run(&uncapped);
    let metrics = &uncapped.normal_spread;
    assert!(metrics.entries > 1, "{metrics:?}");
    assert!(metrics.trade_log[0].units > 75);
    assert_eq!(metrics.latched_at_ms, None);
    assert!(
        metrics.strategy_failures.is_empty(),
        "{:?}",
        metrics.strategy_failures
    );
}
