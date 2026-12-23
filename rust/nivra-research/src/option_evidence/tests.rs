use super::*;
use nivra_core::{
    book::SessionSlot,
    market::{InstrumentKind, OptionContract},
    qualification::QualificationPolicy,
    time::ExchangeDate,
};
use nivra_store::market_archive::options::{
    ContractMaster, OptionObservation, OptionPoll, OptionSpot, OptionTape, TapePoll,
};

/// Buy the at-the-money call, sized by the book, whenever nothing is held,
/// with the stop at `stop_paise` or ₹5 below the ask, whichever is lower.
const BUY_AT_THE_MONEY: &str = r#"
function on_observation(obs)
    local p = obs.params
    if p.fail then
        error("strategy bug")
    end
    if next(obs.positions) ~= nil then
        return {}
    end
    for _, row in ipairs(obs.options.rows) do
        if row.option == "CE" and row.offset == 0 then
            local ask = obs.quotes[row.instrument_key].ask_paise
            return { {
                instrument_key = row.instrument_key,
                side = "buy",
                units = p.units > 0 and p.units or nil,
                conviction = p.conviction > 0 and p.conviction or nil,
                max_price_paise = ask + p.over,
                rationale = "test",
                exit_intent = { stop_paise = math.min(p.stop_paise, ask - 500) },
            } }
        end
    end
    return {}
end
"#;

const ATM_CALL: &str = "NSE_FO|NIFTY24500CE";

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

fn price(text: &str) -> Price {
    Price::parse(text).unwrap()
}

/// One poll a minute from 09:58 to 10:20 IST with Nifty at 24,510 and three
/// strikes expiring on `expiry`. The at-the-money call quotes 100.00/100.50
/// except where `call` says otherwise; every other contract quotes 50/50.50.
fn tape(
    session: &str,
    expiry: &str,
    call: impl Fn(i64) -> (&'static str, &'static str),
) -> OptionTape {
    let session = day(session);
    let expiry = ExchangeDate::parse(expiry).unwrap();
    let spot = |ms| OptionSpot {
        key: "NSE_INDEX|Nifty 50".into(),
        price: price("24510"),
        source_ms: ms,
        receipt_ms: ms,
    };
    let contracts: Vec<OptionContract> = ["24450", "24500", "24550"]
        .into_iter()
        .flat_map(|strike| {
            [(InstrumentKind::Call, "CE"), (InstrumentKind::Put, "PE")].map(|(option, kind)| {
                OptionContract {
                    key: format!("NSE_FO|NIFTY{strike}{kind}"),
                    symbol: format!("NIFTY {strike} {kind}"),
                    underlying_key: "NSE_INDEX|Nifty 50".into(),
                    underlying_symbol: "NIFTY".into(),
                    expiry,
                    strike: price(strike),
                    option,
                    lot_size: 65,
                    tick: price("0.05"),
                    freeze_quantity: Some(1800),
                    weekly: true,
                }
            })
        })
        .collect();
    let polls = (598..=620)
        .map(|minute| {
            let ms = at(session, minute);
            let rows = contracts
                .iter()
                .map(|contract| {
                    let (bid, ask) = if contract.key == ATM_CALL {
                        call(minute)
                    } else {
                        ("50", "50.5")
                    };
                    OptionObservation {
                        instrument_key: contract.key.clone(),
                        source_ms: Some(ms),
                        bid: None,
                        ask: None,
                        ltp: None,
                        oi: Some(1_000),
                        quote: Some(Quote {
                            bid: price(bid),
                            ask: price(ask),
                            bid_units: 650,
                            deeper_bids: Vec::new(),
                            ask_units: 650,
                            source: ms,
                            receipt: ms,
                        }),
                        gap: None,
                    }
                })
                .collect();
            TapePoll {
                at_ms: ms,
                held: false,
                poll: OptionPoll {
                    requested_ms: ms,
                    spot: Some(spot(ms)),
                    rows,
                },
            }
        })
        .collect();
    OptionTape {
        session,
        master: Some(ContractMaster {
            contracts,
            spot: spot(at(session, 555)),
            contract_sha256: "c".repeat(64),
            bod_sha256: "d".repeat(64),
        }),
        masters: Vec::new(),
        polls,
    }
}

/// The options sleeve with ₹50,000, a 2% daily loss limit (₹1,000), ₹25 a
/// side and 5 bps of slippage, replaying a slot that opens entries at 10:00,
/// closes them at 10:10 and flattens at 10:15.
fn policy() -> Policy {
    Policy {
        fees: serde_json::from_str(include_str!(
            "../../../../fixtures/test-legacy-paper-costs.json"
        ))
        .unwrap(),
        sizing: SizingPolicy {
            risk_per_trade_bps: 10_000,
            max_position_bps: 10_000,
            max_positions: 1,
            min_order_rupees: Amount::ZERO,
        },
        opening: Amount::from_integer(50_000),
        loss_bps: 200,
        session_start_minute: 555,
        slot: SlotWindow {
            slot: SessionSlot::Midday,
            entry_from: 600,
            entry_until: 610,
            flatten_at: 615,
        },
    }
}

fn run(tape: &OptionTape, stop_paise: i64, fail: bool) -> Replay {
    run_with(
        tape,
        serde_json::json!({"stop_paise": stop_paise, "fail": fail, "units": 0, "over": 100,
            "conviction": 0}),
    )
}

fn run_with(tape: &OptionTape, params: serde_json::Value) -> Replay {
    let strategy = Strategy {
        source: BUY_AT_THE_MONEY.into(),
        params,
    };
    let policy = policy();
    replay(
        tape,
        &Request {
            strategy: &strategy,
            policy: &policy,
            budget: ActionBudget {
                startup: std::time::Duration::from_secs(2),
                call: std::time::Duration::from_millis(250),
            },
        },
    )
    .unwrap()
}

#[test]
fn a_shadow_session_fills_on_recorded_quotes_inside_the_loss_room_and_the_latch() {
    // The call's bid gaps from 100 to 80 at 10:04, through the ₹90 stop.
    let tape = tape("2026-12-09", "2026-12-15", |minute| {
        if minute >= 604 {
            ("80", "80.5")
        } else {
            ("100", "100.5")
        }
    });
    let replay = run(&tape, 9_000, false);
    assert_eq!(replay.inconclusive, None);
    // Without the loss room the position cap would buy seven lots; ₹1,000 of
    // room holds the buy to one lot of 65.
    // Bought at 100.50 + 5 bps, up to the tick: 100.60; sold at 80 - 5 bps,
    // down to the tick: 79.95; ₹25 a side: 65 x (79.95 - 100.60) - 50.
    assert_eq!(replay.entries, 1);
    assert_eq!(replay.trades, 1);
    assert_eq!(replay.exits, BTreeMap::from([("stop", 1)]));
    assert_eq!(replay.fees, Amount::from_integer(50));
    assert_eq!(replay.net_pnl, Amount::parse("-1392.25").unwrap());
    // The loss passed the ₹1,000 limit and fired the latch. No loss room is
    // left, so the planner refuses every later buy, in the entry window and
    // after it, before the latch or the slot is asked.
    assert_eq!(replay.latched_at_ms, Some(at(tape.session, 604)));
    assert_eq!(
        replay.refusals,
        BTreeMap::from([("sleeve_loss_room_insufficient".to_owned(), 11)])
    );
    assert!(replay.failures.is_empty());
    assert!(replay.max_drawdown_bps >= 277);
    // The loss room's refusals are capacity, as in live strategy health:
    // they count neither as actions nor as refusals.
    let score = replay.row(&"e".repeat(64), 0);
    assert_eq!(score.slot, Some(SessionSlot::Midday));
    assert_eq!(score.evidence, Evidence::OptionEvidence);
    assert_eq!(
        (score.trades, score.actions, score.refusals, score.failures),
        (1, 1, 0, 0)
    );
    assert!(score.calls > 0);
    assert_eq!(QualificationPolicy::default().clean(&score), Ok(()));
}

#[test]
fn a_held_lot_flattens_at_slot_end_and_sessions_that_cannot_judge_say_why() {
    let flat = |_| ("100", "100.5");
    // A ₹95 stop risks ₹367.25 a lot with fees: the ₹1,000 room takes two.
    let held = run(&tape("2026-12-09", "2026-12-15", flat), 9_500, false);
    assert_eq!(held.exits, BTreeMap::from([("slot_end", 1)]));
    assert_eq!(held.entries, 1);
    // Two lots bought at 100.60 sell at 99.95: 130 x -0.65 - 50.
    assert_eq!(held.net_pnl, Amount::parse("-134.5").unwrap());
    assert_eq!(held.latched_at_ms, None);

    // The live planner refuses a strategy that sizes its own buy, prices it
    // off the tick or sends a conviction it cannot read, so none fills and
    // each is the strategy's failure.
    let flat_tape = tape("2026-12-09", "2026-12-15", flat);
    for (params, code) in [
        (
            serde_json::json!({"stop_paise": 9_500, "fail": false, "units": 65, "over": 100,
                "conviction": 0}),
            "action_strategy_buy_units",
        ),
        (
            serde_json::json!({"stop_paise": 9_500, "fail": false, "units": 0, "over": 101,
                "conviction": 0}),
            "action_price_tick",
        ),
        // A conviction the planner cannot read is malformed, not a replay
        // error.
        (
            serde_json::json!({"stop_paise": 9_500, "fail": false, "units": 0, "over": 100,
                "conviction": 1e-30}),
            "action_schema",
        ),
    ] {
        let refused = run_with(&flat_tape, params);
        assert_eq!(refused.entries, 0, "{code}");
        assert_eq!(refused.failures, BTreeMap::from([(code.to_owned(), 15)]));
        assert_eq!(
            QualificationPolicy::default().clean(&refused.row("r", 0)),
            Err("shadow_strategy_failures")
        );
    }

    let failing = run(&tape("2026-12-09", "2026-12-15", flat), 5_000, true);
    assert_eq!(failing.trades, 0);
    assert_eq!(failing.failures.values().sum::<u64>(), 15);
    assert_eq!(
        QualificationPolicy::default().clean(&failing.row("f", 0)),
        Err("shadow_strategy_failures")
    );

    let expiry = run(&tape("2026-12-15", "2026-12-15", flat), 5_000, false);
    assert_eq!(expiry.inconclusive, Some("expiry_session"));
    // Multi-master tape on expiry day: an early expiring master followed by a
    // rolled future master replays on the future master instead of discarding
    // the session as `expiry_session`.
    let expiring_only = tape("2026-12-15", "2026-12-15", flat);
    let mut rolled = tape("2026-12-15", "2026-12-22", flat);
    rolled.masters = vec![
        nivra_store::market_archive::options::TapeMaster {
            at_ms: at("2026-12-15".parse().unwrap(), 555),
            master: expiring_only.master.unwrap(),
        },
        nivra_store::market_archive::options::TapeMaster {
            at_ms: at("2026-12-15".parse().unwrap(), 595),
            master: rolled.master.clone().unwrap(),
        },
    ];
    let rolled_replay = run(&rolled, 5_000, false);
    assert_eq!(rolled_replay.inconclusive, None);
    let mut late = tape("2026-12-09", "2026-12-15", flat);
    late.polls.retain(|poll| ist_minute(poll.at_ms) >= 610);
    let missing = run(&late, 5_000, false);
    assert_eq!(missing.inconclusive, Some("option_tape_missing"));
    assert_eq!(
        missing.row("f", 0).inconclusive.as_deref(),
        Some("option_tape_missing")
    );
    late.master = None;
    assert_eq!(
        run(&late, 5_000, false).inconclusive,
        Some("option_master_missing")
    );
}
