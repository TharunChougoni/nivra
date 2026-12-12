use super::*;
use crate::runtime::{
    planner::PlannerConfig,
    qualification::{OptionTapeReader, Outcome, step},
    strategy_library::{self, Author, Library},
};
use chrono::NaiveDate;
use nivra_core::{
    book::{SessionSlot, SleeveId},
    execution::Quote,
    finance::{Amount, Price},
    market::{InstrumentKind, OptionContract, Segment},
    qualification::{QualificationPolicy, Rung},
    time::ExchangeDate,
};
use nivra_research::option_backtest::{
    FillModel, Metrics, PinnedRelease, Report, SessionCounts, Spread, StrategyIdentity,
};
use nivra_store::market_archive::options::{
    ContractMaster, OptionObservation, OptionPoll, OptionSpot, OptionTape, TapePoll,
};
use nivra_store::research_memory::Store;
use std::fs;

/// Buy the at-the-money call once, sized by the book, with a stop, and hold
/// it.
const BUY_ONCE: &str = r#"
function on_observation(obs)
    if next(obs.positions) ~= nil or obs.options.entries_today > 0 then
        return {}
    end
    for _, row in ipairs(obs.options.rows) do
        if row.option == "CE" and row.offset == 0 then
            return { {
                instrument_key = row.instrument_key,
                side = "buy",
                max_price_paise = obs.quotes[row.instrument_key].ask_paise + 100,
                rationale = "e2e",
                exit_intent = { stop_paise = obs.params.stop_paise },
            } }
        end
    end
    return {}
end
"#;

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

/// A passing option backtest for the midday slot, as research registers it.
fn accepted_report(c: &Config, source: &str, params: &serde_json::Value) -> Report {
    let metrics = |spread| Metrics {
        spread,
        spread_scale: None,
        observations: 50_000,
        unaffordable_observations: 0,
        empty_chain_observations: 0,
        strategy_failures: Default::default(),
        buy_signals: 40,
        entries: 40,
        trades: 40,
        wins: 25,
        losses: 15,
        exits: Default::default(),
        affordability_rejections: 0,
        price_limit_rejections: 0,
        entry_rejections: Default::default(),
        ambiguous_bars: 0,
        starting_cash: Amount::from_integer(50_000),
        ending_cash: Amount::from_integer(55_000),
        gross_pnl: Amount::from_integer(6_000),
        fees: Amount::from_integer(1_000),
        net_pnl: Amount::from_integer(5_000),
        return_bps: 1_000,
        max_drawdown: Amount::from_integer(1_000),
        max_drawdown_bps: 200,
        yearly: Vec::new(),
        worst_drawdown: None,
        trade_log: Vec::new(),
    };
    let sha = |bytes: &[u8]| nivra_core::hash::sha256_hex(bytes);
    let spread = Spread::Bps(10);
    Report {
        abi: nivra_research::option_backtest::ABI,
        research_only: true,
        release: PinnedRelease {
            name: "nifty_options_minute".into(),
            manifest_sha256: "a".repeat(64),
        },
        underlying: "NIFTY".into(),
        from: "2025-01-01".parse().unwrap(),
        to: "2026-11-30".parse().unwrap(),
        strategy: StrategyIdentity {
            abi: nivra_luau::luau::action::ACTION_ABI,
            source_sha256: sha(source.as_bytes()),
            params_sha256: sha(&serde_json::to_vec(params).unwrap()),
        },
        slot: Some(c.sleeves.options.slot_schedule.window(SessionSlot::Midday)),
        capital: c.sleeves.options.capital,
        sizing: c.sleeves.options.sizing.clone(),
        fees: test_costs(),
        fill_model: FillModel {
            spread_source: "flat",
            spread,
            double_spread: spread.doubled(),
            tick_paise: 5,
            entry: "",
            strategy_exit: "",
            time_exit: "",
            protective_exit: "",
            ambiguous_bar: "",
            session_end: "",
            quote: "",
            depth: "",
            fees: "",
        },
        spread_model_version: None,
        spread_model_sessions: None,
        spread_model_caveat: None,
        sessions: SessionCounts {
            run: 220,
            ..SessionCounts::default()
        },
        normal_spread: metrics(spread),
        double_spread: metrics(spread.doubled()),
        runtime_ms: 1,
    }
}

/// The session's recorded option tape: three strikes of the next weekly
/// expiry, polled each minute from 10:40 to 13:20 IST with Nifty at 24,510.
fn tape(session: NaiveDate) -> OptionTape {
    let expiry = ExchangeDate::parse("2026-12-15").unwrap();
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
    let polls = (640..=800)
        .map(|minute| {
            let ms = at(session, minute);
            let rows = contracts
                .iter()
                .map(|contract| OptionObservation {
                    instrument_key: contract.key.clone(),
                    source_ms: Some(ms),
                    bid: None,
                    ask: None,
                    ltp: None,
                    oi: Some(1_000),
                    quote: Some(Quote {
                        bid: price("100"),
                        ask: price("100.5"),
                        bid_units: 650,
                        deeper_bids: Vec::new(),
                        ask_units: 650,
                        source: ms,
                        receipt: ms,
                    }),
                    gap: None,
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
        polls,
    }
}

/// Name a market archive, as the paper host does. The tests hand the
/// scoreboard each session's tape, so it is never reached.
fn with_archive(c: &mut Config) {
    c.market_archive = Some(crate::runtime::MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1:1/unreachable".into(),
        password_file: c.directory.join("archive-password"),
        retention: Default::default(),
    });
}

/// Run the nightly scoreboard on `session` until it settles, and count the
/// options rows it recorded.
fn night(
    c: &Config,
    cfg: &PlannerConfig,
    store: &mut Store,
    session: NaiveDate,
    now: i64,
    tape: OptionTapeReader<'_>,
) -> usize {
    let rows = |store: &Store| store.scores(SleeveId::Options).unwrap().len();
    let before = rows(store);
    let never = || false;
    let mut steps = 0;
    while step(c, cfg, store, session, &never, tape, now).unwrap() != Outcome::Settled {
        steps += 1;
        assert!(
            steps <= 3,
            "the options pass replays every due version at once"
        );
    }
    rows(store) - before
}

/// The options versions standing on `rung`.
fn at_rung(store: &Store, rung: Rung) -> Vec<(String, Option<SessionSlot>)> {
    store
        .qualifications()
        .unwrap()
        .into_iter()
        .filter(|r| r.sleeve == SleeveId::Options && r.qualification.rung == rung)
        .map(|r| (r.version, r.slot))
        .collect()
}

/// One version's options rows for the midday slot, oldest first.
fn midday_rows(store: &Store, id: &str) -> Vec<nivra_core::qualification::ScoreboardRow> {
    store
        .scores(SleeveId::Options)
        .unwrap()
        .into_iter()
        .filter(|row| row.version == id && row.slot == Some(SessionSlot::Midday))
        .collect()
}

#[test]
fn e2e_an_options_candidate_becomes_eligible_for_its_slot_after_one_clean_shadow_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.nifty_options.enabled = true;
    c.sleeves = test_sleeves("5000", "50000");
    c.paper_costs_by_segment
        .insert(Segment::NseFo, test_costs());
    with_archive(&mut c);
    let cfg = PlannerConfig::default();
    let library = Library::at(strategy_library::root(&c).unwrap());
    let mut store = crate::runtime::autoresearch::open(&c).unwrap();

    // Research registers a version that passed its backtest for the midday
    // slot on the evening of 2026-12-08. It is a candidate, not selectable.
    let params = serde_json::json!({"stop_paise": 9_500});
    let registered = at("2026-12-08".parse().unwrap(), 20 * 60);
    let (entry, _) = library
        .register_options(
            BUY_ONCE.as_bytes(),
            &params,
            &accepted_report(&c, BUY_ONCE, &params),
            Author {
                lane: "research".into(),
                model: None,
                model_revision: None,
                turn_id: None,
                session: None,
            },
            registered,
        )
        .unwrap();
    assert_eq!(entry.slot, SessionSlot::Midday);
    let id = entry.strategy_id.clone();
    let selectable = |slot| {
        library
            .selectable_options(Some(slot))
            .unwrap()
            .into_iter()
            .map(|entry| entry.strategy_id)
            .collect::<Vec<_>>()
    };
    assert!(selectable(SessionSlot::Midday).is_empty());
    assert_eq!(
        library
            .runnable_options(&id, Some(SessionSlot::Midday))
            .unwrap(),
        Err("strategy_not_qualified")
    );

    // A session that opened before the version was frozen is no shadow
    // session for it.
    let before: NaiveDate = "2026-12-08".parse().unwrap();
    let mut reads = Vec::new();
    let mut read = |session| {
        reads.push(session);
        Ok(tape(session))
    };
    let scored = night(&c, &cfg, &mut store, before, registered + 1, &mut read);
    assert_eq!(scored, 0);

    // The nightly job replays the next session's recorded midday slot. One
    // clean shadow session makes the version eligible for midday only.
    let shadow: NaiveDate = "2026-12-09".parse().unwrap();
    let evening = at(shadow, 22 * 60);
    let scored = night(&c, &cfg, &mut store, shadow, evening, &mut read);
    assert_eq!(scored, 1);
    let rows = midday_rows(&store, &id);
    assert_eq!(rows.len(), 1);
    assert_eq!(QualificationPolicy::default().clean(&rows[0]), Ok(()));
    assert_eq!(rows[0].trades, 1);
    assert_eq!(selectable(SessionSlot::Midday), vec![id.clone()]);
    assert!(selectable(SessionSlot::Open).is_empty());
    assert_eq!(
        library
            .runnable_options(&id, Some(SessionSlot::Midday))
            .unwrap()
            .map(|entry| entry.strategy_id),
        Ok(id.clone())
    );

    // The night is scored once: a second run replays nothing and reads no tape.
    let again = night(&c, &cfg, &mut store, shadow, evening, &mut read);
    assert_eq!(again, 0);
    assert_eq!(reads, vec![shadow]);

    // A recorded spot the replay cannot price fails the replay itself. The
    // version gets a failed row that names why, so the night replays it once.
    let corrupt: NaiveDate = "2026-12-10".parse().unwrap();
    let mut corrupt_reads = 0;
    let mut read_corrupt = |session| {
        corrupt_reads += 1;
        let mut tape = tape(session);
        for poll in &mut tape.polls {
            if let Some(spot) = &mut poll.poll.spot {
                spot.price = price("100000000000000000");
            }
        }
        Ok(tape)
    };
    let evening = at(corrupt, 22 * 60);
    let scored: Vec<usize> = (0..2)
        .map(|_| night(&c, &cfg, &mut store, corrupt, evening, &mut read_corrupt))
        .collect();
    assert_eq!(scored, vec![1, 0]);
    assert_eq!(corrupt_reads, 1);
    let rows = midday_rows(&store, &id);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1].inconclusive.as_deref(),
        Some("option_evidence_price_range")
    );
    assert_eq!(rows[1].failures, 1);
}

/// Fails on every call.
const FAILS: &str = r#"
function on_observation(obs)
    error("broken on live chains")
end
"#;

#[test]
fn e2e_failing_candidates_retire_and_never_crowd_out_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.nifty_options.enabled = true;
    c.sleeves = test_sleeves("5000", "50000");
    c.paper_costs_by_segment
        .insert(Segment::NseFo, test_costs());
    with_archive(&mut c);
    // Two failed shadow sessions retire a candidate.
    let cfg = PlannerConfig {
        strategy_qualification: Some(QualificationPolicy {
            retire_after_failed_sessions: 2,
            ..QualificationPolicy::default()
        }),
        ..PlannerConfig::default()
    };
    let library = Library::at(strategy_library::root(&c).unwrap());
    let mut store = crate::runtime::autoresearch::open(&c).unwrap();
    let author = || Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    };
    // Ten versions that fail on live chains, then a sound one, all frozen
    // before the first shadow session: eleven versions for ten places. Half
    // of the failing ones run a source whose file is later lost.
    let lost = format!("{FAILS}-- this source file goes missing\n");
    let evening = at("2026-12-07".parse().unwrap(), 20 * 60);
    let mut unreadable = Vec::new();
    for n in 0..10 {
        let params = serde_json::json!({"n": n});
        let source = if n % 2 == 0 { FAILS } else { lost.as_str() };
        let report = accepted_report(&c, source, &params);
        let (entry, _) = library
            .register_options(source.as_bytes(), &params, &report, author(), evening + n)
            .unwrap();
        if n % 2 == 1 {
            unreadable.push(entry);
        }
    }
    // One unreadable source does not hide the rest of the library: the
    // others still load, and each version that lost its source is scored
    // with its own failure code.
    let root = strategy_library::root(&c).unwrap();
    fs::remove_file(
        root.join("sources")
            .join(format!("{}.luau", unreadable[0].source_sha256)),
    )
    .unwrap();
    assert_eq!(library.options_entries().unwrap().len(), 5);
    let params = serde_json::json!({"stop_paise": 9_500});
    let report = accepted_report(&c, BUY_ONCE, &params);
    let (sound, _) = library
        .register_options(
            BUY_ONCE.as_bytes(),
            &params,
            &report,
            author(),
            evening + 100,
        )
        .unwrap();
    let mut read = |session| Ok(tape(session));
    let mut replayed = Vec::new();
    let mut sound_rows = Vec::new();
    for day in ["2026-12-08", "2026-12-09", "2026-12-10", "2026-12-11"] {
        let session: NaiveDate = day.parse().unwrap();
        let now = at(session, 22 * 60);
        replayed.push(night(&c, &cfg, &mut store, session, now, &mut read));
        sound_rows.push(midday_rows(&store, &sound.strategy_id).len());
    }
    // The version with the fewest scored sessions goes first, the newest of
    // those first, so the sound version is scored every night and is
    // eligible after the first. Each failing version retires after its
    // second failed session and is not replayed again.
    assert_eq!(sound_rows, vec![1, 2, 3, 4]);
    assert_eq!(replayed, vec![10, 10, 3, 1]);
    for entry in &unreadable {
        let rows = midday_rows(&store, &entry.strategy_id);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.failures == 1
            && row.inconclusive.as_deref() == Some("strategy_library_source_unreadable")));
    }
    // The last night's rungs are derived on its final step.
    let retired = at_rung(&store, Rung::Retired);
    assert_eq!(retired.len(), 10);
    assert_eq!(
        at_rung(&store, Rung::Eligible),
        vec![(sound.strategy_id.clone(), Some(SessionSlot::Midday))]
    );
    let selectable: Vec<_> = library
        .selectable_options(Some(SessionSlot::Midday))
        .unwrap()
        .into_iter()
        .map(|entry| entry.strategy_id)
        .collect();
    assert_eq!(selectable, vec![sound.strategy_id]);
}
