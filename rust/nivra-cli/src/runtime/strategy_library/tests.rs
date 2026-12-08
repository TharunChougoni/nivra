use super::acceptance::{Reason, Thresholds, accept};
use super::review::{EntryReview, review_policy_sha256};
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const SOURCE: &[u8] = b"function on_observation(obs) return {} end";

fn review_for(source: &[u8], now: i64) -> EntryReview {
    EntryReview {
        verdict: "safe".into(),
        model: "fixture".into(),
        source_sha256: digest(source),
        runner_sha256: crate::runtime::strategy::runner_sha256(),
        policy_sha256: review_policy_sha256(),
        reasons: Vec::new(),
        reviewed_at_ms: now,
    }
}

/// A planner policy with these fallbacks; `tag` stands in for its digest.
fn policy(fallback: &[&str], tag: char) -> choice::ChoicePolicy {
    choice::ChoicePolicy {
        sleeve: nivra_core::sleeve::Sleeve::Cash,
        fallback: fallback.iter().map(|f| (*f).to_owned()).collect(),
        policy_sha256: tag.to_string().repeat(64),
    }
}

/// A report exactly at every default bound: 10 closed round trips on the
/// held-out session, net P&L just above zero, a 300 bps drawdown on 5,000
/// capital, three session dates over the window and 1 failure in 100 calls.
/// `fills` is the ledger acceptance recounts; the held-out figures in the
/// report are recomputed from it after `edit`, exactly as a replay writes them.
fn report(edit: impl FnOnce(&mut Value)) -> (Vec<u8>, String) {
    let holdout = midnight("2026-11-26");
    let mut value = json!({
        "abi":"strategy_actions_luau_v1","report_version":1,"paper_only":true,
        "source_sha256":digest(SOURCE),"parameters":{"version":1,"params":{"n":1}},
        "manifest_sha256":"ab".repeat(32),"events_sha256":"cd".repeat(32),
        "engine_sha256":nivra_core::replay::engine_fingerprint(),
        "adapter_sha256":super::super::strategy::replay::adapter_sha256(),
        "costs":{"brokerage_per_order":"0.01"},
        "capital":"5000",
        "tape":{"dates":["2026-11-26"],"first_at_ms":holdout+34_200_000,"last_at_ms":holdout+37_200_000,
                "events":100,"depth_events":50,"strategy_calls":20},
        "summary":{"trades":10,"wins":6,"win_rate":"0.6","net_pnl":"0.01","median_trade":"0.5",
                   "worst_drawdown":"150","fees":"9","turnover":"40000","ending_cash":"5000.01",
                   "marked_equity":"5000.01","open_positions":0,"unmarked_positions":[]},
        "strategy_failures":{"strategy_wall_timeout":1},
        "fills":round_trips(10),
        "holdout":{"rule":"most_recent_third_v1","sessions":["2026-11-26"],"from_ms":holdout,
                   "to_ms":holdout+23*3_600_000,"round_trips":10,"active_dates":["2026-11-26"]},
        "in_sample":{"sessions":["2026-11-23","2026-11-25"],"from_ms":midnight("2026-11-23"),
                     "to_ms":holdout-1,"report_sha256":"ab".repeat(32),
                     "tape":{"dates":["2026-11-23","2026-11-25"],"first_at_ms":1,"last_at_ms":2,
                             "events":100,"depth_events":50,"strategy_calls":80},
                     "summary":{"trades":0,"wins":0,"win_rate":null,"net_pnl":"0","median_trade":null,
                                "worst_drawdown":"0","fees":"0","turnover":"0","ending_cash":"5000",
                                "marked_equity":"5000","open_positions":0,"unmarked_positions":[]},
                     "strategy_failures":{}},
    });
    edit(&mut value);
    // A test may drop the held-out block to model an older or single-session
    // report; otherwise it records what the fill ledger says.
    if value["holdout"].is_object() {
        let (round_trips, active_dates) = ledger(value["fills"].as_array().unwrap());
        value["holdout"]["round_trips"] = json!(round_trips);
        value["holdout"]["active_dates"] = json!(active_dates);
    }
    let bytes = artifact_bytes(&value).unwrap();
    let sha = digest(&bytes);
    (bytes, sha)
}

/// The IST midnight of an exchange date, the boundary between split parts.
fn midnight(day: &str) -> i64 {
    nivra_core::time::ist_midnight_ms(day.parse().unwrap())
}

/// The reasons a report is refused, for the acceptance table.
fn refusal(bytes: &[u8], sha: &str, thresholds: &Thresholds) -> Vec<Reason> {
    accept(bytes, sha, SOURCE, thresholds)
        .err()
        .map(|refused| refused.reasons)
        .unwrap_or_default()
}

/// The fixture's own count: a position opened and fully exited is one trade.
fn ledger(fills: &[Value]) -> (u64, Vec<String>) {
    let (mut held, mut closed) = (BTreeMap::<&str, u64>::new(), 0);
    let mut dates = BTreeSet::new();
    for fill in fills {
        let key = fill["instrument"]["key"].as_str().unwrap();
        let at = fill["at"].as_i64().unwrap();
        let units = fill["units"].as_u64().unwrap();
        dates.insert(nivra_core::time::ist_date_opt(at).unwrap().to_string());
        let left = held.entry(key).or_default();
        if fill["buy"].as_bool().unwrap() {
            *left += units;
        } else {
            *left -= units;
            closed += u64::from(*left == 0);
        }
    }
    (closed, dates.into_iter().collect())
}

/// `n` positions opened and fully closed on the held-out session.
fn round_trips(n: u64) -> Value {
    all_fills((0..n).map(|_| (10, vec![10])))
}

/// One entry of 100 units sold down in `pieces`, all on the held-out session.
fn one_entry_sold_in(pieces: u64) -> Value {
    all_fills([(100, vec![100 / pieces; pieces as usize])])
}

/// A fill ledger for entries of `units`, each sold in the given pieces.
fn all_fills(entries: impl IntoIterator<Item = (u64, Vec<u64>)>) -> Value {
    let holdout = midnight("2026-11-26");
    let mut fills = Vec::new();
    let mut at = holdout + 34_200_000;
    for (units, pieces) in entries {
        fills.push(
            json!({"at":at,"instrument":{"key":"NSE_EQ|INE000000001"},"units":units,
            "buy":true,"price":"100","fee":"0.01"}),
        );
        at += 1_000;
        for piece in pieces {
            fills.push(
                json!({"at":at,"instrument":{"key":"NSE_EQ|INE000000001"},"units":piece,
                "buy":false,"price":"100.05","fee":"0.01"}),
            );
            at += 1_000;
        }
    }
    json!(fills)
}

#[test]
fn acceptance_names_each_threshold_and_integrity_failure() {
    let defaults = Thresholds::default();
    type Edit = fn(&mut Value);
    let rows: [(&str, Edit, &Thresholds, &[Reason]); 22] = [
        ("at every bound", |_| {}, &defaults, &[]),
        (
            "trades above",
            |r| r["fills"] = round_trips(11),
            &defaults,
            &[],
        ),
        (
            "trades below",
            |r| r["fills"] = round_trips(9),
            &defaults,
            &[Reason::TooFewTrades],
        ),
        (
            "net at zero",
            |r| r["summary"]["net_pnl"] = json!("0"),
            &defaults,
            &[Reason::NetPnlTooLow],
        ),
        (
            "net below",
            |r| r["summary"]["net_pnl"] = json!("-4.27"),
            &defaults,
            &[Reason::NetPnlTooLow],
        ),
        (
            // The held-out part decides, whatever the in-sample part earned.
            "holdout loses while in-sample wins",
            |r| {
                r["in_sample"]["summary"]["net_pnl"] = json!("42.50");
                r["summary"]["net_pnl"] = json!("-0.01");
            },
            &defaults,
            &[Reason::NetPnlTooLow],
        ),
        (
            "drawdown below",
            |r| r["summary"]["worst_drawdown"] = json!("149.99"),
            &defaults,
            &[],
        ),
        (
            "drawdown above",
            |r| r["summary"]["worst_drawdown"] = json!("150.01"),
            &defaults,
            &[Reason::DrawdownTooDeep],
        ),
        (
            // Both segments' call dates count; duplicates are one date.
            "duplicate dates count once",
            |r| r["in_sample"]["tape"]["dates"] = json!(["2026-11-23", "2026-11-23"]),
            &defaults,
            &[Reason::TooFewTapeDates],
        ),
        (
            "no calls at all",
            |r| {
                r["tape"]["dates"] = json!([]);
                r["in_sample"]["tape"]["dates"] = json!([]);
            },
            &defaults,
            &[Reason::TooFewTapeDates],
        ),
        (
            "failures above",
            |r| r["strategy_failures"]["strategy_exit"] = json!(1),
            &defaults,
            &[Reason::TooManyStrategyFailures],
        ),
        (
            // A quiet strategy that never fails still has to trade.
            "a refusal on every call is not a trade",
            |r| {
                r["fills"] = json!([]);
                r["strategy_failures"] = json!({});
            },
            &defaults,
            &[Reason::TooFewTrades],
        ),
        (
            "still holding",
            |r| r["summary"]["open_positions"] = json!(1),
            &defaults,
            &[Reason::OpenPositionsAtEnd],
        ),
        (
            "several misses",
            |r| {
                r["fills"] = round_trips(2);
                r["summary"]["net_pnl"] = json!("-1");
            },
            &defaults,
            &[Reason::TooFewTrades, Reason::NetPnlTooLow],
        ),
        (
            "no holdout",
            |r| {
                let map = r.as_object_mut().unwrap();
                map.remove("holdout");
                map.remove("in_sample");
            },
            &defaults,
            &[
                Reason::HoldoutNotAvailable,
                Reason::TooFewTapeDates,
                Reason::TooManyStrategyFailures,
            ],
        ),
        (
            "holdout is not the rule's split",
            |r| {
                r["holdout"]["sessions"] = json!(["2026-11-25", "2026-11-26"]);
                r["in_sample"]["sessions"] = json!(["2026-11-23"]);
            },
            &defaults,
            &[Reason::HoldoutSplitInvalid],
        ),
        (
            "a call date outside its segment",
            |r| r["tape"]["dates"] = json!(["2026-11-25"]),
            &defaults,
            &[Reason::HoldoutSplitInvalid],
        ),
        (
            "not paper",
            |r| r["paper_only"] = json!(false),
            &defaults,
            &[Reason::ReportNotPaperOnly],
        ),
        (
            "other abi",
            |r| r["abi"] = json!("cash_quote_action_tape_v1"),
            &defaults,
            &[Reason::ReportAbiUnsupported],
        ),
        (
            "other source",
            |r| r["source_sha256"] = json!(digest(b"other")),
            &defaults,
            &[Reason::SourceHashMismatch],
        ),
        (
            "a fill outside the cash mandate",
            |r| {
                let fills = r["fills"].as_array().unwrap().clone();
                r["fills"] = fills
                    .into_iter()
                    .map(|mut fill| {
                        fill["instrument"]["key"] = json!("NSE_FO|NIFTY26NOV25000CE");
                        fill
                    })
                    .collect::<Vec<_>>()
                    .into();
            },
            &defaults,
            &[Reason::ReportMandateMismatch],
        ),
        (
            "no summary",
            |r| r["summary"] = json!(null),
            &defaults,
            &[Reason::ReportInvalid],
        ),
    ];
    for (name, edit, thresholds, expected) in rows {
        let (bytes, sha) = report(edit);
        let got = refusal(&bytes, &sha, thresholds);
        assert_eq!(got, expected, "{name}");
    }
    // A held-out block that disagrees with the report's own fill ledger is
    // refused rather than trusted.
    let (bytes, _) = report(|_| {});
    let mut tampered: Value = serde_json::from_slice(&bytes).unwrap();
    tampered["holdout"]["round_trips"] = json!(9);
    let bytes = artifact_bytes(&tampered).unwrap();
    let sha = digest(&bytes);
    assert_eq!(
        refusal(&bytes, &sha, &defaults),
        vec![Reason::HoldoutFiguresMismatch]
    );
    // Stored bytes that do not hash to the recorded report hash never pass.
    let (mut bytes, sha) = report(|_| {});
    bytes.push(b' ');
    assert_eq!(
        refusal(&bytes, &sha, &defaults),
        vec![Reason::ReportHashMismatch]
    );
    // The planner block fills omitted fields with defaults and refuses a
    // net P&L bar below zero.
    let parsed = super::super::planner::PlannerConfig::parse(
        br#"{"enabled":false,"strategy_acceptance":{"min_trades":3}}"#,
    )
    .unwrap();
    assert_eq!(
        parsed.strategy_acceptance,
        Some(Thresholds {
            min_trades: 3,
            ..Thresholds::default()
        })
    );
    assert!(
        super::super::planner::PlannerConfig::parse(
            br#"{"enabled":false,"strategy_acceptance":{"min_net_pnl":"-1"}}"#
        )
        .is_err()
    );
}

/// #70 (T3.1): one position sold in ten pieces is one trade, not ten, so ten
/// partial sells of a single entry must not satisfy the trade bar. A refusal
/// names the rule it broke and the figures that rule read.
#[test]
fn one_entry_sold_in_ten_pieces_is_one_trade_and_says_why() {
    let (bytes, sha) = report(|r| {
        r["fills"] = one_entry_sold_in(10);
    });
    let refused = accept(&bytes, &sha, SOURCE, &Thresholds::default())
        .err()
        .unwrap();
    assert_eq!(refused.reasons, vec![Reason::TooFewTrades]);
    assert_eq!(refused.figures["trades"], json!(1), "{}", refused.figures);
    assert_eq!(refused.figures["sell_fills"], json!(10));
    assert_eq!(refused.figures["active_dates"], json!(["2026-11-26"]));

    let (bytes, sha) = report(|r| {
        r["fills"] = round_trips(2);
        r["summary"]["net_pnl"] = json!("-7.50");
        r["summary"]["worst_drawdown"] = json!("120");
    });
    let refused = accept(&bytes, &sha, SOURCE, &Thresholds::default())
        .err()
        .unwrap();
    assert_eq!(
        refused.reasons,
        vec![Reason::TooFewTrades, Reason::NetPnlTooLow]
    );
    let figures = &refused.figures;
    assert_eq!(figures["trades"], json!(2), "{figures}");
    assert_eq!(figures["sell_fills"], json!(2), "{figures}");
    assert_eq!(figures["net_pnl"], json!("-7.5"), "{figures}");
    assert_eq!(figures["drawdown_bps"], json!(240), "{figures}");
    assert_eq!(figures["holdout_sessions"], json!(["2026-11-26"]));
    assert_eq!(figures["active_dates"], json!(["2026-11-26"]));
    assert_eq!(
        figures["tape_dates"],
        json!(["2026-11-23", "2026-11-25", "2026-11-26"])
    );
    assert_eq!(figures["failure_bps"], json!(100));
    assert_eq!(
        figures["in_sample"]["report_sha256"],
        json!("ab".repeat(32))
    );
}

/// #70: the split is the most recent third of the tape's sessions, the same
/// for every strategy on that tape.
#[test]
fn the_held_out_part_is_the_most_recent_third_of_the_tape() {
    let days = |count: usize| -> Vec<chrono::NaiveDate> {
        (0..count)
            .map(|index| {
                chrono::NaiveDate::from_ymd_opt(2026, 11, 1)
                    .unwrap()
                    .checked_add_days(chrono::Days::new(index as u64))
                    .unwrap()
            })
            .collect()
    };
    let at = |day: chrono::NaiveDate| nivra_core::time::ist_midnight_ms(day);
    // A single recorded session leaves nothing to confirm on.
    assert_eq!(super::acceptance::split(&days(1), 0, i64::MAX), None);
    for (count, held) in [(2, 1), (3, 1), (4, 1), (5, 1), (6, 2), (9, 3), (20, 6)] {
        let sessions = days(count);
        let split = super::acceptance::split(&sessions, 0, i64::MAX).unwrap();
        assert_eq!(split.holdout.sessions, sessions[count - held..], "{count}");
        assert_eq!(
            split.in_sample.sessions,
            sessions[..count - held],
            "{count}"
        );
        assert_eq!(split.holdout.sessions.len(), held, "{count}");
        assert_eq!(split.in_sample.to_ms, at(split.holdout.sessions[0]) - 1);
        assert_eq!(split.holdout.from_ms, at(split.holdout.sessions[0]));
    }
    // A window that starts inside the held-out part has no in-sample evidence.
    let sessions = days(3);
    let inside = at(sessions[2]) + 34_200_000;
    assert_eq!(super::acceptance::split(&sessions, inside, i64::MAX), None);
}

#[test]
fn a_current_build_replay_refreshes_a_stale_acceptance_under_the_same_strategy_id() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let register = |engine: &str, adapter: &str, now| {
        let (bytes, sha) = report(|r| {
            r["engine_sha256"] = json!(engine);
            r["adapter_sha256"] = json!(adapter);
        });
        let accepted = accept(&bytes, &sha, SOURCE, &Thresholds::default()).unwrap();
        let rev = review_for(SOURCE, now);
        library
            .register(
                &accepted,
                &rev,
                Author {
                    lane: "research".into(),
                    model: None,
                    model_revision: None,
                    turn_id: None,
                    session: None,
                },
                now,
            )
            .unwrap()
    };
    let old = register(&"ee".repeat(32), &"aa".repeat(32), 1);
    let id = &old.entry.strategy_id;
    library
        .append(ControlRecord {
            at_ms: 2,
            control: Control::Disable {
                strategy_id: id.clone(),
            },
        })
        .unwrap();
    let refreshed = register(
        &nivra_core::replay::engine_fingerprint(),
        &super::super::strategy::replay::adapter_sha256(),
        3,
    );
    assert_eq!(&refreshed.entry.strategy_id, id);
    assert_ne!(refreshed.entry.report_sha256, old.entry.report_sha256);
    assert!(library.resolve().unwrap().disabled.contains(id));
    assert!(library.report(&old.entry).is_ok());
    assert_eq!(library.get(id).unwrap().unwrap(), refreshed.entry);
    assert_eq!(
        register(&"ee".repeat(32), &"aa".repeat(32), 4).entry,
        refreshed.entry
    );
}

#[test]
fn registration_is_immutable_and_controls_change_the_active_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let author = Author {
        lane: "research".into(),
        model: Some("grok-4.7".into()),
        model_revision: Some(3),
        turn_id: Some("turn-1".into()),
        session: NaiveDate::from_ymd_opt(2026, 11, 25),
    };
    let register = |n: u64, at: i64| {
        let (bytes, sha) = report(|r| {
            r["parameters"]["params"] = json!({"n": n});
            r["engine_sha256"] = json!(nivra_core::replay::engine_fingerprint());
            r["adapter_sha256"] = json!(super::super::strategy::replay::adapter_sha256());
        });
        let accepted = accept(&bytes, &sha, SOURCE, &Thresholds::default()).unwrap();
        let rev = review_for(SOURCE, at);
        library
            .register(&accepted, &rev, author.clone(), at)
            .unwrap()
    };
    let first = register(1, 1_000);
    assert_eq!(first.status, RegistrationStatus::Registered);
    let path = dir
        .path()
        .join("strategy-library/entries")
        .join(format!("{}.json", first.entry.strategy_id));
    let written = fs::read(&path).unwrap();
    // Re-registering the same (source, params) changes nothing, even later.
    let again = register(1, 9_000);
    assert_eq!(again.status, RegistrationStatus::AlreadyRegistered);
    assert_eq!(again.entry, first.entry);
    assert_eq!(fs::read(&path).unwrap(), written);
    let second = register(2, 2_000);
    assert_eq!(second.status, RegistrationStatus::Registered);
    assert_eq!(second.entry.source_sha256, first.entry.source_sha256);
    let (a, b) = (
        first.entry.strategy_id.clone(),
        second.entry.strategy_id.clone(),
    );
    let active = |command: Command| {
        let out = run(&library, command, 5_000).unwrap();
        out["active"].as_str().map(str::to_owned)
    };
    // The newest eligible version is active until the owner says otherwise.
    assert_eq!(active(Command::List), Some(b.clone()));
    assert_eq!(
        active(Command::Pin {
            strategy_id: a[..12].into()
        }),
        Some(a.clone())
    );
    assert_eq!(
        active(Command::Disable {
            strategy_id: a.clone()
        }),
        Some(b.clone())
    );
    assert!(
        run(
            &library,
            Command::Pin {
                strategy_id: a.clone()
            },
            5_000
        )
        .is_err()
    );
    assert_eq!(
        active(Command::Enable {
            strategy_id: a.clone()
        }),
        Some(a.clone())
    );
    assert_eq!(active(Command::Unpin), Some(b.clone()));
    // Rollback disables the active version and pins the one before it.
    assert_eq!(active(Command::Rollback { to: None }), Some(a.clone()));
    let resolved = library.resolve().unwrap();
    assert!(resolved.disabled.contains(&b));
    assert_eq!(resolved.pinned, Some(a.clone()));
    assert!(run(&library, Command::Rollback { to: None }, 5_000).is_err());

    // Desk-lane selections respect owner pin/disable precedence.
    assert_eq!(
        active(Command::Enable {
            strategy_id: b.clone()
        }),
        Some(a.clone())
    );
    // While owner pin `a` holds, lane selection records its reason without overriding `a`.
    let resolved = library
        .select_by_lane(
            Some(&b[..12]),
            &policy(&[], 'a'),
            "regime favors b",
            Some("decision-1"),
            6_000,
        )
        .unwrap();
    assert_eq!(resolved.active, Some(a.clone()));
    assert_eq!(
        resolved
            .lane_selection
            .as_ref()
            .and_then(|s| s.strategy_id.as_deref()),
        Some(b.as_str())
    );
    // Once owner unpins, lane selection takes effect.
    assert_eq!(active(Command::Unpin), Some(b.clone()));
    // Lane cannot select a disabled strategy.
    assert_eq!(
        active(Command::Disable {
            strategy_id: b.clone()
        }),
        Some(a.clone())
    );
    assert!(
        library
            .select_by_lane(Some(&b), &policy(&[], 'a'), "try disabled", None, 6_500)
            .is_err()
    );
    // Lane can stand down (`None`) when unpinned, and owner pin still overrides `None`.
    assert_eq!(
        active(Command::Enable {
            strategy_id: b.clone()
        }),
        Some(b.clone())
    );
    let stood_down = library
        .select_by_lane(
            None,
            &policy(&[], 'a'),
            "unknown regime",
            Some("decision-2"),
            7_000,
        )
        .unwrap();
    assert_eq!(stood_down.active, None);
    assert_eq!(
        active(Command::Pin {
            strategy_id: a.clone()
        }),
        Some(a.clone())
    );
    assert_eq!(active(Command::Unpin), None);

    // A published options version changes the choice revision the executor
    // reloads on, as a cash entry or a control does.
    let before = library.choice_revision().unwrap();
    let options_entries = dir.path().join("strategy-library").join(options::ENTRIES);
    fs::create_dir(&options_entries).unwrap();
    write_new(&options_entries, &format!("{}.json", "a".repeat(64)), b"{}").unwrap();
    assert_ne!(library.choice_revision().unwrap(), before);

    // Controls never touch an entry, and a changed source fails its hash.
    assert_eq!(fs::read(&path).unwrap(), written);
    fs::write(
        dir.path()
            .join("strategy-library/sources")
            .join(format!("{}.luau", first.entry.source_sha256)),
        b"print(1)\n",
    )
    .unwrap();
    assert!(library.resolve().is_err());
}

#[test]
fn a_configured_fallback_runs_only_until_an_accepted_version_can() {
    use super::choice::{Running, choose};
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let fallback = policy(&["vwap_trend", "vwap_reversion"], 'a');
    let running = |library: &Library, fallback: &choice::ChoicePolicy| {
        let choice = choose(library, fallback).unwrap();
        (choice.running.map(|r| r.run_id()), choice.reason)
    };
    // Nothing accepted and nothing configured: nothing runs, and says why.
    assert_eq!(
        running(&library, &policy(&[], 'a')),
        (None, Some("no_active_strategy"))
    );
    // The first configured fallback runs, labelled, with its shipped params.
    let choice = choose(&library, &fallback).unwrap();
    let Some(Running::Fallback(reference)) = &choice.running else {
        panic!("fallback expected");
    };
    assert_eq!(reference.run_id(), "fallback:vwap_trend");
    assert_eq!(
        reference.source,
        &include_bytes!("../../../../../strategies/vwap_trend.luau")[..]
    );
    assert_eq!(reference.params["hold_ms"], 3_600_000);
    assert_eq!(choice.reason, Some("no_active_strategy"));
    // The lane may pick another configured fallback, never an unlisted one.
    let lane = |id: Option<&str>, at| library.select_by_lane(id, &fallback, "regime", None, at);
    lane(Some("fallback:vwap_reversion"), 1).unwrap();
    assert_eq!(
        running(&library, &fallback).0.as_deref(),
        Some("fallback:vwap_reversion")
    );
    assert!(lane(Some("fallback:circuit_magnet"), 2).is_err());
    // A version accepted on another build leaves the fallback running.
    let author = Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    };
    let register = |n: u64, engine: String, at| {
        let (bytes, sha) = report(|r| {
            r["parameters"]["params"] = json!({"n": n});
            r["engine_sha256"] = json!(engine);
            r["adapter_sha256"] = json!(super::super::strategy::replay::adapter_sha256());
        });
        let accepted = accept(&bytes, &sha, SOURCE, &Thresholds::default()).unwrap();
        let rev = review_for(SOURCE, at);
        library
            .register(&accepted, &rev, author.clone(), at)
            .unwrap()
            .entry
            .strategy_id
    };
    let stale = register(1, "0".repeat(64), 3);
    assert_eq!(
        running(&library, &fallback),
        (
            Some("fallback:vwap_reversion".into()),
            Some("strategy_engine_changed")
        )
    );
    // An owner pin on a version that cannot run here runs nothing.
    library
        .append(ControlRecord {
            at_ms: 4,
            control: Control::Pin {
                strategy_id: stale.clone(),
            },
        })
        .unwrap();
    assert_eq!(
        running(&library, &fallback),
        (None, Some("strategy_engine_changed"))
    );
    library
        .append(ControlRecord {
            at_ms: 5,
            control: Control::Unpin,
        })
        .unwrap();
    // A runnable accepted version wins over the lane's fallback choice.
    let current = register(2, nivra_core::replay::engine_fingerprint(), 6);
    assert_eq!(running(&library, &fallback), (Some(current.clone()), None));
    // With fallbacks configured a strategy always runs: a lane stand-down
    // keeps the first fallback running.
    lane(None, 7).unwrap();
    assert_eq!(
        running(&library, &fallback),
        (
            Some("fallback:vwap_trend".into()),
            Some("strategy_lane_stood_down")
        )
    );
    // An owner pin still wins.
    library
        .append(ControlRecord {
            at_ms: 8,
            control: Control::Pin {
                strategy_id: current.clone(),
            },
        })
        .unwrap();
    assert_eq!(running(&library, &fallback), (Some(current), None));
}

#[test]
fn fallback_config_names_only_shipped_action_references() {
    let parse = |json: &str| super::super::planner::PlannerConfig::parse(json.as_bytes());
    let ok = parse(r#"{"enabled":false,"strategy_execution":{"enabled":true,"fallback":["vwap_trend","opening_range_breakout"]}}"#).unwrap();
    assert_eq!(
        ok.strategy_fallback(),
        ["vwap_trend", "opening_range_breakout"]
    );
    for bad in [
        "rsi2_reversion",
        "check_actions",
        "missing",
        "costs/nse-intraday",
    ] {
        let json = format!(
            r#"{{"enabled":false,"strategy_execution":{{"enabled":true,"fallback":["{bad}"]}}}}"#
        );
        assert!(parse(&json).is_err(), "{bad}");
    }
    assert!(parse(r#"{"enabled":false,"strategy_execution":{"enabled":true,"fallback":["vwap_trend","vwap_trend"]}}"#).is_err());
    // Disabled execution runs no fallback.
    let off = parse(
        r#"{"enabled":false,"strategy_execution":{"enabled":false,"fallback":["vwap_trend"]}}"#,
    )
    .unwrap();
    assert!(off.strategy_fallback().is_empty());
}

#[test]
fn a_lane_choice_counts_only_under_the_policy_it_was_made_under() {
    use super::choice::choose;
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let run = |policy: &choice::ChoicePolicy| {
        let choice = choose(&library, policy).unwrap();
        (choice.running.map(|r| r.run_id()), choice.reason)
    };
    // Under policy A, with nothing configured, the lane stands down.
    let a = policy(&[], 'a');
    library
        .select_by_lane(None, &a, "nothing eligible", None, 1)
        .unwrap();
    assert_eq!(run(&a), (None, Some("strategy_lane_stood_down")));
    // The owner applies policy B with a fallback: the old stand-down no
    // longer counts and the fallback runs.
    let b = policy(&["vwap_trend", "vwap_reversion"], 'b');
    assert_eq!(
        run(&b),
        (
            Some("fallback:vwap_trend".to_owned()),
            Some("no_active_strategy")
        )
    );
    // A fallback chosen under a policy that lists it is ignored under another.
    let a2 = policy(&["vwap_trend", "vwap_reversion"], 'c');
    library
        .select_by_lane(Some("fallback:vwap_reversion"), &a2, "regime", None, 2)
        .unwrap();
    assert_eq!(run(&a2).0.as_deref(), Some("fallback:vwap_reversion"));
    assert_eq!(run(&b).0.as_deref(), Some("fallback:vwap_trend"));
    // A record from before digests were kept counts under no policy.
    let legacy = Library::at(dir.path().join("legacy"));
    legacy
        .append(ControlRecord {
            at_ms: 3,
            control: Control::LaneSelect {
                sleeve: nivra_core::sleeve::Sleeve::Cash,
                strategy_id: None,
                reason: "stand down".into(),
                turn_id: None,
                policy_sha256: None,
            },
        })
        .unwrap();
    let choice = choose(&legacy, &b).unwrap();
    assert_eq!(
        choice.running.map(|r| r.run_id()).as_deref(),
        Some("fallback:vwap_trend")
    );
}

#[test]
fn unreviewed_or_stale_review_entries_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let (bytes, sha) = report(|r| {
        r["engine_sha256"] = json!(nivra_core::replay::engine_fingerprint());
        r["adapter_sha256"] = json!(super::super::strategy::replay::adapter_sha256());
    });
    let accepted = accept(&bytes, &sha, SOURCE, &Thresholds::default()).unwrap();
    let author = Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    };
    let mut bad_review = review_for(SOURCE, 1);
    bad_review.source_sha256 = digest(b"different source");
    assert!(
        library
            .register(&accepted, &bad_review, author.clone(), 1)
            .is_err()
    );

    let ok_review = review_for(SOURCE, 1);
    let reg = library.register(&accepted, &ok_review, author, 1).unwrap();
    assert_eq!(library.entry_review_mismatch(&reg.entry).unwrap(), None);

    // Tampering with the stored entry's review policy version refuses execution in choice::choose.
    let mut entry = reg.entry.clone();
    entry.review.policy_sha256 = "0".repeat(64);
    assert_eq!(
        library.entry_review_mismatch(&entry).unwrap(),
        Some("strategy_review_changed")
    );
    let path = dir
        .path()
        .join("strategy-library/entries")
        .join(format!("{}.json", entry.strategy_id));
    fs::write(&path, artifact_bytes(&entry).unwrap()).unwrap();
    let chosen = super::choice::choose(&library, &policy(&[], 'a')).unwrap();
    assert!(chosen.running.is_none());
    assert_eq!(chosen.reason, Some("strategy_review_changed"));
}

/// #70: one held-out date grades one strategy, so a lane cannot keep resubmitting
/// new parameter sets until one passes on the same dates. The same source and
/// params may be replayed to reproduce a verdict.
#[test]
fn a_held_out_date_grades_one_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let day: chrono::NaiveDate = "2026-11-26".parse().unwrap();
    let other: chrono::NaiveDate = "2026-11-25".parse().unwrap();
    let first = "1".repeat(64);
    let second = "2".repeat(64);
    let use_of = |strategy: &str| HoldoutUse {
        strategy_id: strategy.to_owned(),
        source_sha256: "a".repeat(64),
        report_sha256: "b".repeat(64),
        sessions: vec![day],
        from_ms: midnight("2026-11-26"),
        to_ms: midnight("2026-11-26") + 23 * 3_600_000,
        verdict: "rejected".into(),
        at_ms: 1,
    };
    assert_eq!(library.holdout_use(&[day], &first).unwrap(), None);
    library.record_holdout(use_of(&first)).unwrap();
    // A refused attempt still spends the dates: the refusal is evidence the
    // candidate saw them.
    let spent = library.holdout_use(&[day], &second).unwrap().unwrap();
    assert_eq!(spent.strategy_id, first);
    assert_eq!(spent.verdict, "rejected");
    assert_eq!(spent.sessions, vec![day]);
    // The same strategy reproduces its verdict on the same dates.
    assert_eq!(library.holdout_use(&[day], &first).unwrap(), None);
    // A date that graded nothing is still free.
    assert_eq!(library.holdout_use(&[other], &second).unwrap(), None);
    // Recording the same attempt twice keeps one record.
    library.record_holdout(use_of(&first)).unwrap();
    let log: serde_json::Value = serde_json::from_slice(
        &fs::read(dir.path().join("strategy-library/holdouts.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(log["uses"].as_array().unwrap().len(), 1);
    assert_eq!(log["version"], json!(1));
}

#[test]
fn an_entry_records_metadata_its_report_proves() {
    use nivra_core::market::PaperMandate;
    use nivra_core::strategy_metadata::{DeploymentMode, SignalHorizon, StrategyKind};
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let author = Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    };
    let register = |latency_ms: Option<i64>, at: i64| {
        let (bytes, sha) = report(|r| {
            if let Some(ms) = latency_ms {
                // A distinct strategy id: registering the same source and
                // params again would return the first entry unchanged.
                r["parameters"]["params"] = json!({"n": 2});
                r["parameters"]["decision_latency_ms"] = json!(ms);
            }
        });
        let accepted = accept(&bytes, &sha, SOURCE, &Thresholds::default()).unwrap();
        library
            .register(&accepted, &review_for(SOURCE, at), author.clone(), at)
            .unwrap()
    };
    let immediate = register(None, 1);
    let id = immediate.entry.strategy_id.clone();
    // The metadata states only what the report proves: an executable version
    // of the long-only cash mandate, eligible wherever the executable kind
    // may run. Eligibility never says the version runs; the control log does.
    assert_eq!(immediate.entry.entry_version, 3);
    assert_eq!(immediate.entry.metadata.kind, StrategyKind::Executable);
    assert_eq!(
        immediate.entry.metadata.mandate,
        Some(PaperMandate::CashEquity)
    );
    assert_eq!(
        immediate.entry.metadata.signal_horizon,
        SignalHorizon::ObservedReceipt
    );
    for mode in [
        DeploymentMode::Research,
        DeploymentMode::Shadow,
        DeploymentMode::Paper,
    ] {
        assert!(immediate.entry.metadata.authorizes(mode));
    }
    // A report that modelled a bounded delay records that horizon.
    let delayed = register(Some(30_000), 2);
    assert_eq!(
        delayed.entry.metadata.signal_horizon,
        SignalHorizon::DelayedReceipt {
            decision_latency_ms: 30_000
        }
    );
    // Hand-edited metadata no longer matches the report, so the entry fails
    // the read: a ranker or a paper-stripped version cannot be written in.
    let path = dir
        .path()
        .join("strategy-library/entries")
        .join(format!("{}.json", delayed.entry.strategy_id));
    let mut entry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    entry["metadata"]["kind"] = json!("ranker");
    fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
    assert!(library.get(&delayed.entry.strategy_id).is_err());
    entry["metadata"]["kind"] = json!("executable");
    entry["metadata"]["modes"] = json!(["research"]);
    fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
    assert!(library.get(&delayed.entry.strategy_id).is_err());
    // The untampered entry still verifies beside the unreadable one.
    assert_eq!(library.get(&id).unwrap().unwrap(), immediate.entry);
}

#[test]
fn reacceptance_upgrades_v2_without_overwriting_an_invalid_current_entry() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let (bytes, sha) = report(|_| {});
    let accepted = accept(&bytes, &sha, SOURCE, &Thresholds::default()).unwrap();
    let review = review_for(SOURCE, 1);
    let author = Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    };
    let registered = library
        .register(&accepted, &review, author.clone(), 1)
        .unwrap();
    let id = registered.entry.strategy_id.clone();
    let path = dir
        .path()
        .join("strategy-library/entries")
        .join(format!("{id}.json"));
    let original = fs::read(&path).unwrap();
    let mut invalid: Value = serde_json::from_slice(&original).unwrap();
    invalid["metadata"]["modes"] = json!(["research"]);
    let invalid = serde_json::to_vec(&invalid).unwrap();
    fs::write(&path, &invalid).unwrap();
    assert!(
        library
            .register(&accepted, &review, author.clone(), 2)
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), invalid);

    // An entry from the previous schema (no metadata, entry_version 2) makes
    // the whole library fail closed.
    let mut stale: Value = serde_json::from_slice(&original).unwrap();
    let map = stale.as_object_mut().unwrap();
    map.remove("metadata");
    map.insert("entry_version".into(), json!(2));
    fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
    assert!(library.resolve().is_err());
    // Re-registering the same accepted report heals the entry in place.
    let healed = library.register(&accepted, &review, author, 2).unwrap();
    assert_eq!(healed.status, RegistrationStatus::Reaccepted);
    assert_eq!(library.get(&id).unwrap().unwrap(), healed.entry);
    assert_eq!(
        library.resolve().unwrap().active.as_deref(),
        Some(id.as_str())
    );
}
