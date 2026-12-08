use super::*;

/// The session's recorded checkpoints, as the dashboard reads them.
fn points(series: &web::EquitySeries) -> Vec<serde_json::Value> {
    series.points(None, None, 4096)
}

#[test]
fn a_checkpoint_write_failure_preserves_the_live_sample_and_reports_a_code() {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "query_only", true).unwrap();
    let mut series = web::EquitySeries::new(15_000, 10);
    let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
    let at = start();

    let error = equity::sample(
        &db,
        day,
        &mut series,
        web::EquityCheckpoint {
            at,
            cash: "100",
            equity: "99",
            stale_marks: Some(0),
        },
    )
    .unwrap_err();

    assert_eq!(error.to_string(), "equity_checkpoint_write_failed");
    assert_eq!(series.last_at(), Some(at));
    assert_eq!(points(&series)[0]["equity"], "99");
}

#[test]
fn a_restarted_controller_reports_the_same_session_equity_checkpoints() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let db = open_book(&c).unwrap();
    let interval = c.dashboard.equity_sample_interval_ms;
    let mut live = web::EquitySeries::new(interval, c.dashboard.equity_max_points);
    // Three checkpoints over the open, and one inside the sample interval the
    // series refuses, so the book holds exactly what the page reads.
    let first = start();
    for (at, cash, equity) in [
        (first, "100000", "100000"),
        (first + interval as i64, "100000", "99500.25"),
        (first + interval as i64 * 2, "99900", "101250.75"),
        (first + interval as i64 * 2 + 10, "99900", "101300.5"),
    ] {
        equity::sample(
            &db,
            c.session,
            &mut live,
            web::EquityCheckpoint {
                at,
                cash,
                equity,
                stale_marks: Some(0),
            },
        )
        .unwrap();
    }
    let reported = points(&live);
    assert_eq!(reported.len(), 3);
    let watermark = live.last_at();

    // The next session's checkpoints are a different record.
    let mut next = web::EquitySeries::new(interval, c.dashboard.equity_max_points);
    let tomorrow = c.session.succ_opt().unwrap();
    equity::sample(
        &db,
        tomorrow,
        &mut next,
        web::EquityCheckpoint {
            at: first + interval as i64 * 3,
            cash: "1",
            equity: "1",
            stale_marks: Some(0),
        },
    )
    .unwrap();

    // A restart builds a fresh series from the book, not from an earlier one.
    let mut restarted = web::EquitySeries::new(interval, c.dashboard.equity_max_points);
    equity::restore(&db, c.session, &mut restarted).unwrap();
    assert_eq!(points(&restarted), reported);
    assert_eq!(restarted.last_at(), watermark);
    // Today's change and the deepest drawdown read these points, so they need
    // the recorded cash and marked equity, not just the timestamps.
    assert_eq!(reported[1]["equity"], "99500.25");
    assert_eq!(reported[2]["cash"], "99900");

    // Each session restores only its own checkpoints.
    let mut rolled = web::EquitySeries::new(interval, c.dashboard.equity_max_points);
    equity::restore(&db, tomorrow, &mut rolled).unwrap();
    assert_eq!(points(&rolled), points(&next));

    // A book with no checkpoint table at all restores nothing, and never fails.
    let fresh = tempfile::tempdir().unwrap();
    let bare = open_book(&super::super::super::tests::config(fresh.path())).unwrap();
    let mut empty = web::EquitySeries::new(interval, 4096);
    equity::restore(&bare, c.session, &mut empty).unwrap();
    assert!(points(&empty).is_empty());
}

#[test]
fn a_checkpoint_taken_from_older_marks_labels_the_point_and_keeps_it_across_restart() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let db = open_book(&c).unwrap();
    let first = start();
    let mut series = web::EquitySeries::new(c.dashboard.equity_sample_interval_ms, 16);
    equity::sample(
        &db,
        c.session,
        &mut series,
        web::EquityCheckpoint {
            at: first,
            cash: "100000",
            equity: "100500",
            stale_marks: Some(2),
        },
    )
    .unwrap();
    let reported = points(&series);
    assert_eq!(reported[0]["marks_stale"], true);
    assert_eq!(reported[0]["stale_mark_count"], 2);

    let mut restarted = web::EquitySeries::new(c.dashboard.equity_sample_interval_ms, 16);
    equity::restore(&db, c.session, &mut restarted).unwrap();
    assert_eq!(points(&restarted), reported);

    // A checkpoint inside the freshness bound reports a fresh valuation.
    equity::sample(
        &db,
        c.session,
        &mut series,
        web::EquityCheckpoint {
            at: first + c.dashboard.equity_sample_interval_ms as i64,
            cash: "100000",
            equity: "100600",
            stale_marks: Some(0),
        },
    )
    .unwrap();
    let fresh = points(&series);
    assert_eq!(fresh[1]["marks_stale"], false);
    assert_eq!(fresh[1]["stale_mark_count"], 0);

    // A book written before checkpoints carried a valuation still restores.
    let legacy = tempfile::tempdir().unwrap();
    let old = open_book(&super::super::super::tests::config(legacy.path())).unwrap();
    old.execute_batch(
        "CREATE TABLE equity_point(at INTEGER NOT NULL,session TEXT NOT NULL,cash TEXT NOT NULL,equity TEXT NOT NULL,PRIMARY KEY(session,at));
         INSERT INTO equity_point VALUES(1,'2026-12-01','1','1');",
    )
    .unwrap();
    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let mut migrated = web::EquitySeries::new(c.dashboard.equity_sample_interval_ms, 16);
    equity::restore(&old, day, &mut migrated).unwrap();
    let restored = points(&migrated);
    assert_eq!(restored.len(), 1);
    assert!(restored[0]["marks_stale"].is_null());
    assert!(restored[0]["stale_mark_count"].is_null());
}
