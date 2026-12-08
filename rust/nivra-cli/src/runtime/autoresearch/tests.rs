//! Phase 1 and 2 proofs on the real lane runner, bridge, workspace, store and
//! queue. Only the agent (a scripted pipe) and the bar worker are stand-ins.
use super::cli::RunnerTurns;
use super::coordinator::{Step, StepReport, step};
use super::jobs::{JobEnd, Jobs};
use super::{AutoresearchSettings, HistoryArgs, MemoryOp, execute, open, research_root, skills};
use crate::runtime::Config;
use crate::runtime::agent::Lane;
use crate::runtime::agent::lanes::LaneRunner;
use crate::runtime::agent::tests::{all_tools, connect, context, fixture_agent, settings};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::workspace::{self, WorkspaceOp, WorkspaceRoot, WorkspaceScope};
use chrono::NaiveDate;
use nivra_core::autoresearch::{Comparator, Regime, Rule, Score, Stage, keep, usd_micros};
use nivra_core::finance::Amount;
use nivra_store::research_memory::{NewIdea, Outcome, Reserved, Submission};
use serde_json::{Value, json};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

fn ist(date: &str, hour: u32, minute: u32) -> i64 {
    nivra_core::time::ist_midnight_ms(date.parse().unwrap())
        + (i64::from(hour) * 60 + i64::from(minute)) * 60_000
}

fn loop_config(
    dir: &std::path::Path,
    edit: impl FnOnce(&mut AutoresearchSettings),
) -> (Config, PlannerConfig) {
    let (mut c, mut cfg) = all_tools(dir);
    // The shipped fragment turns the loop on with exactly the code defaults.
    let fragment: Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/autoresearch.fragment.json"
    ))
    .unwrap();
    let mut loop_settings: AutoresearchSettings =
        serde_json::from_value(fragment["autoresearch"].clone()).unwrap();
    assert_eq!(
        loop_settings,
        AutoresearchSettings {
            enabled: true,
            ..Default::default()
        }
    );
    loop_settings.validate().unwrap();
    edit(&mut loop_settings);
    cfg.autoresearch = Some(loop_settings);
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    c.market_archive = Some(crate::runtime::MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1/nivra_market".into(),
        password_file: dir.join("archive-password"),
        retention: Default::default(),
    });
    // The loop must never reach the developer's own alert receiver from a test,
    // so the webhook names a file that does not exist: the alert path fails
    // before any request and the tests stay offline.
    c.alert_webhook_file = Some(dir.join("webhook-not-configured.json"));
    (c, cfg)
}

fn book(c: &Config, session: &str) -> Config {
    let mut book = c.clone();
    book.session = session.parse().unwrap();
    book.previous_session = book.session.pred_opt().unwrap();
    book.directory = c.sessions_root.as_ref().unwrap().join(session);
    std::fs::create_dir_all(&book.directory).unwrap();
    book
}

/// A bar worker stand-in: each run pops the next scripted end.
struct ScriptedJobs(Vec<JobEnd>);
impl Jobs for ScriptedJobs {
    fn run(&mut self, _: &str, _: u32, _: &dyn Fn() -> bool) -> crate::runtime::Result<JobEnd> {
        Ok(self.0.remove(0))
    }
}

fn report(net: &str, snapshot: &nivra_store::market_archive::BarSnapshot) -> JobEnd {
    let fold = |day: &str| {
        json!({"qualification_net_pnl":net,"max_drawdown_bps":40,
        "closed_trades":12,"open_positions":0,"daily_net_pnl":[[day,net]]})
    };
    JobEnd::Report(
        serde_json::to_vec(
            &json!({"abi":nivra_research::archive_bars::ABI,"bar_snapshot":snapshot,
        "test":fold("2026-08-03"),"folds":[fold("2026-09-01"),fold("2026-10-01")]}),
        )
        .unwrap(),
    )
}

fn seed_qualification_bars(
    c: &Config,
) -> crate::runtime::Result<nivra_store::market_archive::BarWindow> {
    use nivra_store::market_archive::{BarUnit, BarWindow, init};
    use sha2::{Digest, Sha256};
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)?;
    init(&mut db)?;
    let mut tx = db.transaction()?;
    let key = format!(
        "NSE_EQ|QUAL-FIXTURE-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    );
    let instrument: i32 = tx
        .query_one(
            "INSERT INTO instruments(key) VALUES($1)
        ON CONFLICT(key) DO UPDATE SET key=EXCLUDED.key RETURNING id",
            &[&key],
        )?
        .get(0);
    let now = crate::runtime::millis();
    let hash = Sha256::digest(format!("{key}-{now}").as_bytes());
    let receipt: i64 = tx
        .query_one(
            "INSERT INTO receipts(kind, requested_ms, received_ms, sha256, body)
        VALUES(2,$1,$1,$2,$2) RETURNING id",
            &[&now, &hash.as_slice()],
        )?
        .get(0);
    let mut days = vec!["2025-12-01".parse()?];
    days.extend(super::qualification::exchange_dates(
        c,
        "2026-01-01".parse()?,
        "2026-10-31".parse()?,
    )?);
    tx.execute(
        "INSERT INTO daily_bars(instrument_id, day, o, h, l, c, volume, oi, receipt_id)
        SELECT $1, day, 10000, 20000, 10000, 18000, 10000, 0, $3
        FROM unnest($2::date[]) day
        ON CONFLICT(instrument_id,day) DO UPDATE SET c=EXCLUDED.c, receipt_id=EXCLUDED.receipt_id",
        &[&instrument, &days, &receipt],
    )?;
    tx.commit()?;
    Ok(BarWindow {
        unit: BarUnit::Day,
        from: "2025-12-01".parse()?,
        to: "2026-10-31".parse()?,
        instruments: Some(vec![key]),
        price_basis: Default::default(),
    })
}

/// The calendar's sessions for the campaign window, special sessions included.
/// December 2025 keeps the snapshot at 11 complete months.
fn campaign_calendar_days(c: &Config) -> Vec<NaiveDate> {
    let mut days = vec!["2025-12-01".parse().unwrap()];
    days.extend(
        super::qualification::exchange_dates(
            c,
            "2026-01-01".parse().unwrap(),
            "2026-10-31".parse().unwrap(),
        )
        .unwrap(),
    );
    days
}

fn snapshot_of(days: &[NaiveDate]) -> nivra_store::market_archive::BarSnapshot {
    nivra_store::market_archive::BarSnapshot {
        ordered_sha256: "0".repeat(64),
        dates: days.to_vec(),
        bars: days.len(),
    }
}

fn coverage_gap(
    c: &Config,
    cfg: &PlannerConfig,
    days: &[NaiveDate],
) -> Option<super::jobs::CoverageGap> {
    let settings = cfg.autoresearch.as_ref().unwrap();
    let manifest =
        super::jobs::campaign_manifest(c, cfg, settings, "2026-11-26".parse().unwrap()).unwrap();
    super::jobs::coverage(c, &manifest, &snapshot_of(days)).unwrap()
}

#[test]
fn coverage_accepts_a_verified_special_session_and_does_not_require_its_bars() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let budget_session: NaiveDate = "2026-02-01".parse().unwrap();
    let days = campaign_calendar_days(&c);
    assert!(
        days.contains(&budget_session),
        "the embedded calendar lists the Union Budget session"
    );
    assert!(coverage_gap(&c, &cfg, &days).is_none());
    // A special session is accepted when present and never required: a vendor
    // gap on a Sunday session must not stop the loop forever.
    let without: Vec<_> = days
        .into_iter()
        .filter(|day| *day != budget_session)
        .collect();
    assert!(coverage_gap(&c, &cfg, &without).is_none());
}

#[test]
fn coverage_names_the_missing_and_extra_days() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let missing: NaiveDate = "2026-03-04".parse().unwrap();
    let extra: NaiveDate = "2026-10-02".parse().unwrap();
    let mut days = campaign_calendar_days(&c);
    days.retain(|day| *day != missing);
    days.push(extra);
    days.sort_unstable();
    let gap = coverage_gap(&c, &cfg, &days).unwrap();
    assert_eq!(gap.code(), "archive_bars_calendar_mismatch");
    assert_eq!(gap.missing, vec![missing]);
    assert_eq!(gap.extra, vec![extra]);
    assert_eq!(
        gap.detail(),
        json!({"expected_months":11,"months":11,
            "missing":[missing.to_string()],"extra":[extra.to_string()]})
    );
}

#[test]
fn campaign_window_folds_and_source_follow_the_settings() {
    use nivra_store::market_archive::{BarUnit, ReleaseRef};
    let dir = tempfile::tempdir().unwrap();
    let ms = |day: &str| nivra_core::time::ist_midnight_ms(date(day));
    let manifest = |edit: &dyn Fn(&mut AutoresearchSettings)| {
        let (c, cfg) = loop_config(dir.path(), |s| edit(s));
        let settings = cfg.autoresearch.as_ref().unwrap();
        settings.validate()?;
        super::jobs::campaign_manifest(&c, &cfg, settings, date("2026-11-26"))
    };
    // The defaults: eleven months, the last three scored a month per fold.
    let eleven = manifest(&|_| {}).unwrap();
    assert_eq!(
        (eleven.window.from, eleven.window.to, eleven.release),
        (date("2025-12-01"), date("2026-10-31"), None)
    );
    assert_eq!(eleven.splits.selection_from_ms, ms("2026-08-01"));
    assert_eq!(
        eleven.fold_boundaries_ms,
        [ms("2026-09-01"), ms("2026-10-01")]
    );
    // Ten years from a research history release, the last year in thirds.
    let decade = manifest(&|s| {
        s.campaign.development_months = 120;
        s.campaign.selection_months = 12;
        s.campaign.research_history = Some(ReleaseRef::active("nse_daily"));
    })
    .unwrap();
    assert_eq!(
        (decade.window.from, decade.window.to),
        (date("2016-11-01"), date("2026-10-31"))
    );
    assert_eq!(decade.release, Some(ReleaseRef::active("nse_daily")));
    assert_eq!(decade.splits.training_to_ms, ms("2025-11-01") - 1);
    assert_eq!(decade.splits.selection_from_ms, ms("2025-11-01"));
    assert_eq!(decade.splits.selection_to_ms, ms("2026-11-01") - 1);
    assert_eq!(
        decade.fold_boundaries_ms,
        [ms("2026-03-01"), ms("2026-07-01")]
    );
    // Folds stay whole, ordered months when the selection does not divide by three.
    let four = manifest(&|s| s.campaign.selection_months = 4).unwrap();
    assert_eq!(
        four.fold_boundaries_ms,
        [ms("2026-08-01"), ms("2026-09-01")]
    );
    // Eleven months of bars do not cover a twelve-month campaign.
    let (c, cfg) = loop_config(dir.path(), |s| s.campaign.development_months = 12);
    let twelve = super::jobs::campaign_manifest(
        &c,
        &cfg,
        cfg.autoresearch.as_ref().unwrap(),
        date("2026-11-26"),
    )
    .unwrap();
    let gap = super::jobs::coverage(&c, &twelve, &snapshot_of(&campaign_calendar_days(&c)))
        .unwrap()
        .unwrap();
    assert_eq!(
        (gap.code(), gap.expected_months),
        ("archive_bars_months_incomplete", 12)
    );
    for edit in [
        &|s: &mut AutoresearchSettings| s.campaign.selection_months = 2,
        &|s: &mut AutoresearchSettings| s.campaign.selection_months = 11,
        &|s: &mut AutoresearchSettings| s.campaign.development_months = 241,
        &|s: &mut AutoresearchSettings| {
            s.campaign.research_history = Some(ReleaseRef::active("NSE daily"))
        },
        &|s: &mut AutoresearchSettings| {
            s.campaign.unit = BarUnit::Minute;
            s.campaign.research_history = Some(ReleaseRef::active("nse_daily"));
        },
    ] as [&dyn Fn(&mut AutoresearchSettings); 5]
    {
        assert_eq!(
            manifest(edit).unwrap_err().to_string(),
            "autoresearch_settings_invalid"
        );
    }
}

/// Ten years of a loaded `nse_daily` release through the campaign's own
/// manifest, snapshot, coverage and bar job, with shipped Luau strategies.
/// Prints how long each read and run took.
#[test]
#[ignore = "requires a loaded nse_daily release at NIVRA_RESEARCH_HISTORY_TEST_URL and a built nivra"]
fn a_decade_campaign_reads_research_history_and_runs_luau_strategies() -> crate::runtime::Result<()>
{
    use nivra_store::market_archive::ReleaseRef;
    use std::{io::Write, os::unix::fs::OpenOptionsExt, time::Instant};
    let Ok(url) = std::env::var("NIVRA_RESEARCH_HISTORY_TEST_URL") else {
        eprintln!("skipped: NIVRA_RESEARCH_HISTORY_TEST_URL is not set");
        return Ok(());
    };
    let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
    let (auth, location) = rest.rsplit_once('@').ok_or("fixture_url")?;
    let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
    let dir = tempfile::tempdir()?;
    let (mut c, cfg) = loop_config(dir.path(), |s| {
        s.campaign.development_months = 120;
        s.campaign.selection_months = 12;
        s.campaign.research_history = Some(ReleaseRef::active("nse_daily"));
    });
    let password_file = dir.path().join("history-password");
    std::fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&password_file)?
        .write_all(password.as_bytes())?;
    let archive = crate::runtime::MarketArchiveSettings {
        url: format!("{scheme}://{user}@{location}"),
        password_file,
        retention: Default::default(),
    };
    c.market_archive = Some(archive.clone());
    let settings = cfg.autoresearch.as_ref().unwrap();
    let mut manifest = super::jobs::campaign_manifest(&c, &cfg, settings, date("2026-11-26"))?;

    let started = Instant::now();
    let (release, snapshot) =
        super::jobs::read_snapshot(&c, manifest.release.as_ref(), &manifest.window)?;
    let first_read = started.elapsed();
    let release = release.ok_or("release_not_frozen")?;
    assert_eq!(release.name, "nse_daily");
    assert!(release.manifest_sha256.is_some() && release.validate());
    manifest.release = Some(release.clone());
    let started = Instant::now();
    let (pinned, again) = super::jobs::read_snapshot(&c, Some(&release), &manifest.window)?;
    let pinned_read = started.elapsed();
    assert_eq!((pinned.as_ref(), &again), (Some(&release), &snapshot));
    assert!(
        first_read.max(pinned_read) < super::jobs::SNAPSHOT_BUDGET,
        "{first_read:?} {pinned_read:?}"
    );
    let gap = super::jobs::coverage(&c, &manifest, &snapshot)?;
    eprintln!(
        "snapshot: {} bars on {} dates {}..{} first {first_read:.2?} pinned {pinned_read:.2?} coverage {:?}",
        snapshot.bars,
        snapshot.dates.len(),
        snapshot.dates.first().unwrap(),
        snapshot.dates.last().unwrap(),
        gap.as_ref().map(|gap| gap.detail())
    );
    assert_eq!(gap, None);

    let (_, candidate) = super::jobs::loop_settings(&c, &cfg)?;
    let worker = crate::runtime::harness::research::worker_program()?;
    let mut db = crate::runtime::market_archive::connect(&archive)?;
    for name in ["cross_sectional_momentum", "rsi2_reversion"] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../strategies");
        let source = std::fs::read_to_string(root.join(format!("{name}.luau")))?;
        let params: Value =
            serde_json::from_slice(&std::fs::read(root.join(format!("{name}.params.json")))?)?;
        let mut request = crate::runtime::harness::research::bar_request(
            &archive,
            manifest.window.clone(),
            manifest.splits.clone(),
            manifest.capital,
            manifest.costs.clone(),
            params["params"].clone(),
            &candidate,
        )
        .ok_or("candidate_archive_bars_invalid")?;
        request.release = manifest.release.clone();
        request.qualification = Some(nivra_research::archive_bars::Qualification {
            snapshot: snapshot.clone(),
            fold_boundaries_ms: Some(manifest.fold_boundaries_ms),
            embargo_sessions: manifest.embargo_sessions,
        });
        let started = Instant::now();
        let report: Value = serde_json::from_slice(&nivra_research::archive_bars::run(
            &request,
            &source,
            &worker,
            &mut db,
            std::time::Duration::from_secs(600),
        )?)?;
        let elapsed = started.elapsed();
        assert_eq!(report["abi"], "archive_bars_luau_v1", "{report}");
        assert_eq!(report["release"], serde_json::to_value(&release)?);
        assert_eq!(report["bar_snapshot"], serde_json::to_value(&snapshot)?);
        assert_eq!(report["folds"].as_array().map(Vec::len), Some(2));
        let fills = |split: &Value| split["fills"].as_u64().unwrap_or(0);
        assert!(fills(&report["training"]) > 0, "{name} never traded");
        let net = |split: &Value| split["qualification_net_pnl"].to_string();
        let folds: Vec<_> = report["folds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fold| (fills(fold), net(fold)))
            .collect();
        eprintln!(
            "{name}: {elapsed:.2?} capital {} training fills {} test fills {} net {} folds {folds:?}",
            manifest.capital,
            fills(&report["training"]),
            fills(&report["test"]),
            net(&report["test"]),
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires NIVRA_ARCHIVE_TEST_URL and a built nivra"]
fn revised_archive_changes_identity_and_next_open_fills_across_folds() -> crate::runtime::Result<()>
{
    use nivra_core::autoresearch::{ExperimentIdentity, qualification};
    use nivra_core::time::ist_midnight_ms;
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir()?;
    let (mut c, cfg) = loop_config(dir.path(), |_| {});
    let archive = crate::runtime::market_archive::test_settings(dir.path())?;
    c.market_archive = Some(archive.clone());
    let window = seed_qualification_bars(&c)?;
    let snapshot = super::jobs::read_snapshot(&c, None, &window)?.1;
    let mut db = crate::runtime::market_archive::connect(&archive)?;
    let (_, candidate) = super::jobs::loop_settings(&c, &cfg)?;
    let date = |s: &str| ist_midnight_ms(s.parse().unwrap());
    let last = [date("2026-08-31"), date("2026-09-30"), date("2026-10-30")];
    let mut request = crate::runtime::harness::research::bar_request(
        &archive,
        window.clone(),
        nivra_store::research_jobs::BacktestWindows {
            training_from_ms: date("2025-12-01"),
            training_to_ms: date("2026-08-01") - 1,
            selection_from_ms: date("2026-08-01"),
            selection_to_ms: date("2026-11-01") - 1,
        },
        c.sleeves.cash.capital,
        c.paper_costs.clone().unwrap(),
        json!({"last":last,"first":date("2025-12-01")}),
        &candidate,
    )
    .unwrap();
    request.qualification = Some(nivra_research::archive_bars::Qualification {
        snapshot: snapshot.clone(),
        fold_boundaries_ms: Some([date("2026-09-01"), date("2026-10-01")]),
        embargo_sessions: 0,
    });
    // The terminal high looks profitable only if a fill can use the same
    // bar. A signal on the fold's last bar fills at the next observed open in
    // the shared test book, never on the signal bar itself.
    let source = r#"function on_bars(at_ms, _, bars, _, params)
        if table.find(params.last, at_ms) and bars.high_paise[1] > bars.open_paise[1] then
            return { { id = bars.id[1], units = 1 } }
        end
        return {}
    end"#;
    let worker = crate::runtime::harness::research::worker_program()?;
    let run =
        |db: &mut nivra_store::market_archive::ArchiveClient| -> crate::runtime::Result<Value> {
            Ok(serde_json::from_slice(&nivra_research::archive_bars::run(
                &request,
                source,
                &worker,
                db,
                std::time::Duration::from_secs(30),
            )?)?)
        };
    let result = run(&mut db)?;
    let resets = result["book_resets"].as_array().unwrap();
    assert_eq!(resets.len(), 2, "{result}");
    assert_eq!(resets[0]["split"], "training", "{result}");
    assert_eq!(resets[1]["split"], "test", "{result}");
    assert_eq!(result["test"]["signals"], 1, "{result}");
    assert_eq!(result["test"]["fills"], 0, "{result}");
    assert_eq!(result["test"]["unfilled_signals"], 1, "{result}");
    let fold_results = result["folds"].as_array().unwrap();
    // The August signal fills at the first September open. The September
    // signal is refused because that carried position is still held.
    assert_eq!(fold_results[0]["signals"], 1, "{result}");
    assert_eq!(fold_results[0]["fills"], 1, "{result}");
    assert_eq!(fold_results[0]["unfilled_signals"], 1, "{result}");
    assert_eq!(fold_results[1]["signals"], 1, "{result}");
    assert_eq!(fold_results[1]["fills"], 0, "{result}");
    assert_eq!(fold_results[1]["rejected_signals"], 1, "{result}");
    assert_eq!(fold_results[1]["unfilled_signals"], 1, "{result}");
    // The strategy must receive the same boundary. It signals once per
    // reset, which is impossible when the runtime keeps its holdings to
    // itself or carries the strategy book across a fresh Rust book.
    let reset_source = r#"function on_bars(_, _, bars, execution)
        return if execution.reset then { { id = bars.id[1], units = 1 } } else {}
    end"#;
    let reset_report: Value = serde_json::from_slice(&nivra_research::archive_bars::run(
        &request,
        reset_source,
        &worker,
        &mut db,
        std::time::Duration::from_secs(30),
    )?)?;
    assert_eq!(reset_report["training"]["signals"], 1, "{reset_report}");
    assert_eq!(reset_report["test"]["signals"], 1, "{reset_report}");
    assert!(
        reset_report["folds"]
            .as_array()
            .unwrap()
            .iter()
            .all(|fold| fold["signals"] == 0),
        "{reset_report}"
    );
    // A strategy that believes its refused buy filled must not keep the
    // phantom. Without the trusted book it never retries; with it, the empty
    // held set at the next batch prompts one affordable buy.
    let phantom_source = r#"function on_bars(at_ms, _, bars, execution, params, state)
        if at_ms == params.first then
            state.phantom = true
            return { { id = bars.id[1], units = 1000000 } }
        end
        if state.phantom and not state.retried and next(execution.held) == nil then
            state.retried = true
            return { { id = bars.id[1], units = 1 } }
        end
        return {}
    end"#;
    let phantom_report: Value = serde_json::from_slice(&nivra_research::archive_bars::run(
        &request,
        phantom_source,
        &worker,
        &mut db,
        std::time::Duration::from_secs(30),
    )?)?;
    assert_eq!(
        phantom_report["training"]["fills"],
        json!(1),
        "{phantom_report}"
    );
    assert_eq!(
        phantom_report["training"]["holdings_total"],
        json!(1),
        "{phantom_report}"
    );
    assert_eq!(
        phantom_report["training"]["reconciliation"]["unmatched_fills"],
        json!(0),
        "{phantom_report}"
    );
    let mut parts = vec![result["test"].clone()];
    parts.extend(result["folds"].as_array().unwrap().clone());
    let folds: Vec<qualification::Fold> = parts
        .into_iter()
        .map(serde_json::from_value)
        .collect::<std::result::Result<_, _>>()?;
    let score = qualification::pooled(&folds)?;
    assert!(score.net_pnl > Amount::ZERO, "{result}");
    let paired = qualification::paired(&folds, None, request.capital)?;
    assert_eq!(paired.expect("three folds").wins, 1, "{result}");
    // The archive is append-only, so a correction is a new observation row.
    // A later backfill inside the frozen window changes the input digest.
    let key = window.instruments.as_ref().unwrap()[0].clone();
    let receipt: i64 = db
        .query_one(
            "INSERT INTO receipts(kind, requested_ms, received_ms, sha256, body)
             VALUES(2, 1, 1, $1, $1) RETURNING id",
            &[&Sha256::digest(format!("{key}-backfill").as_bytes()).as_slice()],
        )?
        .get(0);
    db.execute(
        "INSERT INTO daily_bars(instrument_id, day, o, h, l, c, volume, oi, receipt_id)
         SELECT id, '2025-12-15', 10000, 20000, 10000, 18000, 10000, 0, $2
         FROM instruments WHERE key=$1",
        &[&key, &receipt],
    )?;
    let revised = super::jobs::read_snapshot(&c, None, &window)?.1;
    let identity = |digest: &str| {
        ExperimentIdentity {
            stage: Stage::Bars,
            abi: nivra_research::archive_bars::ABI,
            source_sha256: "same-source",
            params_sha256: "same-params",
            manifest_sha256: digest,
            runner_sha256: "same-runner",
        }
        .key()
    };
    assert_ne!(
        identity(&snapshot.ordered_sha256),
        identity(&revised.ordered_sha256)
    );
    assert_eq!(run(&mut db)?["reason"], "archive_bars_snapshot_changed");
    Ok(())
}

struct Run<'a> {
    c: &'a Config,
    cfg: &'a PlannerConfig,
    now: &'a dyn Fn() -> i64,
    jobs: &'a mut ScriptedJobs,
    tape: bool,
}

fn run_step(runner: &mut LaneRunner<'_>, run: &mut Run<'_>) -> StepReport {
    let mut context = context("5000");
    let tape = run.tape;
    let mut covers = |_| Ok(tape);
    step(&mut Step {
        c: run.c,
        cfg: run.cfg,
        owner: "test:1",
        clock: run.now,
        turns: &mut RunnerTurns {
            runner,
            context: &mut context,
        },
        jobs: run.jobs,
        stop: &|| false,
        tape: &mut covers,
        trading_today: false,
        sealed_today: false,
        last_sealed: "2026-11-26".parse().unwrap(),
    })
    .unwrap()
}

fn brief(turn: &Value) -> Value {
    serde_json::from_str(turn["brief"].as_str().unwrap()).unwrap()
}

fn names(turn: &Value) -> Vec<String> {
    turn["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn two_dated_books_share_scripts_reviewed_skills_and_losing_experiments() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let loop_settings = cfg.autoresearch.as_ref().unwrap();
    let manifest =
        super::jobs::campaign_manifest(&c, &cfg, loop_settings, "2026-11-26".parse().unwrap())
            .unwrap();
    open(&c)
        .unwrap()
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: &loop_settings.campaign.name,
            segment: super::SEGMENT,
            manifest: &serde_json::to_vec(&manifest).unwrap(),
            development_from: manifest.window.from,
            development_to: manifest.window.to,
            selection_from: "2026-08-01".parse().unwrap(),
            trial_cap: loop_settings.campaign.trial_cap,
            now: ist("2026-11-26", 16, 0),
        })
        .unwrap();
    let day1 = book(&c, "2026-11-26");
    // Yesterday's book workspace: a note and a skill written in-book.
    let old = day1.directory.join("workspace");
    for (path, text) in [
        ("notes/legacy.md", "gap fade lost to costs\n"),
        (
            "skills/fold-check/SKILL.md",
            "---\nname: fold-check\ndescription: Check every fold before trusting a score.\n---\nRun each fold.\n",
        ),
    ] {
        std::fs::create_dir_all(old.join(path).parent().unwrap()).unwrap();
        std::fs::write(old.join(path), text).unwrap();
    }
    let now = Arc::new(AtomicI64::new(ist("2026-11-26", 21, 0)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    let agent_settings = settings(100, 10.0);
    let (client, peer) = connect(|peer| {
        // Day 1: the imported draft goes to a review-lane turn first.
        let (id, turn) = peer.turn();
        assert_eq!(turn["lane"], "review");
        assert_eq!(names(&turn), ["research_history", "skill_verdict"]);
        let draft = brief(&turn)["drafts"][0].clone();
        assert_eq!(draft["name"], "fold-check");
        let verdict = peer.call(&id, "skill_verdict", json!({"name":"fold-check","digest":draft["digest"],
            "approve":true,"reason":"A reproducible procedure inside the research tools.","finding_ids":[]}));
        assert_eq!(verdict["ok"], true, "{verdict}");
        peer.finish(&id, "ok", "approved", 1, 0.01);
        // Day 2: an ordinary research turn reads yesterday's memory.
        let (id, turn) = peer.turn();
        let history = peer.call(
            &id,
            "research_history",
            json!({"family":null,"mechanism":null,
            "parent_experiment_id":null,"before_id":null,"limit":null}),
        );
        let workspace = turn["native_tools"]["cwd"].as_str().unwrap();
        let read = |path: &str| std::fs::read_to_string(Path::new(workspace).join(path));
        let skill_state = (
            read("skills/fold-check/SKILL.md").unwrap(),
            read("skills/regime-gate/SKILL.md").is_err(),
        );
        peer.finish(&id, "ok", "done", 1, 0.01);
        (turn, history, skill_state)
    });
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &day1, &cfg, &clock);
        let reviewed = run_step(
            &mut runner,
            &mut Run {
                c: &day1,
                cfg: &cfg,
                now: &clock,
                jobs: &mut jobs,
                tape: true,
            },
        );
        assert_eq!(reviewed.state, "skills_reviewed", "{reviewed:?}");
    }
    let research = WorkspaceRoot::research(&day1, &cfg).unwrap();
    let skills_dir = research.path().join("skills");
    assert!(skills_dir.join("fold-check/SKILL.md").is_file());
    // A new draft is staged for review and stays out of discovery.
    let workspace_settings = cfg.workspace.as_ref().unwrap();
    workspace::execute_in_root(
        &research,
        workspace_settings,
        WorkspaceScope::ResearchSandbox,
        WorkspaceOp::Write {
            path: "skills-proposed/regime-gate/SKILL.md".into(),
            text: "---\nname: regime-gate\ndescription: Skip range days.\n---\n".into(),
        },
    )
    .unwrap();
    let mut store = open(&day1).unwrap();
    skills::stage_proposals(research.path(), &mut store, 1).unwrap();
    skills::materialize(research.path(), &store).unwrap();
    assert!(!skills_dir.join("regime-gate").exists());
    assert_eq!(store.skills(Some("proposed")).unwrap().len(), 1);
    // Research can write `skills/` with its own tools. The next lane turn
    // loads the approved revisions anyway.
    std::fs::write(skills_dir.join("fold-check/SKILL.md"), "rewritten").unwrap();
    std::fs::write(skills_dir.join("fold-check/extra.py"), "print(1)").unwrap();
    std::fs::create_dir(skills_dir.join("regime-gate")).unwrap();
    std::fs::write(skills_dir.join("regime-gate/SKILL.md"), "unreviewed").unwrap();
    std::fs::write(skills_dir.join("regime-gate/notes.md"), "unreviewed").unwrap();
    std::os::unix::fs::symlink(&old, skills_dir.join("linked")).unwrap();
    // Day 1 also records a losing experiment.
    let campaign = store.campaign("bars-v2").unwrap().unwrap();
    let (idea, _) = store
        .record_idea(&NewIdea {
            campaign_id: Some(campaign.id),
            origin_request_key: None,
            family: "reversal",
            regime: Regime::Range,
            mechanism: "gap fade at the open",
            hypothesis: "Opening gaps fade by the close",
            falsifier: "Net after costs below cash",
            comparator: "cash",
            parent_experiment_id: None,
            now: 2,
        })
        .unwrap();
    let blob = store.put_object(b"source").unwrap();
    let Reserved::New(_, attempt) = store
        .reserve(&Submission {
            campaign_id: campaign.id,
            idea_id: idea.id,
            stage: Stage::Bars,
            quote_window: None,
            source_path: "strategies/gap_fade/draft.luau",
            source_blob: &blob,
            params_blob: &blob,
            manifest_blob: &campaign.manifest_digest,
            evaluator_digest: nivra_core::autoresearch::EVALUATOR,
            experiment_key: &"e".repeat(64),
            lease_generation: 1,
            deadline_ms: 0,
            day: "2026-11-26".parse().unwrap(),
            limits: cfg.autoresearch.as_ref().unwrap().day_limits(),
            now: 3,
        })
        .unwrap()
    else {
        panic!("reserved");
    };
    let score = Score {
        net_pnl: Amount::from_integer(-30),
        max_drawdown_bps: 90,
        closed_trades: 14,
        open_positions: 0,
    };
    let rule = Rule {
        max_drawdown_bps: 300,
        require_flat: false,
    };
    let generation = store
        .acquire_lease(super::LEASE, "test:1", 1, 4, 1_000, &|_| true)
        .unwrap()
        .unwrap()
        .generation;
    store
        .finish(
            attempt.id,
            generation,
            &Outcome::Scored {
                decision: keep(&score, &[Comparator::Cash], rule),
                score,
                report_blob: blob.clone(),
            },
            4,
        )
        .unwrap();
    store.release_lease(super::LEASE, "test:1").unwrap();
    drop(store);

    // Day 2: a new dated book resolves the same workspace, skill and loser.
    let day2 = book(&c, "2026-11-27");
    assert_eq!(WorkspaceRoot::research(&day2, &cfg).unwrap(), research);
    let history = execute(
        &day2,
        &cfg,
        None,
        MemoryOp::History(
            serde_json::from_value::<HistoryArgs>(json!({"family":"reversal",
            "mechanism":null,"parent_experiment_id":null,"before_id":null,"limit":null}))
            .unwrap(),
        ),
        5,
        &|| false,
    )
    .unwrap();
    assert_eq!(history["history"]["experiments"][0]["verdict"], "reject");
    assert_eq!(history["history"]["skills"][0]["name"], "fold-check");
    let mut closed = cfg.clone();
    closed.autoresearch.as_mut().unwrap().family_stall = 1;
    let new_idea = super::parse_tool("idea_record", json!({"family":"reversal","regime":"range",
        "mechanism":"gap fade with narrower stops","hypothesis":"Price returns to yesterday's close",
        "falsifier":"Net after costs is negative","comparator":"cash","parent_experiment_id":null})).unwrap();
    assert_eq!(
        execute(&day2, &closed, None, new_idea, 5, &|| false)
            .unwrap_err()
            .to_string(),
        "research_family_closed"
    );

    let slot = crate::runtime::harness::research::compute_slot(&day1)
        .unwrap()
        .unwrap();
    assert!(
        crate::runtime::harness::research::compute_slot(&day2)
            .unwrap()
            .is_none()
    );
    drop(slot);
    assert!(
        crate::runtime::harness::research::compute_slot(&day2)
            .unwrap()
            .is_some()
    );
    now.store(ist("2026-11-27", 10, 0), Ordering::SeqCst);
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &day2, &cfg, &clock);
        runner
            .turn(
                Lane::Research,
                json!({"kind":"test"}),
                json!("brief"),
                &mut context("5000"),
            )
            .unwrap();
    }
    let (turn, history, workspace) = peer.join().unwrap();
    // pi discovers skills from the persistent research workspace.
    assert_eq!(
        turn["session"]["skills_dir"],
        skills_dir.to_string_lossy().as_ref()
    );
    assert_eq!(history["ok"], true, "{history}");
    assert!(
        history["output"]["history"]["experiments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["verdict"] == "reject")
    );
    let (approved, unapproved_gone) = workspace;
    assert!(approved.contains("Check every fold"), "{approved}");
    assert!(unapproved_gone);
    assert!(
        !skills_dir.join("linked").exists() && !skills_dir.join("fold-check/extra.py").exists()
    );
    // Shipped skill names keep precedence: the reserved list is the shipped set.
    let mut shipped: Vec<String> =
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../agent/skills"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
    shipped.sort();
    assert_eq!(shipped, skills::SHIPPED);
    // The old book is untouched and its note was imported once.
    assert!(old.join("notes/legacy.md").is_file());
    assert!(
        research
            .path()
            .join("notes/imported/2026-11-26/legacy.md")
            .is_file()
    );
}

#[test]
fn a_loop_job_yields_to_any_other_holder_of_the_shared_compute_slot() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let held = crate::runtime::harness::research::compute_slot(&c)
        .unwrap()
        .expect("first slot holder");
    let mut jobs = super::jobs::QueueJobs::new(&c, &cfg).unwrap();
    assert_eq!(jobs.run("unused-task", 1, &|| false).unwrap(), JobEnd::Busy);
    drop(held);
    let mut jobs = super::jobs::QueueJobs::new(&c, &cfg).unwrap();
    // The slot is free now; the queue itself has no such task.
    assert!(matches!(
        jobs.run("unused-task", 1, &|| false).unwrap(),
        JobEnd::Failed(_)
    ));
}

#[test]
#[ignore = "requires NIVRA_ARCHIVE_TEST_URL for frozen bar identity"]
fn after_the_seal_one_idea_runs_one_job_to_a_verdict_under_budget_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut cfg) = loop_config(dir.path(), |s| {
        s.day.usd = 1.0;
        s.turn.usd = 0.4;
    });
    c.market_archive = Some(crate::runtime::market_archive::test_settings(dir.path()).unwrap());
    let window = seed_qualification_bars(&c).unwrap();
    let snapshot = super::jobs::read_snapshot(&c, None, &window).unwrap().1;
    cfg.autoresearch.as_mut().unwrap().campaign.instruments = window.instruments;
    let now = Arc::new(AtomicI64::new(ist("2026-11-27", 23, 40)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    // Debug builds hash the worker image on each admission; the loop's own
    // 120 s turn ceiling is the bound this test exercises, not the fixture's.
    let mut agent_settings = settings(100, 10.0);
    for lane in agent_settings.lanes.values_mut() {
        lane.turn_timeout_ms = 120_000;
    }
    let source = "function on_bars() return {} end\n";
    let (client, peer) = connect(move |peer| {
        let (id, turn) = peer.turn();
        assert_eq!(
            names(&turn),
            [
                "research_history",
                "shadow_status",
                "idea_record",
                "backtest"
            ]
        );
        assert_eq!(brief(&turn)["kind"], "autoresearch_proposal");
        assert_eq!(brief(&turn)["slot"], "new_family");
        let idea = peer.call(&id, "idea_record", json!({"family":"breakout","regime":"trend",
            "mechanism":"volume breakout above the 20 day high","hypothesis":"Breakouts on volume continue",
            "falsifier":"Net after costs below cash","comparator":"cash","parent_experiment_id":null}));
        let idea_id = idea["output"]["idea_id"].clone();
        let workspace = Path::new(turn["native_tools"]["cwd"].as_str().unwrap());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(workspace.join("strategies/breakout"))
            .unwrap();
        std::fs::write(workspace.join("strategies/breakout/draft.luau"), source).unwrap();
        let submit = json!({"idea_id":idea_id,"source_path":"strategies/breakout/draft.luau",
            "params":"{\"lookback\":20}","stage":"bars"});
        let first = peer.call(&id, "backtest", submit.clone());
        // A duplicate submission spends nothing.
        let second = peer.call(&id, "backtest", submit);
        peer.finish(&id, "ok", "submitted", 3, 0.05);
        let (id, turn) = peer.turn();
        let interpretation = brief(&turn);
        let experiment = interpretation["experiment"]["experiment_id"].clone();
        let finding = peer.call(
            &id,
            "finding_record",
            json!({"experiment_id":experiment,"kind":"positive",
            "observation":"Volume breakouts beat cash after costs","scope":"daily bars, one window",
            "limitation":"one selection window","next_test":"tighten the exit"}),
        );
        peer.finish(&id, "ok", "noted", 2, 0.7);
        // After midnight a new research day allows the next proposal.
        let (id, turn) = peer.turn();
        peer.finish(&id, "ok", "nothing new", 1, 0.01);
        (first, second, interpretation, finding, turn)
    });
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(vec![JobEnd::Stopped, report("120", &snapshot)]);
    let mut states = Vec::new();
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        let mut run = Run {
            c: &c,
            cfg: &cfg,
            now: &clock,
            jobs: &mut jobs,
            tape: false,
        };
        let waiting = run_step(&mut runner, &mut run);
        assert_eq!(waiting.reason.as_deref(), Some("waiting_for_tape"));
        run.tape = true;
        // proposed, preempted, retrying, queued (the restart adopts the
        // queued job), scored, interpreted, then the day's money is spent.
        for _ in 0..7 {
            let report = run_step(&mut runner, &mut run);
            states.push(report.reason.clone().unwrap_or(report.state.into()));
        }
        now.store(ist("2026-11-28", 0, 5), Ordering::SeqCst);
        let report = run_step(&mut runner, &mut run);
        states.push(report.reason.clone().unwrap_or(report.state.into()));
    }
    assert_eq!(
        states,
        [
            "proposed",
            "preempted",
            "retrying",
            "queued",
            "scored",
            "interpreted",
            "day_usd_exhausted",
            "proposed"
        ]
    );
    let (first, second, interpretation, finding, last) = peer.join().unwrap();
    assert_eq!(first["output"]["status"], "queued", "{first}");
    assert_eq!(second["output"]["status"], "duplicate", "{second}");
    assert_eq!(interpretation["experiment"]["verdict"], "keep");
    assert_eq!(finding["ok"], true, "{finding}");
    // The next brief carries the kept incumbent; trial 2 takes the cycle's
    // next open slot (no failure to revisit yet).
    let next = brief(&last);
    assert_eq!(next["incumbents"][0]["verdict"], "keep");
    assert_eq!(next["campaign"]["trials_used"], 1);
    assert_eq!(next["slot"], "new_family");
    // A kept bar incumbent without a confirmed finalist waits on qualification.
    assert_eq!(
        super::coordinator::status(&c, &cfg, now.load(Ordering::SeqCst))["promotion_blocker"],
        "qualification"
    );

    let store = open(&c).unwrap();
    let campaign = store.campaign("bars-v2").unwrap().unwrap();
    let turns = std::fs::read_to_string(c.directory.join("model/agent/turns.ndjson")).unwrap();
    let budgets = turns
        .lines()
        .map(|line| {
            let turn: Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                turn["scope"],
                json!({"kind":"campaign","campaign_id":campaign.id})
            );
            assert_eq!(turn["budget_left"]["basis"], "research_day");
            turn["budget_left"]["cost_left_usd"].as_f64().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(budgets, [0.95, 0.25, 0.99]);
    assert_eq!(
        store.trials(campaign.id).unwrap(),
        1,
        "one trial per variant"
    );
    let experiment = store.recent_experiments(campaign.id, 1).unwrap().remove(0);
    let attempt = store.attempt(experiment.id).unwrap().unwrap();
    assert_eq!(
        (attempt.attempt_no, attempt.state.as_str()),
        (2, "succeeded")
    );
    // The host mirrors the experiment and its scored state into the workspace.
    let mirrored = WorkspaceRoot::research(&c, &cfg)
        .unwrap()
        .path()
        .join(format!("experiments/bars-v2/{:04}", experiment.ordinal));
    assert_eq!(
        std::fs::read_to_string(mirrored.join("source.luau")).unwrap(),
        source
    );
    let record: Value =
        serde_json::from_slice(&std::fs::read(mirrored.join("experiment.json")).unwrap()).unwrap();
    assert_eq!(record["verdict"], "keep", "{record}");
    assert_eq!(record["source_path"], "strategies/breakout/draft.luau");
    // The restarted attempt bound the job already queued: no second job.
    let (research, _) = super::jobs::loop_settings(&c, &cfg).unwrap();
    let mut queue = crate::runtime::harness::research::open_queue(
        &research,
        &research_root(&c).unwrap(),
        false,
    )
    .unwrap();
    let task_id = super::jobs::task_id(&store, &experiment).unwrap();
    let task = nivra_store::research_jobs::latest_scoped(&mut queue, &task_id)
        .unwrap()
        .unwrap();
    assert_eq!(task.spec.revision, 1);
    assert_eq!(attempt.job_id.as_deref(), Some(task_id.as_str()));
    // Each call was charged once; the reservation settled to actual usage.
    let day = store.day_spend("2026-11-27".parse().unwrap()).unwrap();
    assert_eq!(
        (day.variants, day.turns, day.calls, day.usd_micros),
        (1, 2, 5, usd_micros(0.75))
    );
    assert_eq!(
        store
            .day_spend("2026-11-28".parse().unwrap())
            .unwrap()
            .turns,
        1
    );
    // Bars evidence never registers a library entry.
    let entries = c
        .sessions_root
        .as_ref()
        .unwrap()
        .join("strategy-library/entries");
    assert!(std::fs::read_dir(&entries).map_or(true, |mut dir| dir.next().is_none()));
}

#[test]
fn previous_tape_fallback_is_bounded_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let clock = || ist("2026-11-28", 12, 0);
    let agent_settings = settings(100, 10.0);

    // Case 1: Nothing archived within 5 trading sessions before 2026-11-27
    // (2026-11-24 is an NSE holiday, so 2026-11-18 is 6 trading sessions back)
    // -> stays waiting_for_tape.
    let (client, peer) = connect(|_| {});
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        let mut ctx = context("5000");
        let mut covers = |day: NaiveDate| Ok(day <= "2026-11-18".parse::<NaiveDate>().unwrap());
        let report = step(&mut Step {
            c: &c,
            cfg: &cfg,
            owner: "test:1",
            clock: &clock,
            turns: &mut RunnerTurns {
                runner: &mut runner,
                context: &mut ctx,
            },
            jobs: &mut jobs,
            stop: &|| false,
            tape: &mut covers,
            trading_today: false,
            sealed_today: false,
            last_sealed: "2026-11-27".parse().unwrap(),
        })
        .unwrap();
        assert_eq!(report.state, "waiting");
        assert_eq!(report.reason.as_deref(), Some("waiting_for_tape"));
        let name = &cfg.autoresearch.as_ref().unwrap().campaign.name;
        assert!(open(&c).unwrap().campaign(name).unwrap().is_none());
        // Why the loop waited stays readable after later steps overwrite the state.
        let journal =
            std::fs::read_to_string(super::research_root(&c).unwrap().join("loop.ndjson")).unwrap();
        let line: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(line["report"]["reason"], "waiting_for_tape");
    }
    peer.join().unwrap();

    // Case 2: resolve_tape skips missing 2026-11-27 (and holiday 2026-11-24)
    // within 5 trading sessions to return 2026-11-26, and stops at 6 sessions.
    let last_sealed: NaiveDate = "2026-11-27".parse().unwrap();
    let mut only_old = |day: NaiveDate| Ok(day <= "2026-11-18".parse::<NaiveDate>().unwrap());
    assert_eq!(
        super::coordinator::resolve_tape(&c, last_sealed, &mut only_old).unwrap(),
        None
    );
    let mut prev_ok = |day: NaiveDate| Ok(day <= "2026-11-26".parse::<NaiveDate>().unwrap());
    assert_eq!(
        super::coordinator::resolve_tape(&c, last_sealed, &mut prev_ok).unwrap(),
        Some("2026-11-26".parse().unwrap())
    );

    // Case 3: A campaign frozen on 2026-10-31 is current while last_sealed is
    // 2026-11-27, and reports using_previous_tape once last_sealed enters Dec.
    let loop_settings = cfg.autoresearch.as_ref().unwrap();
    let manifest =
        super::jobs::campaign_manifest(&c, &cfg, loop_settings, "2026-11-26".parse().unwrap())
            .unwrap();
    open(&c)
        .unwrap()
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: &loop_settings.campaign.name,
            segment: super::SEGMENT,
            manifest: &serde_json::to_vec(&manifest).unwrap(),
            development_from: manifest.window.from,
            development_to: manifest.window.to,
            selection_from: "2026-08-01".parse().unwrap(),
            trial_cap: loop_settings.campaign.trial_cap,
            now: ist("2026-11-26", 16, 0),
        })
        .unwrap();

    let dec_clock = || ist("2026-12-02", 12, 0);
    let (client, peer) = connect(|peer| {
        let (id, turn) = peer.turn();
        assert_eq!(
            brief(&turn)["campaign"]["development_to"],
            json!("2026-10-31")
        );
        peer.finish(&id, "ok", "done", 1, 0.01);
    });
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &dec_clock);
        let mut ctx = context("5000");
        let mut covers = |_: NaiveDate| Ok(true);
        let report = step(&mut Step {
            c: &c,
            cfg: &cfg,
            owner: "test:1",
            clock: &dec_clock,
            turns: &mut RunnerTurns {
                runner: &mut runner,
                context: &mut ctx,
            },
            jobs: &mut jobs,
            stop: &|| false,
            tape: &mut covers,
            trading_today: false,
            sealed_today: false,
            last_sealed: "2026-12-01".parse().unwrap(),
        })
        .unwrap();
        assert_eq!(report.state, "proposed");
        let report_json = serde_json::to_value(&report).unwrap();
        assert_eq!(report_json["tape_state"], json!("using_previous_tape"));
        assert_eq!(report_json["tape_session"], json!("2026-10-31"));
        let status_json = super::coordinator::status(&c, &cfg, dec_clock());
        assert_eq!(status_json["tape_state"], json!("using_previous_tape"));
        assert_eq!(status_json["tape_session"], json!("2026-10-31"));
        assert_eq!(
            status_json["campaign"]["development_to"],
            json!("2026-10-31")
        );
    }
    peer.join().unwrap();
}

#[test]
#[ignore = "requires NIVRA_ARCHIVE_TEST_URL and a built nivra"]
fn confirmation_reads_real_bars_once_and_keeps_only_the_sealed_verdict()
-> crate::runtime::Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut c, mut cfg) = loop_config(dir.path(), |_| {});
    c.market_archive = Some(crate::runtime::market_archive::test_settings(dir.path())?);
    let window = seed_qualification_bars(&c)?;
    let settings = cfg.autoresearch.as_mut().unwrap();
    settings.campaign.instruments = window.instruments;
    let settings = settings.clone();
    let mut store = open(&c)?;
    let mut manifest = super::jobs::campaign_manifest(&c, &cfg, &settings, "2026-07-31".parse()?)?;
    manifest.snapshot = Some(super::jobs::read_snapshot(&c, None, &manifest.window)?.1);
    let campaign = store.ensure_campaign(&nivra_store::research_memory::NewCampaign {
        name: &settings.campaign.name,
        segment: super::SEGMENT,
        manifest: &serde_json::to_vec(&manifest)?,
        development_from: manifest.window.from,
        development_to: manifest.window.to,
        selection_from: "2026-05-01".parse()?,
        trial_cap: settings.campaign.trial_cap,
        now: 1,
    })?;
    let (idea, _) = store.record_idea(&NewIdea {
        campaign_id: Some(campaign.id),
        origin_request_key: None,
        family: "trend",
        regime: Regime::Trend,
        mechanism: "No orders during confirmation",
        hypothesis: "A bad finalist cannot borrow its discovery result",
        falsifier: "Confirmation must earn positive P&L",
        comparator: "cash",
        parent_experiment_id: None,
        now: 2,
    })?;
    let source_blob = store.put_object(b"function on_bars() return {} end")?;
    let params_blob = store.put_object(b"{}")?;
    let generation = store
        .acquire_lease(super::LEASE, "test", 1, 3, 1000, &|_| true)?
        .unwrap()
        .generation;
    let Reserved::New(finalist, attempt) = store.reserve(&Submission {
        campaign_id: campaign.id,
        idea_id: idea.id,
        stage: Stage::Bars,
        quote_window: None,
        source_path: "strategies/finalist/draft.luau",
        source_blob: &source_blob,
        params_blob: &params_blob,
        manifest_blob: &campaign.manifest_digest,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: &"a".repeat(64),
        lease_generation: generation,
        deadline_ms: 5000,
        day: "2026-07-31".parse()?,
        limits: settings.day_limits(),
        now: 4,
    })?
    else {
        panic!("finalist fixture did not reserve");
    };
    let score = Score {
        net_pnl: Amount::from_integer(10),
        max_drawdown_bps: 5,
        closed_trades: 3,
        open_positions: 0,
    };
    let decision = keep(
        &score,
        &[Comparator::Cash],
        Rule {
            max_drawdown_bps: 300,
            require_flat: true,
        },
    );
    store.finish(
        attempt.id,
        generation,
        &Outcome::Scored {
            score,
            decision,
            report_blob: source_blob.clone(),
        },
        5,
    )?;
    assert!(store.freeze_finalist(
        campaign.id,
        finalist.id,
        "2026-08-01".parse()?,
        "2026-09-30".parse()?
    )?);
    let now = ist("2026-10-01", 20, 0);
    let through = "2026-10-01".parse()?;
    let confirm = |c: &Config, store: &mut nivra_store::research_memory::Store| {
        super::qualification::advance(c, &cfg, store, &campaign, through, now, &|| false)
    };
    assert_eq!(confirm(&c, &mut store)?, "holdout_finished");
    let sealed = store.holdout(campaign.id)?.unwrap();
    assert_eq!(sealed.verdict.as_deref(), Some("reject"), "{sealed:?}");
    let report: Value = serde_json::from_slice(&store.object(sealed.evidence.as_ref().unwrap())?)?;
    assert_eq!(report["reason"], "net_not_positive");
    assert_eq!(report["confirmation_mode"], "future_months");
    assert!(report["scored_dates"].as_u64().unwrap() > 30);
    drop(store);
    c.market_archive = None;
    let mut store = open(&c)?;
    assert_eq!(confirm(&c, &mut store)?, "holdout_finished");
    assert_eq!(store.holdout(campaign.id)?, Some(sealed));
    assert!(!crate::runtime::strategy_library::root(&c)?.exists());
    Ok(())
}

#[test]
fn a_met_goal_confirms_a_passed_finalist_translates_and_a_pinned_rerun_survives_a_crash() {
    use super::coordinator::Progress;
    use super::settings::PaperHoldoutMode;
    let at = |trials, goal_met| Progress {
        trials,
        cap: 60,
        goal_met,
    };
    // A goal met early still confirms its finalist instead of idling.
    assert!(at(2, true).qualifies() && !at(2, false).qualifies() && at(59, false).qualifies());
    let gate = |trials, goal_met, state, translated| {
        at(trials, goal_met).after_qualification(state, translated)
    };
    assert_eq!(
        gate(2, true, "research_compute_busy", false),
        Some("research_compute_busy")
    );
    // A passed finalist translates past a spent cap, within its allowance.
    assert_eq!(gate(60, false, "holdout_passed", false), None);
    assert_eq!(
        gate(63, false, "holdout_passed", false),
        Some("trial_allowance_spent")
    );
    assert_eq!(gate(2, true, "holdout_passed", false), None);
    assert_eq!(gate(2, true, "holdout_passed", true), Some("goal_achieved"));
    assert_eq!(
        gate(2, true, "holdout_finished", false),
        Some("goal_achieved")
    );
    assert_eq!(
        gate(30, false, "holdout_finished", false),
        Some("holdout_finished")
    );
    assert_eq!(
        gate(60, false, "qualification_no_finalist", false),
        Some("trial_allowance_spent")
    );
    // A crash between opening and finishing a confirmation burns it, unless
    // it reads the selection window of a pinned release.
    for (mode, pinned, reruns) in [
        (PaperHoldoutMode::SelectionWindow, true, true),
        (PaperHoldoutMode::SelectionWindow, false, false),
        (PaperHoldoutMode::FutureMonths, true, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (c, mut cfg) = loop_config(dir.path(), |s| s.paper_holdout = mode);
        let settings = cfg.autoresearch.clone().unwrap();
        let mut manifest =
            super::jobs::campaign_manifest(&c, &cfg, &settings, "2026-10-31".parse().unwrap())
                .unwrap();
        manifest.release = pinned
            .then(|| nivra_store::market_archive::ReleaseRef::pinned("nse_daily", "a".repeat(64)));
        manifest.snapshot = Some(snapshot_of(&campaign_calendar_days(&c)));
        let selection_from = nivra_core::time::ist_date(manifest.splits.selection_from_ms);
        let mut store = open(&c).unwrap();
        let campaign = store
            .ensure_campaign(&nivra_store::research_memory::NewCampaign {
                name: &settings.campaign.name,
                segment: super::SEGMENT,
                manifest: &serde_json::to_vec(&manifest).unwrap(),
                development_from: manifest.window.from,
                development_to: manifest.window.to,
                selection_from,
                trial_cap: settings.campaign.trial_cap,
                now: 1,
            })
            .unwrap();
        let (idea, _) = store
            .record_idea(&NewIdea {
                campaign_id: Some(campaign.id),
                origin_request_key: None,
                family: "trend",
                regime: Regime::Trend,
                mechanism: "Confirmation reruns on a frozen release",
                hypothesis: "A restart never decides a confirmation",
                falsifier: "Confirmation must earn positive P&L",
                comparator: "cash",
                parent_experiment_id: None,
                now: 2,
            })
            .unwrap();
        let blob = store.put_object(b"{}").unwrap();
        let generation = store
            .acquire_lease(super::LEASE, "test", 1, 3, 1000, &|_| true)
            .unwrap()
            .unwrap()
            .generation;
        let Reserved::New(finalist, attempt) = store
            .reserve(&Submission {
                campaign_id: campaign.id,
                idea_id: idea.id,
                stage: Stage::Bars,
                quote_window: None,
                source_path: "strategies/finalist/draft.luau",
                source_blob: &blob,
                params_blob: &blob,
                manifest_blob: &campaign.manifest_digest,
                evaluator_digest: nivra_core::autoresearch::EVALUATOR,
                experiment_key: &"b".repeat(64),
                lease_generation: generation,
                deadline_ms: 5000,
                day: "2026-10-31".parse().unwrap(),
                limits: settings.day_limits(),
                now: 4,
            })
            .unwrap()
        else {
            panic!("finalist fixture did not reserve");
        };
        let score = Score {
            net_pnl: Amount::from_integer(10),
            max_drawdown_bps: 5,
            closed_trades: 3,
            open_positions: 0,
        };
        let decision = keep(
            &score,
            &[Comparator::Cash],
            Rule {
                max_drawdown_bps: 300,
                require_flat: true,
            },
        );
        store
            .finish(
                attempt.id,
                generation,
                &Outcome::Scored {
                    score,
                    decision,
                    report_blob: blob.clone(),
                },
                5,
            )
            .unwrap();
        assert!(
            store
                .freeze_finalist(campaign.id, finalist.id, selection_from, manifest.window.to)
                .unwrap()
        );
        assert!(store.open_holdout_once(campaign.id).unwrap());
        // The restarted process finds the confirmation opened. With no archive
        // here, a rerun fails before reading and stays open for the next step.
        cfg.autoresearch.as_mut().unwrap().paper_holdout = mode;
        let advanced = super::qualification::advance(
            &c,
            &cfg,
            &mut store,
            &campaign,
            "2026-11-30".parse().unwrap(),
            ist("2026-12-01", 20, 0),
            &|| false,
        );
        let holdout = store.holdout(campaign.id).unwrap().unwrap();
        if reruns {
            assert_eq!(
                advanced.unwrap_err().to_string(),
                "archive_connection_failed"
            );
            assert_eq!((holdout.state.as_str(), holdout.verdict), ("opened", None));
        } else {
            assert_eq!(advanced.unwrap(), "holdout_interrupted");
            assert_eq!(
                (holdout.state.as_str(), holdout.verdict.as_deref()),
                ("retired", Some("inconclusive"))
            );
        }
    }
}

#[test]
fn day_ideas_and_findings_without_campaign_reach_history_and_proposal_brief() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let day_now = ist("2026-11-26", 11, 30);

    // During the trading day, no campaign exists yet.
    assert!(
        open(&c)
            .unwrap()
            .campaign(&cfg.autoresearch.as_ref().unwrap().campaign.name)
            .unwrap()
            .is_none()
    );
    let recorded_idea = execute(
        &c,
        &cfg,
        None,
        super::parse_tool(
            "idea_record",
            json!({
                "family":"breakout",
                "regime":"trend",
                "mechanism":"opening range breakout above first 15m high",
                "hypothesis":"Sustained morning breakouts carry through the session",
                "falsifier":"Net P&L after costs is below cash",
                "comparator":"cash",
                "parent_experiment_id":null
            }),
        )
        .unwrap(),
        day_now,
        &|| false,
    )
    .unwrap();
    let idea_id = recorded_idea["idea_id"].as_i64().unwrap();
    assert_eq!(recorded_idea["campaign_id"], Value::Null);
    assert_eq!(recorded_idea["existing"], false);

    // Day-session findings work without an experiment_id (both attached to an idea and unattached).
    let attached_finding = execute(
        &c,
        &cfg,
        None,
        super::parse_tool(
            "finding_record",
            json!({
                "experiment_id":null,
                "idea_id":idea_id,
                "kind":"inconclusive",
                "observation":"Intraday breakouts need volume confirmation",
                "scope":"NSE cash morning session",
                "limitation":"Observed on one day's tape only",
                "next_test":"Evaluate on 3-month archive bars"
            }),
        )
        .unwrap(),
        day_now + 1_000,
        &|| false,
    )
    .unwrap();
    let standalone_finding = execute(
        &c,
        &cfg,
        None,
        super::parse_tool(
            "finding_record",
            json!({
                "experiment_id":null,
                "idea_id":null,
                "kind":"negative",
                "observation":"Illiquid names fail the spread gate at the open",
                "scope":"NSE cash outer universe",
                "limitation":"Observed in live scanner snapshots",
                "next_test":"Filter out names with spread above 30 bps"
            }),
        )
        .unwrap(),
        day_now + 2_000,
        &|| false,
    )
    .unwrap();

    // research_history returns the unassigned idea and both findings before any campaign exists.
    let history = execute(
        &c,
        &cfg,
        None,
        super::parse_tool(
            "research_history",
            json!({"family":null,"mechanism":null,"parent_experiment_id":null,"before_id":null,"limit":null}),
        )
        .unwrap(),
        day_now + 3_000,
        &|| false,
    )
    .unwrap();
    assert!(
        history["history"]["ideas"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == idea_id && i["campaign_id"].is_null())
    );
    let finding_ids: Vec<i64> = history["history"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_i64().unwrap())
        .collect();
    assert!(finding_ids.contains(&attached_finding["finding_id"].as_i64().unwrap()));
    assert!(finding_ids.contains(&standalone_finding["finding_id"].as_i64().unwrap()));

    // When the overnight loop creates/resumes a campaign, research_history keeps returning
    // unassigned ideas and the proposal brief includes them.
    let loop_settings = cfg.autoresearch.as_ref().unwrap();
    let manifest =
        super::jobs::campaign_manifest(&c, &cfg, loop_settings, "2026-11-26".parse().unwrap())
            .unwrap();
    let campaign = open(&c)
        .unwrap()
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: &loop_settings.campaign.name,
            segment: super::SEGMENT,
            manifest: &serde_json::to_vec(&manifest).unwrap(),
            development_from: manifest.window.from,
            development_to: manifest.window.to,
            selection_from: "2026-08-01".parse().unwrap(),
            trial_cap: loop_settings.campaign.trial_cap,
            now: ist("2026-11-26", 16, 0),
        })
        .unwrap();

    let history_with_campaign = execute(
        &c,
        &cfg,
        None,
        super::parse_tool(
            "research_history",
            json!({"family":null,"mechanism":null,"parent_experiment_id":null,"before_id":null,"limit":null}),
        )
        .unwrap(),
        ist("2026-11-26", 16, 1),
        &|| false,
    )
    .unwrap();
    assert!(
        history_with_campaign["history"]["ideas"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == idea_id)
    );

    let night_clock = || ist("2026-11-26", 21, 0);
    let agent_settings = settings(100, 10.0);
    let (client, peer) = connect(move |peer| {
        let (id, turn) = peer.turn();
        let turn_brief = brief(&turn);
        let unassigned = turn_brief["unassigned_ideas"].as_array().unwrap();
        assert_eq!(unassigned.len(), 1);
        assert_eq!(unassigned[0]["idea_id"], idea_id);
        assert_eq!(unassigned[0]["family"], "breakout");
        assert_eq!(
            turn_brief["unassigned_findings"].as_array().unwrap().len(),
            1
        );
        // Calling idea_record with the same mechanism adopts the unassigned idea.
        let adopted = peer.call(
            &id,
            "idea_record",
            json!({
                "family":"breakout",
                "regime":"trend",
                "mechanism":"opening range breakout above first 15m high",
                "hypothesis":"Sustained morning breakouts carry through the session",
                "falsifier":"Net P&L after costs is below cash",
                "comparator":"cash",
                "parent_experiment_id":null
            }),
        );
        assert_eq!(adopted["ok"], true, "{adopted}");
        assert_eq!(adopted["output"]["idea_id"], idea_id);
        assert_eq!(adopted["output"]["campaign_id"], campaign.id);
        assert_eq!(adopted["output"]["existing"], true);
        peer.finish(&id, "ok", "adopted", 1, 0.01);
        turn_brief
    });
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &night_clock);
        let report = run_step(
            &mut runner,
            &mut Run {
                c: &c,
                cfg: &cfg,
                now: &night_clock,
                jobs: &mut jobs,
                tape: true,
            },
        );
        assert_eq!(report.state, "proposed");
    }
    peer.join().unwrap();
    assert!(open(&c).unwrap().unassigned_ideas(10).unwrap().is_empty());
}

/// The 2026-12-04 outage: the primary was out of quota and the fallback's key
/// was refused, so every turn ended in error before the model did any work.
#[test]
fn a_model_outage_backs_off_and_spends_no_research_turns_or_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let loop_settings = cfg.autoresearch.as_ref().unwrap();
    let sealed = "2026-11-26".parse().unwrap();
    let manifest = super::jobs::campaign_manifest(&c, &cfg, loop_settings, sealed).unwrap();
    open(&c)
        .unwrap()
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: &loop_settings.campaign.name,
            segment: super::SEGMENT,
            manifest: &serde_json::to_vec(&manifest).unwrap(),
            development_from: manifest.window.from,
            development_to: manifest.window.to,
            selection_from: "2026-08-01".parse().unwrap(),
            trial_cap: loop_settings.campaign.trial_cap,
            now: 1,
        })
        .unwrap();

    let start = ist("2026-11-28", 0, 28);
    let now = Arc::new(AtomicI64::new(start));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    let turn_minutes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (peer_now, peer_minutes) = (now.clone(), turn_minutes.clone());
    let (client, peer) = connect(move |peer| {
        for turn_number in 0..5 {
            let (id, turn) = peer.turn();
            let minute = (peer_now.load(Ordering::SeqCst) - start) / 60_000;
            peer_minutes.lock().unwrap().push(minute);
            if turn_number < 4 {
                peer.finish(&id, "error", "", 2, 0.0);
                continue;
            }
            // The draft that arrived during the outage is still up for review.
            let draft = brief(&turn)["drafts"][0].clone();
            peer.call(
                &id,
                "skill_verdict",
                json!({"name":"fold-check","digest":draft["digest"],"approve":true,
                    "reason":"reproducible","finding_ids":[]}),
            );
            peer.finish(&id, "ok", "approved", 1, 0.01);
        }
    });
    let agent_settings = settings(100, 10.0);
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    let mut waits = std::collections::BTreeSet::new();
    let mut last = None;
    // The controller asks again every 30 s for two and a half hours. Each step
    // gets a new runner, as after a restart.
    for step in 0..=300 {
        now.store(start + step * 30_000, Ordering::SeqCst);
        if step == 100 {
            open(&c)
                .unwrap()
                .propose_skill("fold-check", b"---\nname: fold-check\n---\n", &[], 2)
                .unwrap();
        }
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        let report = run_step(
            &mut runner,
            &mut Run {
                c: &c,
                cfg: &cfg,
                now: &clock,
                jobs: &mut jobs,
                tape: true,
            },
        );
        if report.state == "waiting" {
            waits.extend(report.reason.clone());
        }
        last = Some(report);
    }
    assert_eq!(*turn_minutes.lock().unwrap(), [0, 10, 30, 70, 150]);
    assert_eq!(last.unwrap().state, "skills_reviewed");
    assert_eq!(
        waits.into_iter().collect::<Vec<_>>(),
        ["research_model_unavailable"]
    );
    peer.join().unwrap();
    let store = open(&c).unwrap();
    assert_eq!(store.skills(Some("approved")).unwrap().len(), 1);
    // The refused calls stay on the record; only the answered turn is a turn.
    let spent = store.day_spend("2026-11-28".parse().unwrap()).unwrap();
    assert_eq!((spent.turns, spent.calls), (1, 9));
}

/// One loop observation with the calendar facts and tape the controller passes.
#[allow(clippy::too_many_arguments)]
fn observe(
    runner: &mut LaneRunner<'_>,
    c: &Config,
    cfg: &PlannerConfig,
    clock: &dyn Fn() -> i64,
    jobs: &mut ScriptedJobs,
    owner: &str,
    calendar: (bool, bool, NaiveDate),
    tape: bool,
) -> StepReport {
    let (trading_today, sealed_today, last_sealed) = calendar;
    let mut context = context("5000");
    let mut covers = |_day| Ok(tape);
    step(&mut Step {
        c,
        cfg,
        owner,
        clock,
        turns: &mut RunnerTurns {
            runner,
            context: &mut context,
        },
        jobs,
        stop: &|| false,
        tape: &mut covers,
        trading_today,
        sealed_today,
        last_sealed,
    })
    .unwrap()
}

fn date(day: &str) -> NaiveDate {
    day.parse().unwrap()
}

fn wait(c: &Config) -> Option<super::stall::NightWait> {
    open(c)
        .unwrap()
        .loop_state()
        .unwrap()
        .and_then(|state| state.get("stall").cloned())
        .map(serde_json::from_value)
        .transpose()
        .unwrap()
}

/// The notices an earlier step could not hand to the alert store.
fn held(c: &Config) -> Vec<Value> {
    open(c)
        .unwrap()
        .loop_state()
        .unwrap()
        .and_then(|state| state.get("stall_pending").cloned())
        .and_then(|pending| serde_json::from_value(pending).ok())
        .unwrap_or_default()
}

#[test]
fn the_loop_waits_the_close_delay_and_a_restarted_runner_keeps_that_wait() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    // 2026-11-25 is a Wednesday session. The reviewed calendar closes it at
    // 15:30, and the default five-hour delay opens the loop at 20:30 that
    // evening: the close minute comes from the calendar, never a constant.
    let opens = ist("2026-11-25", 20, 30);
    let now = Arc::new(AtomicI64::new(ist("2026-11-25", 16, 0)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    // The campaign is frozen by hand so the step never touches the archive.
    let loop_settings = cfg.autoresearch.as_ref().unwrap();
    let manifest =
        super::jobs::campaign_manifest(&c, &cfg, loop_settings, date("2026-11-25")).unwrap();
    open(&c)
        .unwrap()
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: &loop_settings.campaign.name,
            segment: super::SEGMENT,
            manifest: &serde_json::to_vec(&manifest).unwrap(),
            development_from: manifest.window.from,
            development_to: manifest.window.to,
            selection_from: "2026-08-01".parse().unwrap(),
            trial_cap: loop_settings.campaign.trial_cap,
            now: ist("2026-11-25", 16, 0),
        })
        .unwrap();
    // Today has a session and the books are sealed: only the delay holds it.
    let sealed = (true, true, date("2026-11-25"));
    let agent_settings = settings(100, 10.0);
    let (client, peer) = connect(|peer| {
        // One ordinary proposal turn once the night has opened.
        let (id, turn) = peer.turn();
        assert_eq!(turn["lane"], "research");
        peer.finish(&id, "ok", "done", 1, 0.01);
    });
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        let early = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:1",
            sealed,
            true,
        );
        assert_eq!(early.state, "waiting", "{early:?}");
        assert_eq!(early.reason.as_deref(), Some("waiting_for_close_delay"));
        assert_eq!(early.next_step_ms, opens);
        // A night that has not opened is the schedule, not a stall: nothing to
        // report and nothing to hand the alert store.
        assert_eq!(wait(&c), None);
        assert!(held(&c).is_empty());
        // One minute short of the delay is still the same wait.
        now.store(opens - 60_000, Ordering::SeqCst);
        let almost = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:1",
            sealed,
            true,
        );
        assert_eq!(almost.reason.as_deref(), Some("waiting_for_close_delay"));
        // The off-hours timer takes that same early exit from the calendar
        // alone, before a step opens a book or spawns the agent.
        assert_eq!(
            super::cli::overnight_wait(&c, &cfg, ist("2026-11-25", 16, 0)).unwrap(),
            Some(opens)
        );
        assert_eq!(super::cli::overnight_wait(&c, &cfg, opens).unwrap(), None);
    }
    // A restarted runner derives the wait from the calendar and the clock, not
    // from the process that published it, and steps once the delay has passed.
    now.store(opens, Ordering::SeqCst);
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        let late = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:2",
            sealed,
            true,
        );
        assert_eq!(late.state, "proposed", "{late:?}");
    }
    peer.join().unwrap();
}

#[test]
fn an_enabled_loop_reports_a_wait_over_more_than_one_night_from_either_entry_point() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let now = Arc::new(AtomicI64::new(ist("2026-11-25", 21, 0)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    let agent_settings = settings(100, 10.0);
    let (client, peer) = connect(|_| {});
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        // Night one waits under the controller. One night is an ordinary
        // delay, not a stall.
        let first = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:1",
            (false, false, date("2026-11-25")),
            false,
        );
        assert_eq!(first.reason.as_deref(), Some("waiting_for_tape"));
        let first_wait = wait(&c).expect("the wait is durable after one night");
        assert_eq!(first_wait.nights, 1);
        assert_eq!(super::stall::notice(&first_wait), None);

        // A second eligible night without progress is an overnight stall. The
        // off-hours timer is a different entry point; it publishes the same
        // wait the controller started.
        now.store(ist("2026-11-26", 21, 0), Ordering::SeqCst);
        let second = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "timer:2",
            (false, false, date("2026-11-26")),
            false,
        );
        assert_eq!(second.reason.as_deref(), Some("waiting_for_tape"));
        let second_wait = wait(&c).expect("a second night keeps the wait");
        assert_eq!(second_wait.since, date("2026-11-25"));
        assert_eq!(second_wait.night, date("2026-11-26"));
        assert_eq!(second_wait.nights, 2);
        let notice = super::stall::notice(&second_wait)
            .expect("one notice after more than one eligible night");
        assert_eq!(notice["nights_waited"], 2);
        assert_eq!(notice["since"], "2026-11-25");
        assert_eq!(notice["night"], "2026-11-26");
        assert_eq!(notice["reason"], "waiting_for_tape");
        // The dashboard's research section shows the durable wait.
        assert_eq!(
            super::coordinator::status(&c, &cfg, ist("2026-11-26", 21, 1))["stall"]["since"],
            "2026-11-25"
        );

        // A third night is the same incident whatever entry point runs it, so
        // the alert store sees one dedupe key and one notice.
        now.store(ist("2026-11-27", 21, 0), Ordering::SeqCst);
        observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:3",
            (false, false, date("2026-11-27")),
            false,
        );
        let third_wait = wait(&c).expect("a third night keeps the wait");
        assert_eq!(third_wait.since, date("2026-11-25"));
        assert_eq!(third_wait.nights, 3);
        assert_eq!(
            super::stall::notice(&third_wait).unwrap()["since"],
            notice["since"]
        );
    }
    peer.join().unwrap();
}

#[test]
fn a_skipped_night_is_not_credited_and_a_daytime_wait_never_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    let now = Arc::new(AtomicI64::new(ist("2026-11-25", 21, 0)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    let agent_settings = settings(100, 10.0);
    let (client, peer) = connect(|_| {});
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:1",
            (false, false, date("2026-11-25")),
            false,
        );
        // The ordinary daytime wait after the pre-open closes the window: it
        // neither adds a night nor ends the wait.
        now.store(ist("2026-11-26", 12, 0), Ordering::SeqCst);
        let daytime = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:1",
            (true, false, date("2026-11-26")),
            false,
        );
        assert_eq!(daytime.reason.as_deref(), Some("waiting_for_seal"));
        let held = wait(&c).expect("the daytime wait holds the count");
        assert_eq!(held.nights, 1);
        assert_eq!(held.night, date("2026-11-25"));
        // A night the loop was not observed in cannot be credited: 2026-11-26
        // is skipped, so 2026-11-27 starts a new wait instead of completing one.
        now.store(ist("2026-11-27", 21, 0), Ordering::SeqCst);
        observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "controller:1",
            (false, false, date("2026-11-27")),
            false,
        );
        let restarted = wait(&c).expect("the new wait is durable");
        assert_eq!(restarted.nights, 1);
        assert_eq!(restarted.since, date("2026-11-27"));
        assert_eq!(super::stall::notice(&restarted), None);
    }
    peer.join().unwrap();
}

#[test]
fn a_disabled_loop_drops_the_wait_instead_of_reporting_it() {
    let held = super::stall::NightWait {
        night: date("2026-11-26"),
        since: date("2026-11-25"),
        nights: 4,
        reason: "archive_bars_calendar_mismatch".into(),
        detail: None,
    };
    let disabled = StepReport {
        state: "disabled",
        reason: None,
        reason_detail: None,
        tape_state: None,
        tape_session: None,
        experiment_id: None,
        next_step_ms: i64::MAX,
    };
    // The owner's switch ends the wait, so a wait recorded before it is not
    // carried into the next report.
    assert_eq!(
        super::stall::observe(
            Some(&held),
            date("2026-11-27"),
            Some(date("2026-11-26")),
            &disabled
        ),
        None
    );
    // A disabled loop publishes no research section at all, so the recorded
    // wait cannot surface as a stall either.
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |settings| settings.enabled = false);
    assert_eq!(
        super::coordinator::status(&c, &cfg, ist("2026-11-27", 21, 0))["enabled"],
        false
    );
}

#[test]
fn progress_ends_the_wait_and_a_later_wait_is_a_new_incident() {
    let held = super::stall::NightWait {
        night: date("2026-11-26"),
        since: date("2026-11-25"),
        nights: 2,
        reason: "waiting_for_tape".into(),
        detail: None,
    };
    let waiting = |state: &'static str, reason: &str| StepReport {
        state,
        reason: Some(reason.into()),
        reason_detail: None,
        tape_state: None,
        tape_session: None,
        experiment_id: None,
        next_step_ms: 0,
    };
    // A step that did work ends the wait; the next episode starts its own count.
    assert_eq!(
        super::stall::observe(
            Some(&held),
            date("2026-11-26"),
            Some(date("2026-11-25")),
            &waiting("proposed", "")
        ),
        None
    );
    // A consecutive night without progress grows the same wait.
    assert_eq!(
        super::stall::observe(
            Some(&held),
            date("2026-11-27"),
            Some(date("2026-11-26")),
            &waiting("waiting", "waiting_for_tape")
        )
        .map(|held| (held.since, held.nights)),
        Some((date("2026-11-25"), 3))
    );
    // An excluded wait the schedule explains holds the count it had.
    assert_eq!(
        super::stall::observe(
            Some(&held),
            date("2026-11-27"),
            Some(date("2026-11-26")),
            &waiting("waiting", "waiting_for_seal")
        ),
        Some(held.clone())
    );
    // A wait the other entry point holds is not restart evidence either.
    assert_eq!(
        super::stall::observe(
            Some(&held),
            date("2026-11-27"),
            Some(date("2026-11-26")),
            &waiting("waiting", "lease_held")
        ),
        Some(held)
    );
}

#[test]
fn only_waits_the_schedule_or_owner_ceilings_explain_are_not_stalls() {
    for reason in [
        "waiting_for_seal",
        "lease_held",
        "decision_preempted",
        "day_variants_exhausted",
        "day_turns_exhausted",
        "day_calls_exhausted",
        "day_usd_exhausted",
        "no_eligible_work",
        "campaign_closed",
        "trial_allowance_spent",
        "holdout_passed",
        "holdout_finished",
        "goal_achieved",
        "waiting_for_future_holdout",
        "waiting_for_holdout_tape",
    ] {
        assert!(
            !super::stall::stall_evidence(reason),
            "{reason} is not a stall"
        );
    }
    for reason in [
        "waiting_for_tape",
        "archive_bars_calendar_mismatch",
        "archive_bars_months_incomplete",
        "infrastructure_failures",
        "research_compute_busy",
        "harness_workspace_disabled",
        "qualification_calendar_unavailable",
    ] {
        assert!(super::stall::stall_evidence(reason), "{reason} is a stall");
    }
}

#[test]
fn an_unavailable_alert_store_never_stops_the_loop() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, cfg) = loop_config(dir.path(), |_| {});
    // A webhook the host cannot read: alert persistence is unavailable, and
    // the loop must keep going while the wait stays durable for a retry.
    c.alert_webhook_file = Some(dir.path().join("missing-webhook.json"));
    let now = Arc::new(AtomicI64::new(ist("2026-11-25", 21, 0)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    let agent_settings = settings(100, 10.0);
    let (client, peer) = connect(|_| {});
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "timer:1",
            (false, false, date("2026-11-25")),
            false,
        );
        now.store(ist("2026-11-26", 21, 0), Ordering::SeqCst);
        let report = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "timer:1",
            (false, false, date("2026-11-26")),
            false,
        );
        assert_eq!(report.reason.as_deref(), Some("waiting_for_tape"));
    }
    peer.join().unwrap();
    let held = wait(&c).expect("the wait survives the alert failure");
    assert_eq!(held.nights, 2);
    // The refused notice is not acknowledged, so the next step retries it.
    let refused = super::stall::notice(&held).expect("the wait earned a notice");
    assert!(super::stall::queue(&c, refused).is_err());
}

/// An alert the host could not queue on the night it became due must not be
/// lost when the loop advances before the next tick. The step keeps the notice
/// in the loop state, so progress cannot clear it.
#[test]
fn a_refused_notice_outlives_the_wait_that_earned_it() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = loop_config(dir.path(), |_| {});
    // `loop_config` names a webhook file that does not exist, so the alert
    // store refuses every notice and the tests stay offline.
    let now = Arc::new(AtomicI64::new(ist("2026-11-25", 21, 0)));
    let clock_now = now.clone();
    let clock = move || clock_now.load(Ordering::SeqCst);
    let agent_settings = settings(100, 10.0);
    // These two nights run no turn: tapping the tape keeps them waiting.
    let (client, peer) = connect(|_| {});
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "timer:1",
            (false, false, date("2026-11-25")),
            false,
        );
        assert!(held(&c).is_empty(), "one night earns no notice");
        // The threshold night earns the notice and the alert store refuses it.
        now.store(ist("2026-11-26", 21, 0), Ordering::SeqCst);
        observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "timer:1",
            (false, false, date("2026-11-26")),
            false,
        );
        let refused = held(&c);
        assert_eq!(refused.len(), 1, "the refused notice is durable");
        assert_eq!(refused[0]["since"], "2026-11-25");
        assert_eq!(refused[0]["nights_waited"], 2);
        // A restarted process reads the same durable notice back.
        assert_eq!(held(&c), refused);
    }
    peer.join().unwrap();
    // The next step advances the loop. The wait ends, and the notice the
    // operator has not received yet is still there for the retry.
    let loop_settings = cfg.autoresearch.as_ref().unwrap().clone();
    let manifest =
        super::jobs::campaign_manifest(&c, &cfg, &loop_settings, date("2026-11-26")).unwrap();
    open(&c)
        .unwrap()
        .ensure_campaign(&nivra_store::research_memory::NewCampaign {
            name: &loop_settings.campaign.name,
            segment: super::SEGMENT,
            manifest: &serde_json::to_vec(&manifest).unwrap(),
            development_from: manifest.window.from,
            development_to: manifest.window.to,
            selection_from: date("2026-08-01"),
            trial_cap: loop_settings.campaign.trial_cap,
            now: ist("2026-11-26", 16, 0),
        })
        .unwrap();
    now.store(ist("2026-11-27", 21, 0), Ordering::SeqCst);
    let (client, peer) = connect(|peer| {
        let (id, _) = peer.turn();
        peer.finish(&id, "ok", "done", 1, 0.01);
    });
    let mut agent = fixture_agent(client);
    let mut jobs = ScriptedJobs(Vec::new());
    {
        let mut runner = LaneRunner::new(&mut agent, &agent_settings, &c, &cfg, &clock);
        let report = observe(
            &mut runner,
            &c,
            &cfg,
            &clock,
            &mut jobs,
            "timer:1",
            (false, false, date("2026-11-27")),
            true,
        );
        assert!(report.progressed(), "tape let the loop advance");
    }
    peer.join().unwrap();
    assert!(wait(&c).is_none(), "progress ended the wait");
    let still_held = held(&c);
    assert_eq!(still_held.len(), 1, "progress cannot clear a due notice");
    assert_eq!(still_held[0]["since"], "2026-11-25");
}

/// The retry a refused notice waits for: the next step hands it over again and
/// the store taking it settles it. One uninterrupted wait holds one notice,
/// refreshed with the nights it has covered since.
#[test]
fn a_refused_notice_is_queued_by_the_next_step() {
    let waiting = |nights: u32, night: &str| super::stall::NightWait {
        night: date(night),
        since: date("2026-11-25"),
        nights,
        reason: "waiting_for_tape".into(),
        detail: None,
    };
    let due = super::stall::due(Vec::new(), Some(&waiting(2, "2026-11-26")));
    assert_eq!(due.len(), 1);
    assert_eq!(due[0]["nights_waited"], 2);
    let (still_held, failures) = super::stall::settle(due.clone(), |_| {
        Err("research_loop_alert_unavailable".into())
    });
    assert_eq!(still_held, due);
    assert_eq!(failures, vec!["research_loop_alert_unavailable".to_owned()]);
    // The wait covered one more night while the store refused it: the held
    // notice keeps its incident and reports the nights it has now covered.
    let next = super::stall::due(still_held, Some(&waiting(3, "2026-11-27")));
    assert_eq!(next.len(), 1, "one wait holds one notice");
    assert_eq!(next[0]["nights_waited"], 3);
    assert_eq!(next[0]["since"], "2026-11-25");
    let mut queued = Vec::new();
    let (nothing_held, failures) = super::stall::settle(next, |notice| {
        queued.push(notice);
        Ok(crate::alert::Queued::New)
    });
    assert!(nothing_held.is_empty());
    assert!(failures.is_empty());
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["nights_waited"], 3);
    // A step with no wait to report leaves what is held untouched.
    assert_eq!(super::stall::due(queued.clone(), None), queued);
    // A notice the store already remembers, and delivery the operator left off,
    // are both settled: neither is retried forever.
    for settled in [crate::alert::Queued::Remembered, crate::alert::Queued::Off] {
        let (nothing_held, failures) = super::stall::settle(due.clone(), |_| Ok(settled));
        assert!(nothing_held.is_empty());
        assert!(failures.is_empty());
    }
}
