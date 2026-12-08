use super::*;
use nivra_core::execution::ExitIntent;

#[test]
fn stored_paper_cost_policy_cannot_change_on_resume() {
    let d = tempfile::tempdir().unwrap();
    let mut c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let p = load_wide(&mut db, &c).unwrap();
    assert_eq!(p.costs, c.paper_costs);
    persist(&mut db, &c, &p, start(), None, None, "prepared").unwrap();
    let original: String = db
        .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
        .unwrap();
    c.paper_costs = Some(
        serde_json::from_str(include_str!("../../../../../../fixtures/paper-costs.json")).unwrap(),
    );
    assert_eq!(
        load_wide(&mut db, &c).unwrap_err().to_string(),
        "paper_cost_policy_changed"
    );
    assert_eq!(
        open_book(&c).err().unwrap().to_string(),
        "paper_cost_policy_changed"
    );
    assert_eq!(
        db.query_row("SELECT body FROM state WHERE id=1", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        original
    );
    let d2 = tempfile::tempdir().unwrap();
    let mut fresh = super::super::super::tests::config(d2.path());
    fresh.paper_costs = c.paper_costs.clone();
    let mut new_db = open_book(&fresh).unwrap();
    assert_eq!(load_wide(&mut new_db, &fresh).unwrap().costs, c.paper_costs);
}
#[test]
fn durable_terminal_corruption_and_rollback() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    p.stopped = true;
    persist(&mut db, &c, &p, start(), None, None, "stopped").unwrap();
    let loaded = load_wide(&mut db, &c).unwrap();
    assert!(loaded.stopped);
    assert!(
        !p.enter(start(), &instrument(1), &quote(start(), 100))
            .unwrap()
    );
    p.cash = a("1");
    assert!(persist(&mut db, &c, &p, start(), None, None, "bad").is_err());
    assert_eq!(load_wide(&mut db, &c).unwrap(), loaded);
    db.execute_batch("CREATE TRIGGER fail_state BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    let mut current = loaded.clone();
    assert!(
        commit_quotes(
            &mut db,
            &c,
            &mut current,
            &BTreeMap::new(),
            start(),
            "rollback",
            start
        )
        .is_err()
    );
    assert_eq!(current, loaded);
}
#[test]
fn after_lock_clock_and_eod_no_invented_exit() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    let at = start();
    let i = instrument(1);
    let quotes = BTreeMap::from([(i.key.clone(), quote(at, 100))]);
    commit_quotes(&mut db, &c, &mut p, &quotes, at, "fixture", || at + 2001).unwrap();
    assert!(p.fills.is_empty());
    assert!(p.enter(at, &i, &quote(at, 100)).unwrap());
    let close = at + 360 * 60000;
    p.protect(close, &BTreeMap::new()).unwrap();
    assert_eq!(p.positions.len(), 1);
    assert!(!p.halted);
    p.protect(close, &BTreeMap::from([(i.key.clone(), quote(close, 100))]))
        .unwrap();
    assert!(p.positions.is_empty());
    p.reconcile().unwrap();
}

#[test]
fn restarting_keeps_the_consumed_bid_depth_of_a_protective_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::super::super::tests::config(directory.path());
    let mut db = open_book(&config).unwrap();
    let mut book = crate::runtime::tests::test_portfolio();
    let instrument = instrument(1);
    let at = start();
    book.execute_plan(
        at,
        &instrument,
        &quote(at, 100),
        true,
        8,
        Price::parse("101").unwrap(),
        ExitIntent {
            stop: Some(Price::parse("99").unwrap()),
            ..ExitIntent::default()
        },
        "entry",
    )
    .unwrap()
    .unwrap();
    let receipt_at = at + 100;
    let mut thin = quote(receipt_at, 95);
    thin.bid_units = 2;
    thin.deeper_bids.push(nivra_core::execution::BidLevel {
        price: Price::parse("94.95").unwrap(),
        units: 2,
    });
    let receipt = BTreeMap::from([(instrument.key.clone(), thin)]);
    commit_quotes(
        &mut db,
        &config,
        &mut book,
        &receipt,
        receipt_at,
        "thin",
        || receipt_at,
    )
    .unwrap();
    assert_eq!(book.positions[&instrument.key].units, 4);
    assert_eq!(book.fills.len(), 3);

    let mut book = load_wide(&mut db, &config).unwrap();
    commit_quotes(
        &mut db,
        &config,
        &mut book,
        &receipt,
        receipt_at,
        "repeat",
        || receipt_at + 100,
    )
    .unwrap();
    assert_eq!(book.positions[&instrument.key].units, 4);
    assert_eq!(book.fills.len(), 3);

    let fresh_at = at + 300;
    let receipt = BTreeMap::from([(instrument.key.clone(), quote(fresh_at, 105))]);
    commit_quotes(
        &mut db,
        &config,
        &mut book,
        &receipt,
        fresh_at,
        "fresh",
        || fresh_at,
    )
    .unwrap();
    assert!(book.positions.is_empty());
    assert_eq!(
        book.fills.last().unwrap().exit_reason.unwrap().as_str(),
        "stop"
    );
}

/// A held lot keeps its exit intent through the close: no legacy +2% or
/// 15:15 flatten, and the target still exits it.
#[test]
fn a_held_lot_exits_only_on_its_own_intent() {
    let d = tempfile::tempdir().unwrap();
    let c = super::super::super::tests::config(d.path());
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::tests::test_portfolio();
    let i = instrument(1);
    let at = start();
    p.execute_plan(
        at,
        &i,
        &quote(at, 100),
        true,
        2,
        Price::parse("101").unwrap(),
        ExitIntent {
            target: Some(Price::parse("110").unwrap()),
            stop: Some(Price::parse("90").unwrap()),
            ..ExitIntent::default()
        },
        "entry",
    )
    .unwrap()
    .unwrap();
    let close = at + 360 * 60000;
    let q = BTreeMap::from([(i.key.clone(), quote(close, 103))]);
    commit_quotes(&mut db, &c, &mut p, &q, close, "fixture", || close).unwrap();
    assert_eq!(p.positions.len(), 1);
    let later = close + 60000;
    let q = BTreeMap::from([(i.key.clone(), quote(later, 111))]);
    commit_quotes(&mut db, &c, &mut p, &q, later, "fixture", || later).unwrap();
    assert!(p.positions.is_empty());
    assert_eq!(p.fills.len(), 2);
    p.reconcile().unwrap();
}
