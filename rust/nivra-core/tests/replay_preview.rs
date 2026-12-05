use nivra_core::replay;
fn data() -> (Vec<u8>, Vec<u8>) {
    let v = replay::example();
    (
        serde_json::to_vec(&v["manifest"]).unwrap(),
        v["events"].as_str().unwrap().as_bytes().to_vec(),
    )
}
#[test]
fn offline_example_has_no_fallback_entries_and_retains_curve_and_bindings() {
    let (m, e) = data();
    let p = replay::evaluate(&m, &e, || true).unwrap();
    assert_eq!(p.report.events, 18);
    assert_eq!(p.equity_curve.len(), 18);
    assert_eq!(p.report.portfolio.fills.len(), 0);
    assert!(p.report.portfolio.positions.is_empty());
    assert!(p.report.fees == nivra_core::finance::Amount::ZERO);
    assert!(!p.report.promotion_authorized);
    assert!(!p.report.operationally_accepted);
    assert_eq!(p.data_hash, replay::digest(&e));
    p.report.portfolio.reconcile().unwrap();
    use chrono::NaiveDate;
    use nivra_core::daily_research::{ArchiveBar, ArchiveDataset, evaluate_archive};
    let mut dataset = ArchiveDataset {
        schema: 2,
        bars: vec![
            ArchiveBar {
                key: "SYNTHETIC|DAILY".into(),
                day: NaiveDate::from_ymd_opt(2026, 10, 15).unwrap(),
                close_paise: 10100,
            },
            ArchiveBar {
                key: "SYNTHETIC|DAILY".into(),
                day: NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
                close_paise: 11100,
            },
        ],
    };
    let summary = evaluate_archive(&dataset).unwrap();
    assert_eq!((summary.instruments, summary.bars), (1, 2));
    assert!(
        (summary.ranked_close_returns[0]["unadjusted_close_return"]
            .as_f64()
            .unwrap()
            - 10.0 / 101.0)
            .abs()
            < 1e-12
    );
    dataset.bars.push(ArchiveBar {
        key: "SYNTHETIC|DAILY".into(),
        day: NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
        close_paise: 11100,
    });
    assert!(evaluate_archive(&dataset).is_err());
    dataset.bars.pop();
    dataset.schema = 1;
    assert!(evaluate_archive(&dataset).is_err());
}
