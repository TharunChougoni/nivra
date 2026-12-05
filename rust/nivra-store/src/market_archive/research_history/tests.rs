use super::*;
use crate::market_archive::Bar;
use nivra_core::corporate::{PriceBasis, adjust_paise};
use postgres::NoTls;
use std::time::Instant;

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

#[test]
fn release_refs_and_share_actions_fail_closed() {
    let sha = "a".repeat(64);
    assert!(ReleaseRef::active("nse_daily").validate());
    assert!(ReleaseRef::pinned("nifty_options_minute_2017", &sha).validate());
    for invalid in [
        ReleaseRef::active(""),
        ReleaseRef::active("NSE_daily"),
        ReleaseRef::active("nse daily"),
        ReleaseRef::active("x".repeat(65)),
        ReleaseRef::pinned("nse_daily", "A".repeat(64)),
        ReleaseRef::pinned("nse_daily", "a".repeat(63)),
    ] {
        assert!(!invalid.validate(), "{invalid:?}");
    }
    let pinned: ReleaseRef = serde_json::from_str(&format!(
        r#"{{"name":"nse_daily","manifest_sha256":"{sha}"}}"#
    ))
    .unwrap();
    assert_eq!(pinned, ReleaseRef::pinned("nse_daily", &sha));
    assert!(serde_json::from_str::<ReleaseRef>(r#"{"name":"x","release_id":1}"#).is_err());

    // A bonus of one for one halves every price before its ex-date and none
    // on or after it; a split of one into ten divides by ten.
    let key = "NSE_EQ|INE002A01018#1";
    let bonus = share_action(key, day("2017-09-07"), "bonus", 1, 2).unwrap();
    let split = share_action(key, day("2023-05-19"), "split", 1, 10).unwrap();
    assert_eq!(bonus.kind, ActionKind::Bonus);
    let actions = [bonus, split];
    assert_eq!(
        adjust_paise(160_001, day("2017-09-06"), &actions),
        Ok(8_000)
    );
    assert_eq!(
        adjust_paise(160_001, day("2017-09-07"), &actions),
        Ok(16_000)
    );
    assert_eq!(
        adjust_paise(160_001, day("2023-05-19"), &actions),
        Ok(160_001)
    );
    for (kind, before, after, code) in [
        ("dividend", 1, 2, "corporate_action_kind_invalid"),
        ("split", 0, 2, "corporate_action_ratio_invalid"),
        ("split", -1, 2, "corporate_action_ratio_invalid"),
        ("bonus", 2, 2, "corporate_action_ratio_invalid"),
    ] {
        assert_eq!(
            share_action(key, day("2020-01-01"), kind, before, after)
                .unwrap_err()
                .to_string(),
            code
        );
    }
    assert_eq!(
        share_action("", day("2020-01-01"), "split", 1, 2)
            .unwrap_err()
            .to_string(),
        "corporate_action_instrument_invalid"
    );
}

/// Run against a database where `load_release.py` loaded `nse_daily`,
/// `nifty_options_minute` and `nifty_options_minute_2017`. Counts come from
/// each release's own manifest, so any rebuilt release passes too.
#[test]
#[ignore = "requires loaded releases at NIVRA_RESEARCH_HISTORY_TEST_URL"]
fn loaded_releases_read_whole_deterministic_and_fast() {
    let Ok(url) = std::env::var("NIVRA_RESEARCH_HISTORY_TEST_URL") else {
        eprintln!("skipped: NIVRA_RESEARCH_HISTORY_TEST_URL is not set");
        return;
    };
    let mut db = Client::connect(&url, NoTls).unwrap();
    let budget = Duration::from_secs(60);
    let manifest = |db: &mut Client, info: &ReleaseInfo| -> serde_json::Value {
        let text: String = db
            .query_one(
                "SELECT manifest::text FROM research_history.releases WHERE release_id = $1",
                &[&info.release_id],
            )
            .unwrap()
            .get(0);
        serde_json::from_str(&text).unwrap()
    };
    let code = |error: Box<dyn std::error::Error>| error.to_string();

    // Releases resolve by name or checksum and fail closed otherwise.
    let daily = resolve_release(&mut db, &ReleaseRef::active("nse_daily")).unwrap();
    assert!(daily.complete);
    let pinned = ReleaseRef::pinned("nse_daily", &daily.manifest_sha256);
    assert_eq!(resolve_release(&mut db, &pinned).unwrap(), daily);
    let wrong_name = ReleaseRef::pinned("nifty_options_minute", &daily.manifest_sha256);
    assert_eq!(
        resolve_release(&mut db, &wrong_name).map_err(code),
        Err("research_history_release_mismatch".into())
    );
    assert_eq!(
        resolve_release(&mut db, &ReleaseRef::pinned("nse_daily", "0".repeat(64))).map_err(code),
        Err("research_history_release_missing".into())
    );
    assert_eq!(
        resolve_release(&mut db, &ReleaseRef::active("no_such_dataset")).map_err(code),
        Err("research_history_release_missing".into())
    );

    // The whole daily release streams once in date order, every row used.
    let daily_manifest = manifest(&mut db, &daily);
    let rows = daily_manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["table"] == "daily_bars")
        .unwrap()["rows"]
        .as_u64()
        .unwrap() as usize;
    let whole = BarWindow {
        unit: BarUnit::Day,
        from: daily_manifest["from"].as_str().unwrap().parse().unwrap(),
        to: daily_manifest["to"].as_str().unwrap().parse().unwrap(),
        instruments: None,
        price_basis: PriceBasis::RecordedActionAdjusted,
    };
    let started = Instant::now();
    let (info, first) = daily_snapshot(&mut db, &pinned, &whole, budget).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(info, daily);
    assert_eq!(first.bars, rows);
    assert_eq!(
        first.dates.len() as u64,
        daily_manifest["sessions"].as_u64().unwrap()
    );
    assert!(first.dates.windows(2).all(|pair| pair[0] < pair[1]));
    let (_, again) =
        daily_snapshot(&mut db, &ReleaseRef::active("nse_daily"), &whole, budget).unwrap();
    assert_eq!(again, first);
    eprintln!(
        "daily_snapshot: {} bars over {} sessions in {elapsed:?}, sha {}",
        first.bars,
        first.dates.len(),
        first.ordered_sha256
    );
    assert!(elapsed < Duration::from_secs(120), "{elapsed:?}");

    // Each RELIANCE stretch is restated only by its own bonus.
    let reliance = ["NSE_EQ|INE002A01018", "NSE_EQ|INE002A01018#1"];
    let window = BarWindow {
        instruments: Some(reliance.map(String::from).to_vec()),
        ..whole.clone()
    };
    let mut adjusted = BTreeMap::new();
    let (_, coverage) = read_daily_batches(&mut db, &pinned, &window, budget, |at, keys, bars| {
        for bar in bars {
            let key = keys[bar.instrument].clone();
            adjusted.insert((key, nivra_core::autoresearch::ist_day(at)), bar.close);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        coverage.corporate_actions.ex_dates,
        vec![day("2017-09-07"), day("2024-10-28")]
    );
    assert_ne!(coverage.source_sha256, "");
    let mut checked = 0;
    for row in db
        .query(
            "SELECT i.key, b.day, b.c FROM research_history.daily_bars b
             JOIN research_history.instruments i USING (release_id, instrument_id)
             WHERE b.release_id = $1 AND i.key = ANY($2)",
            &[&daily.release_id, &reliance.to_vec()],
        )
        .unwrap()
    {
        let (key, on, close): (String, NaiveDate, i64) = (row.get(0), row.get(1), row.get(2));
        let ex_date = if key.ends_with("#1") {
            day("2017-09-07")
        } else {
            day("2024-10-28")
        };
        let want = if on < ex_date { (close + 1) / 2 } else { close };
        assert_eq!(adjusted[&(key, on)], want, "{on}");
        checked += 1;
    }
    assert_eq!(checked, coverage.bars);
    let source = BarWindow {
        price_basis: PriceBasis::Source,
        ..window
    };
    assert_eq!(
        read_daily_batches(&mut db, &pinned, &source, budget, |_, _, _: &[Bar]| Ok(()))
            .map_err(code)
            .map(|_| ()),
        Err("corporate_action_missing".into())
    );
    assert_eq!(
        daily_snapshot(
            &mut db,
            &ReleaseRef::active("nifty_options_minute"),
            &whole,
            budget
        )
        .map_err(code)
        .map(|_| ()),
        Err("research_history_release_unit_mismatch".into())
    );

    // Option releases list only usable sessions; each reads whole and fast.
    for name in ["nifty_options_minute_2017", "nifty_options_minute"] {
        let release = ReleaseRef::active(name);
        let all = (day("2000-01-01"), day("2100-01-01"));
        let (info, sessions) =
            usable_option_sessions(&mut db, &release, "NIFTY", all, budget).unwrap();
        let options_manifest = manifest(&mut db, &info);
        assert_eq!(
            sessions.len() as u64,
            options_manifest["usable_session_expiries"]
                .as_u64()
                .unwrap()
        );
        let unusable: (NaiveDate, NaiveDate) = db
            .query_one(
                "SELECT session, expiry FROM research_history.option_sessions
                 WHERE release_id = $1 AND NOT usable ORDER BY session LIMIT 1",
                &[&info.release_id],
            )
            .map(|row| (row.get(0), row.get(1)))
            .unwrap();
        let unusable = OptionSessionRef {
            session: unusable.0,
            expiry: unusable.1,
        };
        assert_eq!(
            option_session_data(&mut db, &release, "NIFTY", unusable, budget)
                .map_err(code)
                .map(|_| ()),
            Err("research_history_option_session_unusable".into())
        );
        let session = sessions[sessions.len() / 2];
        let started = Instant::now();
        let data = option_session_data(&mut db, &release, "NIFTY", session, budget).unwrap();
        let elapsed = started.elapsed();
        let (start, end) = session_bounds(session.session).unwrap();
        let stored: i64 = db
            .query_one(
                "SELECT count(*) FROM research_history.option_minute_bars b
                 JOIN research_history.option_contracts c USING (release_id, contract_id)
                 WHERE b.release_id = $1 AND c.expiry = $2 AND b.bar_ms >= $3 AND b.bar_ms < $4",
                &[&info.release_id, &session.expiry, &start, &end],
            )
            .unwrap()
            .get(0);
        assert_eq!(data.bars.len() as i64, stored);
        assert!(data.lot_size > 0 && !data.contracts.is_empty() && !data.index_bars.is_empty());
        assert!(
            data.bars
                .windows(2)
                .all(|pair| (pair[0].bar_ms, pair[0].contract) < (pair[1].bar_ms, pair[1].contract))
        );
        assert!(
            data.index_bars
                .iter()
                .all(|bar| (start..end).contains(&bar.bar_ms))
        );
        eprintln!(
            "{name} {session:?}: {} contracts, {} option bars, {} index bars, lot {} in {elapsed:?}",
            data.contracts.len(),
            data.bars.len(),
            data.index_bars.len(),
            data.lot_size
        );
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }
}
