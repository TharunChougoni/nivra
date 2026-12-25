use super::*;
use crate::{finance::Amount, time::ist_midnight_ms};
use chrono::Days;
fn day(n: u64) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, 2).unwrap() + Days::new(n)
}
fn money(n: i64) -> Amount {
    Amount::from_integer(n)
}

#[test]
fn arena_wire_names_and_terminal_promotions() {
    for a in ArenaId::ALL {
        assert_eq!(a.to_string().parse(), Ok(a));
        assert_eq!(serde_json::to_value(a).unwrap(), a.as_str());
        assert_eq!(a.slot().is_some(), a.sleeve() == SleeveId::Options);
    }
    use PromotionEvent::*;
    use PromotionState::*;
    assert_eq!(transition(Forward, Graduate), Ok(Eligible));
    assert_eq!(transition(Eligible, Warn), Ok(Probation));
    assert_eq!(transition(Probation, Recover), Ok(Eligible));
    assert_eq!(transition(Probation, Demote), Ok(Demoted));
    assert_eq!(transition(Forward, Retire), Ok(Retired));
    for event in [Graduate, Warn, Recover, Demote, Retire] {
        for terminal in [Demoted, Retired] {
            assert!(transition(terminal, event).is_err())
        }
    }
}
#[test]
fn partition_identity_and_disjoint_instruments() {
    let mut spec = PartitionSpec {
        arena: ArenaId::CashSwing,
        explore: DateRange {
            from: day(0),
            to: day(10),
        },
        validate: vec![
            DateRange {
                from: day(10),
                to: day(20),
            },
            DateRange {
                from: day(30),
                to: day(31),
            },
        ],
        instrument_split: None,
        look_budget: 10,
        release_refs: vec![],
        costs_sha256: "cost".into(),
        gate_version: 1,
    };
    assert!(spec.validate().is_err());
    spec.instrument_split = Some(InstrumentSplit::default());
    spec.validate().unwrap();
    let digest = spec.canonical_sha256();
    spec.validate.reverse();
    assert_eq!(spec.canonical_sha256(), digest);
    let mut count = 0;
    for i in 0..10000 {
        let key = i.to_string();
        let x = spec.admits(Tier::Explore, day(10), &key);
        assert_ne!(x, spec.admits(Tier::Validate, day(10), &key));
        assert!(!spec.admits(Tier::Validate, day(9), &key));
        count += usize::from(x);
    }
    assert!((6800..7200).contains(&count));
    let historical = DateRange {
        from: "2017-01-01".parse().unwrap(),
        to: "2020-12-31".parse().unwrap(),
    };
    let mut options = PartitionSpec {
        arena: ArenaId::OptionsOpen,
        explore: historical,
        validate: vec![historical],
        instrument_split: None,
        ..spec.clone()
    };
    assert!(options.validate().is_err());
    options.release_refs.push(PinnedRelease {
        name: "nifty_options_minute_2017".into(),
        manifest_sha256: "a".repeat(64),
    });
    options.validate().unwrap();
    spec.look_budget = 0;
    assert!(spec.validate().is_err());
    assert_ne!(spec.canonical_sha256(), digest);
}
#[test]
fn common_date_single_linkage_and_cscv() {
    let rows = |offset: u64, sign: f64| {
        (0..4)
            .map(|i| (day(i + offset), i as f64 * sign))
            .collect::<Vec<_>>()
    };
    let mut s = vec![
        (4, rows(4, 1.)),
        (2, rows(2, 1.)),
        (3, rows(0, 1.)),
        (1, rows(0, -1.)),
        (5, rows(1, 0.)),
    ];
    let groups = cluster_returns(&s, CORRELATION_THRESHOLD);
    assert_eq!(groups, vec![vec![1], vec![2, 3, 4], vec![5]]);
    s.reverse();
    assert_eq!(groups, cluster_returns(&s, CORRELATION_THRESHOLD));
    assert_eq!(
        Ledger::clustered(25, 10., &groups, vec![]).effective_trials,
        13.
    );
    let mut duplicate = rows(0, 1.);
    duplicate.reverse();
    duplicate.insert(0, (day(2), -30.));
    assert_eq!(
        cluster_returns(
            &[(1, duplicate), (2, rows(0, 1.)), (3, vec![(day(0), 1.)])],
            0.9
        ),
        vec![vec![1, 2], vec![3]]
    );
    let up: Vec<_> = (0..8).map(f64::from).collect();
    let down: Vec<_> = up.iter().rev().copied().collect();
    assert_eq!(pbo_cscv(&[up.clone(), down]), Some(1.));
    assert_eq!(pbo_cscv(&vec![up.clone(); 4]), Some(0.));
    assert!(pbo_cscv(&[up]).is_none());
    assert!(pbo_cscv(&[vec![0.; 7], vec![0.; 7]]).is_none());
}
fn evidence() -> Evidence {
    let daily: Vec<_> = (0..84)
        .map(|i| (day(i), money(if i % 2 == 0 { 1 } else { 3 })))
        .collect();
    let score = ScenarioScore {
        net_pnl: money(168),
        max_drawdown_bps: 5,
        trades: 84,
        active_sessions: 84,
        failures: 0,
    };
    Evidence {
        folds: vec![Fold {
            qualification_net_pnl: Some(money(168)),
            max_drawdown_bps: 5,
            closed_trades: 84,
            open_positions: 0,
            daily_net_pnl: daily.clone(),
        }],
        daily,
        trades: 84,
        active_sessions: 84,
        max_drawdown_bps: 5,
        failures: 0,
        open_positions: 0,
        capital: money(100000),
        scenarios: vec![
            (SpreadScenario::Normal, score.clone()),
            (SpreadScenario::Double, score),
        ],
        param_count: None,
    }
}
#[test]
fn exploration_requires_stress_paired_gain_and_available_deflation() {
    let mut ev = evidence();
    let g = Gates::default();
    let mut l = Ledger {
        lifetime_trials: 10000,
        effective_trials: 2.,
        comparable_sharpes: vec![],
    };
    assert_eq!(
        explore_gate(&ev, None, None, &l, &g).reason,
        "dsr_unavailable"
    );
    l.comparable_sharpes = vec![0., 1.];
    assert!(explore_gate(&ev, None, None, &l, &g).passed);
    assert_eq!(
        explore_gate(&ev, Some(&ev), Some(3), &l, &g).reason,
        "paired_folds_not_improved"
    );
    // Dispersion is capped at the zero-edge null sampling SE 1/sqrt(T-1), so
    // an extreme outlier trial cannot inflate the null above realistic edges,
    // while a modest-Sharpe candidate still fails DSR under many trials.
    let mut modest = evidence();
    let modest_daily: Vec<_> = (0..84)
        .map(|i| (day(i), money(if i % 4 == 0 { -9 } else { 4 })))
        .collect();
    modest.folds[0].daily_net_pnl = modest_daily.clone();
    modest.folds[0].qualification_net_pnl = Some(money(63));
    modest.daily = modest_daily;
    l.effective_trials = 0.;
    let modest_gate = explore_gate(&modest, None, None, &l, &g);
    assert_eq!(modest_gate.reason, "dsr_below_threshold");
    let null_se = 1.0 / (83.0_f64).sqrt();
    assert!(
        modest_gate.diagnostics["dispersion"].as_f64().unwrap() <= null_se + 1e-12,
        "dispersion must not exceed null sampling SE {null_se}"
    );
    assert!(is_clean_gate_reason("passed"));
    assert!(is_clean_gate_reason("dsr_below_threshold"));
    assert!(is_clean_gate_reason("paired_folds_not_improved"));
    assert!(!is_clean_gate_reason("scenario_failed"));
    assert!(!is_clean_gate_reason("drawdown_exceeded"));
    assert!(!is_clean_gate_reason("insufficient_activity"));
    assert!(!is_clean_gate_reason("params_exceeded"));
    assert!(!is_clean_gate_reason("activity_drought"));
    // Parsimony gate: max_params validation, None param_count passes, > max rejects.
    let mut g_params = g.clone();
    g_params.max_params = Some(0);
    assert_eq!(g_params.validate(), Err("research_gates_invalid"));
    g_params.max_params = Some(201);
    assert_eq!(g_params.validate(), Err("research_gates_invalid"));
    g_params.max_params = Some(16);
    assert!(g_params.validate().is_ok());
    assert!(explore_gate(&ev, None, None, &l, &g_params).passed);
    let mut bloated = ev.clone();
    bloated.param_count = Some(16);
    assert!(explore_gate(&bloated, None, None, &l, &g_params).passed);
    bloated.param_count = Some(17);
    let bloated_res = explore_gate(&bloated, None, None, &l, &g_params);
    assert_eq!(bloated_res.reason, "params_exceeded");
    assert_eq!(bloated_res.diagnostics["param_count"], 17);
    assert_eq!(bloated_res.diagnostics["max_params"], 16);
    // Annualized activity gate: only enforced when daily.len() >= 120.
    let mut g_rate = g.clone();
    for bad in [0.0, -5.0, 5000.1, f64::NAN, f64::INFINITY] {
        g_rate.min_trades_per_year = Some(bad);
        assert_eq!(g_rate.validate(), Err("research_gates_invalid"));
    }
    g_rate.min_trades_per_year = Some(20.0);
    assert!(g_rate.validate().is_ok());
    let mut short_sparse = ev.clone();
    short_sparse.trades = 10;
    assert_eq!(short_sparse.daily.len(), 84);
    assert!(explore_gate(&short_sparse, None, None, &l, &g_rate).passed);
    let long_daily: Vec<_> = (0..252)
        .map(|i| (day(i), money(if i % 2 == 0 { 1 } else { 3 })))
        .collect();
    let mut long_sparse = evidence();
    long_sparse.folds[0].daily_net_pnl = long_daily.clone();
    long_sparse.folds[0].qualification_net_pnl = Some(money(504));
    long_sparse.daily = long_daily;
    long_sparse.trades = 19;
    let sparse_res = explore_gate(&long_sparse, None, None, &l, &g_rate);
    assert_eq!(sparse_res.reason, "insufficient_activity");
    assert!((sparse_res.diagnostics["trades_per_year"].as_f64().unwrap() - 19.0).abs() < 1e-9);
    assert_eq!(sparse_res.diagnostics["min_trades_per_year"], 20.0);
    long_sparse.trades = 20;
    assert!(explore_gate(&long_sparse, None, None, &l, &g_rate).passed);
    // Zero-trade streak gate: longest consecutive run of zero-P&L sessions.
    let mut g_streak = g.clone();
    g_streak.max_zero_trade_streak = Some(0);
    assert_eq!(g_streak.validate(), Err("research_gates_invalid"));
    g_streak.max_zero_trade_streak = Some(1001);
    assert_eq!(g_streak.validate(), Err("research_gates_invalid"));
    g_streak.max_zero_trade_streak = Some(10);
    assert!(g_streak.validate().is_ok());
    let mut dormant = ev.clone();
    for r in &mut dormant.daily[10..21] {
        r.1 = Amount::ZERO;
    }
    assert_eq!(dormant.max_zero_trade_streak(), 11);
    let drought_res = explore_gate(&dormant, None, None, &l, &g_streak);
    assert_eq!(drought_res.reason, "activity_drought");
    assert_eq!(drought_res.diagnostics["max_zero_trade_streak"], 11);
    assert_eq!(drought_res.diagnostics["max_zero_trade_streak_limit"], 10);
    dormant.daily[20].1 = money(1);
    assert_eq!(dormant.max_zero_trade_streak(), 10);
    assert!(explore_gate(&dormant, None, None, &l, &g_streak).passed);
    ev.scenarios[1].1.net_pnl = Amount::ZERO;
    assert_eq!(
        explore_gate(&ev, None, None, &l, &g).reason,
        "scenario_failed"
    );
    ev.scenarios.pop();
    assert_eq!(
        explore_gate(&ev, None, None, &l, &g).reason,
        "scenario_missing"
    );
    ev.open_positions = 1;
    assert_eq!(
        explore_gate(&ev, None, None, &l, &g).reason,
        "open_positions"
    );
}
#[test]
fn explore_gate_reports_paired_clean_and_dsr_calibration_and_single_fold_pareto() {
    let g = Gates::default();
    let ledger = Ledger {
        lifetime_trials: 25,
        effective_trials: 4.,
        comparable_sharpes: vec![0., 0.2, 0.4, 0.6],
    };
    let ev = evidence();
    let rejected = explore_gate(&ev, Some(&ev), Some(7), &ledger, &g);
    assert_eq!(rejected.reason, "paired_folds_not_improved");
    let d = &rejected.diagnostics;
    assert_eq!(d["parent_candidate_id"], 7);
    assert_eq!(d["total_folds"], 1);
    assert_eq!(d["wins"], 0);
    assert_eq!(d["pooled_net"], serde_json::json!("168"));
    assert!(d["fold_deltas"].is_array());
    assert!(d["median_delta_bps"].is_number());
    assert!(d["worst_date"].is_string());
    assert!(d["weekly_block_interval_rupees"].is_array());
    assert!(d["candidate_sharpe"].is_number() && d["parent_sharpe"].is_number());
    assert_eq!(d["candidate_drawdown_bps"], d["parent_drawdown_bps"]);
    assert_eq!(d["candidate_net_pnl"], d["parent_net_pnl"]);

    let mut bad = evidence();
    bad.max_drawdown_bps = 400;
    let clean_reject = explore_gate(&bad, None, None, &ledger, &g);
    assert_eq!(clean_reject.reason, "drawdown_exceeded");
    let c = &clean_reject.diagnostics;
    assert_eq!(c["drawdown_bps"], 400);
    assert_eq!(c["max_drawdown_bps"], 300);
    assert_eq!(c["trades"], 84);
    assert_eq!(c["min_trades"], 10);
    assert_eq!(c["active_sessions"], 84);
    assert_eq!(c["min_active_sessions"], 5);
    assert_eq!(c["failures"], 0);
    assert_eq!(c["open_positions"], 0);
    assert_eq!(c["scenarios"].as_array().map(Vec::len), Some(2));
    assert_eq!(c["scenarios"][0]["scenario"], "normal");

    let dsr = explore_gate(&ev, None, None, &ledger, &g);
    assert!(dsr.passed, "{dsr:?}");
    let d = &dsr.diagnostics;
    assert_eq!(d["min_dsr"], 0.95);
    assert!(d["dsr_probability"].as_f64().unwrap() >= 0.95);
    let required = d["required_sharpe"].as_f64().unwrap();
    assert!(required.is_finite());
    assert!(ev.sharpe().unwrap() >= required - 1e-6);
    assert_eq!(d["raw_trials"], 25);
    assert_eq!(d["effective_trials"], 4.0);
    assert_eq!(d["comparable_trials"], 4);
    assert!(d["dispersion"].as_f64().unwrap() > 0.);
    assert_eq!(d["comparison"]["wins"], 1);

    let mut candidate = evidence();
    let daily: Vec<_> = (0..84)
        .map(|i| (day(i), money(if i % 2 == 0 { 1 } else { 2 })))
        .collect();
    candidate.folds[0].daily_net_pnl = daily.clone();
    candidate.folds[0].qualification_net_pnl = Some(money(126));
    candidate.daily = daily;
    candidate.max_drawdown_bps = 2;
    for (_, score) in &mut candidate.scenarios {
        score.net_pnl = money(126);
    }
    let mut parent = evidence();
    parent.max_drawdown_bps = 15;
    let g0 = Gates {
        min_dsr: 0.0,
        ..Gates::default()
    };
    let pareto = explore_gate(&candidate, Some(&parent), Some(4), &ledger, &g0);
    assert!(pareto.passed, "{pareto:?}");
    let d = &pareto.diagnostics;
    let comparison = &d["comparison"];
    assert_eq!(comparison["pareto_risk_adjusted"], true);
    assert!(
        comparison["fold_deltas"][0]
            .as_str()
            .unwrap()
            .starts_with("-")
    );
    assert!(
        comparison["candidate_sharpe"].as_f64().unwrap()
            > comparison["parent_sharpe"].as_f64().unwrap()
    );
    assert!(
        comparison["candidate_drawdown_bps"].as_i64().unwrap()
            <= comparison["parent_drawdown_bps"].as_i64().unwrap()
    );
}
#[test]
fn weekly_bootstrap_requires_paired_gain_and_limits_sharpe_decay() {
    let g = Gates::default();
    let alpha = g.alpha(10).unwrap();
    assert_eq!(alpha, 0.005);
    let e = evidence();
    let mut c = e.clone();
    assert_eq!(
        validate_gate(&e, &e, Some(&c), alpha, &g).reason,
        "champion_not_improved"
    );
    for r in &mut c.daily {
        r.1 = Amount::ZERO
    }
    assert!(validate_gate(&e, &e, Some(&c), alpha, &g).passed);
    let constant: Vec<_> = (0..84).map(|i| (day(i), 3.)).collect();
    assert_eq!(weekly_lower_bound(&constant, alpha), Some(3.));
    assert!(weekly_lower_bound(&constant[..10], alpha).is_none());
    for (i, r) in c.daily.iter_mut().enumerate() {
        r.1 = money(if i % 2 == 0 { -2 } else { 4 })
    }
    assert_eq!(
        validate_gate(&c, &e, None, alpha, &g).reason,
        "sharpe_decay"
    );
    for r in &mut c.daily[..35] {
        r.1 = money(-10)
    }
    assert_eq!(
        validate_gate(&c, &e, None, alpha, &g).reason,
        "bootstrap_not_positive"
    );
}
#[test]
fn sequential_rejection_survives_recovery_and_advisory_does_not_block() {
    use ForwardVerdict::*;
    let p = ForwardPolicy::default();
    let x = Expectation {
        daily_mean: 1.,
        daily_sd: 1.,
    };
    let mut rows: Vec<_> = (0..60)
        .map(|i| ForwardSessionRow {
            session: day(i),
            protocol_sha256: "protocol".into(),
            net_pnl: money(1),
            max_drawdown_bps: 0,
            trades: 1,
            failures: 0,
            refusals: 0,
        })
        .collect();
    assert!(z_pocock(0, 20, 0.05).is_infinite());
    assert!(z_pocock(1, 0, 0.05).is_infinite());
    assert_eq!(forward_test(&[], x, &p), Continue);
    let deterministic = Expectation {
        daily_mean: 1.,
        daily_sd: 0.,
    };
    assert_eq!(forward_test(&rows, deterministic, &p), Graduate);
    assert_eq!(
        forward_test(
            &rows,
            Expectation {
                daily_sd: f64::NAN,
                ..x
            },
            &p
        ),
        Reject("forward_protocol_invalid")
    );
    assert_eq!(forward_test(&rows[..20], x, &p), Graduate);
    rows[20].net_pnl = money(-100);
    assert_eq!(
        forward_test(&rows, x, &p),
        Graduate,
        "Pocock spending stops at the horizon"
    );
    rows[20].net_pnl = money(1);
    assert!(!statistically_confirmed(&rows[..20]));
    assert!(statistically_confirmed(&rows));
    assert_eq!(
        forward_test(
            &rows[..20],
            x,
            &ForwardPolicy::for_arena(ArenaId::OptionsOpen)
        ),
        Continue
    );
    rows[0].net_pnl = money(-7);
    assert_eq!(forward_test(&rows[..4], x, &p), Continue);
    assert_eq!(forward_test(&rows[..5], x, &p), Reject("overfit_suspected"));
    assert_eq!(forward_test(&rows, x, &p), Reject("overfit_suspected"));
    rows[0].max_drawdown_bps = 301;
    assert_eq!(
        forward_test(&rows, x, &p),
        Reject("forward_drawdown_exceeded")
    );
    rows[0].failures = 1;
    assert_eq!(forward_test(&rows, x, &p), Reject("forward_failures"));
}
#[test]
fn weekend_rollover_and_quota_conservation() {
    let at = |d, m| {
        ResearchNight::at(ist_midnight_ms(day(d)) + 60000i64 * m, 960, 480, |date| {
            date == day(0)
        })
        .unwrap()
    };
    assert_eq!(at(1, 479).night_id, day(0));
    assert_eq!(at(1, 480).night_id, day(1));
    assert_eq!(at(1, 480).open_ms, at(0, 1000).close_ms);
    assert_eq!(at(2, 481).night_id, day(2));
    assert_eq!(at(2, 481).kind, NightKind::NonSession);
    let mut d = [ArenaDeficit {
        ready: true,
        ucb_pass_rate: 0.5,
        ..Default::default()
    }; 5];
    d[0].no_eligible = true;
    d[1].ready = false;
    d[3].exhaustion_penalty = 3.;
    for n in 1..40 {
        let q = allocate(&d, n, 1001);
        assert_eq!(q.iter().map(|r| r.explore).sum::<u32>(), n);
        assert_eq!(q.iter().map(|r| r.compute_ms).sum::<u64>(), 1001);
        assert_eq!(q[1], ArenaQuota::default());
        if n >= 4 {
            assert_eq!(q[3].explore, 1)
        }
        if n >= 10 {
            assert!(q[0].explore > q[2].explore)
        }
    }
}
