use super::super::strategy_run::{Frozen, StrategyRun};
use super::*;
use crate::runtime::{
    options::{
        SpotQuote,
        chain::tests::{allocated, catalog, depth, spot},
        strategy_view::OptionView,
    },
    strategy::WorkerConfig,
    strategy_library::{Library, choice::ChoicePolicy},
};
use nivra_core::sleeve::Sleeve;
use nivra_store::sleeve_writer;

const CALL: &str = "NSE_FO|26000CE";
const PUT: &str = "NSE_FO|26000PE";
const MINUTE: i64 = 60_000;

/// One-minute closes, in bps from 26,000, that meet each shipped rule.
fn closes(name: &str) -> Vec<f64> {
    let mut path: Vec<f64> = Vec::new();
    if name == "nifty_option_orb_vwap" {
        path.extend([0., 3., 6., 8., 9., 10., 8., 6., 4., 2., 0., -2., 0., 2., 4.]);
        path.extend([4.; 24]);
        path.extend([5., 6., 8., 10., 12., 15.]);
    } else {
        path.extend([0.; 20]);
        path.extend((1..25).map(|i| 1.5 * f64::from(i)));
        path.extend([32., 28., 24., 25.]);
    }
    path
}

/// An options book on the shipped fee schedule, with the Nifty chain quoted
/// and the spot path recorded up to `now`.
struct Desk {
    _dir: tempfile::TempDir,
    c: Config,
    db: Connection,
    p: Portfolio,
    scan: Scanner,
    bars: FeatureStore,
    spot: SpotQuote,
    instruments: BTreeMap<String, Instrument>,
    now: i64,
}

impl Desk {
    fn new(closes: &[f64], sign: f64, options_capital: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut c = crate::runtime::tests::config(dir.path());
        c.session = "2026-10-16".parse().unwrap();
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../../packaging/rust/paper-current.example.json"
        ))
        .unwrap();
        c.paper_costs = Some(serde_json::from_value(example["paper_costs"].clone()).unwrap());
        c.paper_costs_by_segment =
            serde_json::from_value(example["paper_costs_by_segment"].clone()).unwrap();
        c.sleeves = serde_json::from_value(example["sleeves"].clone()).unwrap();
        let mut p = allocated("5000", options_capital);
        p.model_led = true;
        p.costs = c.paper_costs.clone();
        p.fee_schedule = Some(c.fee_schedule().unwrap());
        p.sizing = Some(c.sleeves.policies());
        p.options = Some(catalog("26000"));
        let instruments = p
            .options
            .as_ref()
            .unwrap()
            .contracts
            .values()
            .map(|contract| {
                let instrument = Instrument {
                    key: contract.key.clone(),
                    symbol: contract.symbol.clone(),
                    series: "CE".into(),
                    tick: contract.tick,
                    etf: false,
                };
                (contract.key.clone(), instrument)
            });
        let instruments = instruments.collect();
        let mut bars = FeatureStore::new(Default::default()).unwrap();
        let price = |bps: f64| ((26_000. * (1. + sign * bps / 1e4)) * 20.).round() / 20.;
        let mut open = price(closes[0]);
        for (minute, close) in closes.iter().enumerate() {
            let at = start() + minute as i64 * MINUTE;
            bars.observe("NSE_INDEX|Nifty 50", open, at + 1_000)
                .unwrap();
            open = price(*close);
            bars.observe("NSE_INDEX|Nifty 50", open, at + 59_000)
                .unwrap();
        }
        let now = start() + closes.len() as i64 * MINUTE + 5_000;
        let last = price(closes.last().unwrap() + 1.5);
        bars.observe("NSE_INDEX|Nifty 50", last, now - 200).unwrap();
        let mut desk = Self {
            db: open_book(&c).unwrap(),
            _dir: dir,
            c,
            p,
            scan: Scanner::default(),
            bars,
            spot: spot(&last.to_string(), now - 200),
            instruments,
            now,
        };
        desk.quote("100", "100.20");
        desk
    }

    fn quote(&mut self, bid: &str, ask: &str) {
        for key in [CALL, PUT] {
            depth(&mut self.scan, key, bid, ask, self.now - 100);
        }
    }

    fn frozen(&self) -> Frozen {
        let view = OptionView::capture(
            self.p.options.as_ref().unwrap(),
            &self.scan,
            &self.p,
            &self.spot,
            &self.bars,
            self.now,
        )
        .unwrap();
        Frozen::options(&self.scan, self.now, &self.p, view, |key| {
            self.instruments.get(key)
        })
    }

    fn run(&self, name: &str) -> StrategyRun {
        StrategyRun::new(
            Library::at(self.c.directory.join("strategy-library")),
            WorkerConfig::default(),
            ChoicePolicy {
                sleeve: Sleeve::Options,
                fallback: vec![name.into()],
                ..Default::default()
            },
            None,
        )
    }

    fn submit(&self, run: &mut StrategyRun) {
        run.settle_startup(&self.db, &self.c, self.now).unwrap();
        run.start(self.frozen(), &self.p, &|| self.now + 1);
        run.wait();
    }

    fn apply(&mut self, run: &mut StrategyRun, after_ms: i64) {
        let at = self.now + after_ms;
        run.poll(
            &mut self.db,
            &self.c,
            &mut self.p,
            &mut self.scan,
            &|| at,
            None,
        )
        .unwrap();
    }
}

#[test]
fn shipped_option_strategies_buy_whole_lots_and_keep_their_protection() {
    for name in ["nifty_option_orb_vwap", "nifty_option_momentum_pullback"] {
        let id = format!("fallback:{name}");
        for (sign, key) in [(1., CALL), (-1., PUT)] {
            let mut desk = Desk::new(&closes(name), sign, "15000");
            let mut run = desk.run(name);
            desk.submit(&mut run);
            let receipt = sleeve_writer::read(&desk.db, Sleeve::Options).unwrap();
            assert_eq!(receipt.unwrap().writer(), Some(id.as_str()));
            assert!(
                sleeve_writer::read(&desk.db, Sleeve::Cash)
                    .unwrap()
                    .is_none_or(|cash| cash.writer().is_none())
            );
            desk.apply(&mut run, 40);

            // 100.20 plus 5 bps of slippage, up to the tick. Two 65-unit lots
            // fit ₹15,000; three do not.
            assert_eq!(
                desk.p.fills.len(),
                1,
                "{name} {key}: {:?}",
                run.status(&desk.db, &desk.p)
            );
            let fill = &desk.p.fills[0];
            assert!(fill.buy);
            assert_eq!((fill.instrument.key.as_str(), fill.units), (key, 130));
            assert_eq!(fill.price, Price::parse("100.30").unwrap());
            assert_eq!(fill.decision_id.as_deref(), Some(id.as_str()));
            let held = &desk.p.positions[key];
            assert_eq!(held.strategy_origin.as_deref(), Some(id.as_str()));
            let exit = held.exit_intent.clone().unwrap();
            assert_eq!(exit.stop, Some(Price::parse("80.15").unwrap()));
            assert!(exit.target.unwrap() > fill.price);
            assert!(exit.time.unwrap() > desk.now);
            let status = run.status(&desk.db, &desk.p);
            assert_eq!(status["calls"], 1);
            assert_eq!(status["fills"].as_array().unwrap().len(), 1);
            assert_eq!(status["actions"][0]["outcome"], "filled");
            assert_eq!(status["latency"]["calls"], 1);
            assert_eq!(status["latency"]["submit_to_reply"]["samples"], 1);
            assert_eq!(status["latency"]["quote_source_to_gate"]["p50_ms"], 140);
            // The cash executor's own windows stay empty.
            let cash = StrategyRun::new(
                Library::at(desk.c.directory.join("strategy-library")),
                WorkerConfig::default(),
                ChoicePolicy::default(),
                None,
            )
            .status(&desk.db, &desk.p);
            assert_eq!(cash["latency"]["calls"], 0);
            assert_eq!(cash["actions"], serde_json::json!([]));

            // The premium stop fires on the receipt alone, with no strategy call.
            desk.now += 5 * MINUTE;
            desk.quote("80", "80.20");
            let quotes = BTreeMap::from([(
                key.to_owned(),
                desk.scan.samples[key].executable.clone().unwrap(),
            )]);
            let at = desk.now;
            commit_quotes(
                &mut desk.db,
                &desk.c,
                &mut desk.p,
                &quotes,
                at,
                "stop",
                || at,
            )
            .unwrap();
            assert!(desk.p.positions.is_empty());
            assert_eq!(desk.p.fills.last().unwrap().units, 130);
            let view = desk.frozen().options.unwrap();
            assert_eq!(view.entries_today, 1);
            assert_eq!(view.last_exit_at_ms, Some(at));
        }
    }
}

#[test]
fn an_option_action_is_refused_on_a_stale_quote_or_an_unaffordable_lot() {
    let name = "nifty_option_orb_vwap";
    let path = closes(name);
    // The quote ages past two seconds while the reply waits for the book.
    let mut desk = Desk::new(&path, 1., "15000");
    let mut run = desk.run(name);
    desk.submit(&mut run);
    desk.apply(&mut run, 1_901);
    let status = run.status(&desk.db, &desk.p);
    assert_eq!(status["actions"][0]["outcome"], "stale_quote");
    assert_eq!(status["refusals"][0]["reason"], "stale_quote");
    assert!(desk.p.fills.is_empty());

    // The same quote never reaches another call.
    desk.now += 1_901;
    let frozen = desk.frozen();
    assert!(frozen.quotes.is_empty() && frozen.options.unwrap().chain.rows.is_empty());

    // The sleeve's cash is gone by the time the action reaches the gate.
    let mut desk = Desk::new(&path, 1., "15000");
    let mut run = desk.run(name);
    desk.submit(&mut run);
    let poor = allocated("5000", "3000");
    desk.p.allocations = poor.allocations;
    desk.p.cash = poor.cash;
    desk.apply(&mut run, 40);
    let status = run.status(&desk.db, &desk.p);
    assert_eq!(status["actions"][0]["outcome"], "sleeve_cash_insufficient");
    assert!(desk.p.fills.is_empty());

    // With too little cash from the start the strategy asks for nothing.
    let mut desk = Desk::new(&path, 1., "3000");
    let mut run = desk.run(name);
    desk.submit(&mut run);
    desk.apply(&mut run, 40);
    let status = run.status(&desk.db, &desk.p);
    assert_eq!(
        (&status["calls"], &status["failures"]),
        (&1.into(), &0.into())
    );
    assert_eq!(status["actions"], serde_json::json!([]));
}

#[test]
fn the_options_executor_runs_an_accepted_options_version_the_lane_selected() {
    use crate::runtime::strategy_library::{
        Control, ControlRecord, RegistrationStatus,
        choice::{self, Running},
        options::tests,
        reference,
    };
    let name = "nifty_option_orb_vwap";
    let fallback = format!("fallback:{name}");
    let mut desk = Desk::new(&closes(name), 1., "15000");
    let mut run = desk.run(name);
    let library = Library::at(desk.c.directory.join("strategy-library"));
    let shipped = reference::action(name).unwrap();
    let register = |report, now| {
        library.register_options(
            shipped.source,
            &shipped.params,
            &report,
            tests::author(),
            now,
        )
    };

    // Only a backtest that passes the gate registers, once, and never as cash.
    let mut rejected = tests::report();
    rejected.double_spread.trades = 0;
    assert!(register(rejected, 1).is_err());
    let (entry, status) = register(tests::report(), 1).unwrap();
    assert_eq!(status, RegistrationStatus::Registered);
    assert!(entry.summary["normal_spread"].get("trade_log").is_none());
    let (again, status) = register(tests::report(), 2).unwrap();
    assert_eq!(
        (again, status),
        (entry.clone(), RegistrationStatus::AlreadyRegistered)
    );
    assert!(library.entries().unwrap().is_empty());
    let id = entry.strategy_id.as_str();

    // The lane may name it by a prefix, or keep naming a configured reference.
    let policy = ChoicePolicy {
        sleeve: Sleeve::Options,
        fallback: vec![name.into()],
        ..Default::default()
    };
    let check = |choice: &str| {
        library
            .check_lane_choice(Some(choice), &policy)
            .map(|checked| checked.strategy_id.unwrap())
            .map_err(|error| error.to_string())
    };
    assert_eq!(check(&id[..12]).as_deref(), Ok(id));
    assert_eq!(check(&fallback), Ok(fallback.clone()));
    assert_eq!(check("0123456789abcdef").unwrap_err(), "strategy_not_found");
    let running = || choice::choose(&library, &policy).unwrap();
    assert_eq!(running().running.unwrap().run_id(), fallback);
    library
        .select_by_lane(Some(id), &policy, "edge on both spreads", None, 3)
        .unwrap();
    let chosen = running();
    assert_eq!(chosen.reason, None);
    assert!(matches!(&chosen.running, Some(Running::OptionsAccepted(e)) if e.strategy_id == id));
    assert_eq!(library.selectable_options().unwrap().len(), 1);

    // The executor runs it like a reference and books the fill under its id.
    desk.submit(&mut run);
    desk.apply(&mut run, 40);
    let status = run.status(&desk.db, &desk.p);
    assert_eq!(desk.p.fills.len(), 1, "{status}");
    assert_eq!(desk.p.fills[0].decision_id.as_deref(), Some(id));
    assert_eq!(desk.p.positions[CALL].strategy_origin.as_deref(), Some(id));
    assert_eq!(status["strategy"]["basis"], "accepted");
    assert_eq!(status["strategy"]["strategy_id"], id);
    assert_eq!(status["actions"][0]["outcome"], "filled");
    assert_eq!(status["actions"][0]["strategy_id"], id);

    // An owner disable hands the sleeve back to the references.
    library
        .append(ControlRecord {
            at_ms: 4,
            control: Control::Disable {
                strategy_id: id.into(),
            },
        })
        .unwrap();
    let chosen = running();
    assert_eq!(chosen.reason, Some("strategy_disabled"));
    assert_eq!(chosen.running.unwrap().run_id(), fallback);
    assert!(library.selectable_options().unwrap().is_empty());
    assert_eq!(check(id).unwrap_err(), "strategy_disabled");
}
