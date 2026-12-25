use nivra_luau::{
    SandboxConfig,
    luau::bar::{BarExecution, BarPosition, BarSplit, BarWorkerBatch},
};
use nivra_research::archive_bars::BarWorkerProcess;
use serde_json::json;
use std::{fs, path::Path, time::Duration};

const BUDGET: Duration = Duration::from_secs(60);

fn batch(at_ms: i64, split: BarSplit) -> BarWorkerBatch {
    BarWorkerBatch {
        at_ms,
        split,
        ids: vec![2, 5],
        close_paise: vec![10_000, 20_000],
        detail: None,
        execution: Some(BarExecution {
            reset: at_ms == 1,
            cash_paise: 90_000,
            positions: vec![BarPosition {
                id: 5,
                units: 3,
                entry_paise: 19_000,
            }],
        }),
        market: None,
    }
}

#[test]
fn each_binary_serves_a_strategy_from_a_hardened_process() {
    let source = r#"
        function on_bars(at_ms, split, bars, execution, params, state)
            state.calls = (state.calls or 0) + 1
            if split == "training" then return {} end
            if at_ms == 3 then error("late") end
            return {
                { id = 5, units = 0 },
                { id = 2, units = execution.cash_paise * params.slice // bars.close_paise[1] + state.calls },
            }
        end
    "#;
    for program in [
        env!("CARGO_BIN_EXE_nivra"),
        env!("CARGO_BIN_EXE_nivra-analysis"),
    ] {
        let start = |source, sandbox| {
            BarWorkerProcess::start(
                Path::new(program),
                source,
                &json!({"slice": 0.5}),
                &sandbox,
                BUDGET,
            )
        };
        let patient = || SandboxConfig {
            wall_ms: 30_000,
            ..SandboxConfig::default()
        };
        let mut worker = start(source, patient()).unwrap();

        let pid = fs::read_to_string("/proc/thread-self/children").unwrap();
        let proc = |name| fs::read_to_string(format!("/proc/{}/{name}", pid.trim())).unwrap();
        let status = proc("status");
        for line in ["Seccomp:\t2", "NoNewPrivs:\t1", "Threads:\t1"] {
            assert!(status.contains(line), "{program} {line}\n{status}");
        }
        assert_eq!(proc("environ"), "");
        let limits = proc("limits");
        for (name, value) in [("Max file size", "0"), ("Max open files", "8")] {
            let line = limits.lines().find(|line| line.starts_with(name)).unwrap();
            assert_eq!(line[name.len()..].split_whitespace().next(), Some(value));
        }
        let descriptors = fs::read_dir(format!("/proc/{}/fd", pid.trim())).unwrap();
        assert_eq!(descriptors.count(), 3);

        assert_eq!(
            worker
                .on_bars(&batch(1, BarSplit::Training), BUDGET)
                .unwrap(),
            []
        );
        // Four units from the cash, and two calls the state remembers.
        assert_eq!(
            worker.on_bars(&batch(2, BarSplit::Test), BUDGET).unwrap(),
            [(0, 6), (1, 0)]
        );
        let usage = worker.finish().unwrap();
        assert!(usage.peak_rss_kib.is_some_and(|kib| kib > 0));
        assert!(usage.strategy_time > Duration::ZERO);

        let mut worker = start(source, patient()).unwrap();
        let failure = worker
            .on_bars(&batch(3, BarSplit::Test), BUDGET)
            .unwrap_err();
        assert_eq!(failure.to_string(), "archive_bars_strategy_runtime_error");
        assert_eq!(failure.0.message, "line 5: late");

        let code = |source, sandbox| start(source, sandbox).err().unwrap().0.code;
        assert_eq!(
            code("function on_bar() end", patient()),
            "entrypoint_missing"
        );
        let hasty = SandboxConfig {
            wall_ms: 200,
            ..SandboxConfig::default()
        };
        assert_eq!(code("while true do end", hasty), "wall_deadline_exceeded");
    }
    let unserved = BarWorkerProcess::start(
        Path::new("/bin/true"),
        source,
        &json!({}),
        &SandboxConfig::default(),
        BUDGET,
    );
    assert_eq!(unserved.err().unwrap().0.code, "worker_exit");
}

/// A worker that reads anything but the close cannot be translated to live
/// quotes, and one that only notices the missing columns is caught as well.
#[test]
#[ignore = "requires NIVRA_ARCHIVE_TEST_URL, a TimescaleDB it may create a database on"]
fn translation_probes_accept_only_a_strategy_that_lives_on_closes()
-> Result<(), Box<dyn std::error::Error>> {
    use nivra_core::time::ist_midnight_ms;
    use nivra_research::archive_bars::{Qualification, Request, translation_probes};
    use nivra_store::{
        market_archive::{self, BarUnit, BarWindow, bar_snapshot},
        research_jobs::BacktestWindows,
    };
    let url = std::env::var("NIVRA_ARCHIVE_TEST_URL")?;
    let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
    let (auth, location) = rest.rsplit_once('@').ok_or("fixture_url")?;
    let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
    let host = location.split_once('/').map_or(location, |(host, _)| host);
    let database = format!("translation_probes_{}", std::process::id());
    let mut admin = market_archive::connect(&url.replace(&format!(":{password}@"), "@"), password)?;
    admin.batch_execute("SET statement_timeout = 0")?;
    admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
    let outcome = (|| {
        let archive_url = format!("{scheme}://{user}@{host}/{database}");
        let mut db = market_archive::connect(&archive_url, password)?;
        market_archive::init(&mut db)?;
        // Three minutes of two names on each of two days. The close rises.
        db.batch_execute(
            "INSERT INTO instruments(key) VALUES ('NSE_EQ|PROBE-A'), ('NSE_EQ|PROBE-B');
             INSERT INTO receipts(kind, requested_ms, received_ms, sha256, body)
             VALUES (2, 0, 0, decode(repeat('00', 32), 'hex'), '');
             INSERT INTO minute_bars(instrument_id, day, bar_ms, o, h, l, c, volume, oi, receipt_id)
             SELECT i.id, day, (extract(epoch FROM day::timestamp AT TIME ZONE 'Asia/Kolkata')::bigint
                 + 33300 + m * 60) * 1000, 10000, 10900, 9000, 10000 + m * 100, 500, 0, r.id
             FROM (VALUES (DATE '2024-01-01'), (DATE '2024-01-02')) days(day)
             CROSS JOIN generate_series(0, 2) m CROSS JOIN instruments i CROSS JOIN receipts r",
        )?;
        let (first, second) = ("2024-01-01".parse()?, "2024-01-02".parse()?);
        let window = BarWindow {
            unit: BarUnit::Minute,
            from: first,
            to: second,
            instruments: None,
            price_basis: Default::default(),
        };
        let request = Request {
            qualification: Some(Qualification {
                snapshot: bar_snapshot(&mut db, &window, BUDGET)?,
                fold_boundaries_ms: None,
                embargo_sessions: 0,
            }),
            window,
            splits: BacktestWindows {
                training_from_ms: ist_midnight_ms(first),
                training_to_ms: ist_midnight_ms(second) - 1,
                selection_from_ms: ist_midnight_ms(second),
                selection_to_ms: ist_midnight_ms(second) + 86_399_999,
            },
            capital: nivra_core::finance::Amount::from_integer(100_000),
            costs: serde_json::from_str(include_str!(
                "../../../strategies/costs/nse-intraday.json"
            ))?,
            params: json!({}),
            sandbox: SandboxConfig {
                wall_ms: 30_000,
                ..SandboxConfig::default()
            },
            release: None,
            spread_model: None,
            instrument_split: None,
            sale_credit_bps: None,
            archive_url,
            archive_password_file: "/unused".into(),
        };
        let mut probe = |body: &str| {
            let source = format!("function on_bars(_, _, bars, _, _, state) {body} end");
            let worker = Path::new(env!("CARGO_BIN_EXE_nivra"));
            translation_probes(&request, &source, worker, &mut db, BUDGET, &|| false)
                .map_err(|error| error.to_string())
        };
        let probes = probe(
            "state.last = state.last or bars.close_paise[2]
             local up = bars.close_paise[2] > state.last
             state.last = bars.close_paise[2]
             return if up then { { id = bars.id[2], units = 1 } } else {}",
        )?;
        let decided: Vec<_> = probes.iter().map(|probe| probe.decisions.len()).collect();
        assert_eq!(decided, [0, 1, 1]);
        assert!(probes[2].decisions["NSE_EQ|PROBE-B"]);
        assert_eq!(probes[2].prices_paise["NSE_EQ|PROBE-A"], 10_200);
        for (body, code) in [
            (
                "return { { id = 1, units = bars.volume[1] } }",
                "translation_features_unavailable",
            ),
            (
                "return if bars.volume then { { id = 1, units = 1 } } else {}",
                "translation_feature_parity_failed",
            ),
        ] {
            assert_eq!(probe(body).err().as_deref(), Some(code));
        }
        Ok(())
    })();
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))?;
    outcome
}
