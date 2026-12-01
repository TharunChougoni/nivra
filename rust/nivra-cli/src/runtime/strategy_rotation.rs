//! The host's own strategy rotation rule.
//!
//! The equity lane's playbook asks for the same order, but the rule cannot
//! depend on a model turn: a strategy that ran and lost this session rotates in
//! code, whether or not the lane has budget left and whatever the model would
//! have said. The book's own `strategies.session_results` answers "ran and lost
//! this session" without the model.
//!
//! Order: an alternative that has not lost this session, in the order the
//! planner prefers it (a runnable accepted version, then the configured
//! fallbacks). When every alternative lost too, the smallest session loss after
//! costs wins, and a tie keeps the running strategy so the book does not flip
//! between equals. Switching still waits for the lane's unfinished comparison
//! replays, so the same evidence rule guards the host as guards the lane.
use crate::runtime::decision_journal::StrategySessionResult;
use nivra_core::finance::Amount;

/// The strategy to run now, or `None` to keep the running one.
pub(crate) fn target(
    running: &str,
    results: &[StrategySessionResult],
    alternatives: &[String],
) -> Option<String> {
    let result = |id: &str| results.iter().find(|result| result.strategy_id == id);
    let lost = |id: &str| result(id).is_some_and(|result| result.lost_this_session);
    let net = |id: &str| {
        result(id)
            .and_then(|result| result.net_pnl_after_costs.as_deref())
            .and_then(|text| Amount::parse(text).ok())
    };
    // A strategy that did not open a lot or did not lose it keeps running: the
    // evidence the rule needs is a lost session, not one bad hour.
    if !lost(running) {
        return None;
    }
    let alternatives: Vec<&String> = alternatives
        .iter()
        .filter(|id| id.as_str() != running)
        .collect();
    if let Some(fresh) = alternatives.iter().find(|id| !lost(id)) {
        return Some((*fresh).clone());
    }
    // Every alternative lost too: the smallest loss wins, which is the largest
    // net, and the running strategy keeps a tie.
    let mut best = running.to_owned();
    let mut least_loss = net(running);
    for id in &alternatives {
        let Some(candidate) = net(id) else {
            continue;
        };
        if least_loss.is_none_or(|best| candidate > best) {
            best = (*id).clone();
            least_loss = Some(candidate);
        }
    }
    (best != running).then_some(best)
}

/// Why the host rotated, for the library control log and the next brief.
pub(crate) fn reason(
    running: &str,
    target: &str,
    results: &[StrategySessionResult],
    target_lost: bool,
) -> String {
    let net = |id: &str| {
        results
            .iter()
            .find(|result| result.strategy_id == id)
            .and_then(|result| result.net_pnl_after_costs.clone())
    };
    let left = net(running).unwrap_or_else(|| "no lot".into());
    let why = if target_lost {
        "lost least"
    } else {
        "has not lost this session"
    };
    match net(target) {
        Some(net) => format!(
            "host rotation: {running} ran and lost this session ({left} after costs); {target} {why} ({net})"
        ),
        None => format!(
            "host rotation: {running} ran and lost this session ({left} after costs); {target} {why}"
        ),
    }
}

/// Whether this session's own results say the strategy ran and lost.
pub(crate) fn lost(results: &[StrategySessionResult], id: &str) -> bool {
    results
        .iter()
        .find(|result| result.strategy_id == id)
        .is_some_and(|result| result.lost_this_session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(id: &str, net: Option<&str>) -> StrategySessionResult {
        StrategySessionResult {
            strategy_id: id.into(),
            selected_at_ms: Some(1),
            selected_reason: None,
            outcomes: Default::default(),
            evaluations: 1,
            applied_actions: 1,
            refused_actions: 0,
            fills: 1,
            net_pnl_after_costs: net.map(str::to_owned),
            ran: true,
            lost_this_session: net.is_some_and(|net| Amount::parse(net).unwrap() < Amount::ZERO),
        }
    }

    fn alternatives(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn only_a_strategy_that_ran_and_lost_this_session_rotates() {
        let results = [result("fallback:won", Some("120"))];
        let fallbacks = alternatives(&["fallback:won", "fallback:other"]);
        assert_eq!(target("fallback:won", &results, &fallbacks), None);
        // No result at all: the book never saw it open a lot, so it did not
        // lose one either, and the rule keeps it.
        assert_eq!(target("fallback:absent", &results, &fallbacks), None);
    }

    #[test]
    fn the_first_alternative_that_has_not_lost_today_wins() {
        let results = [
            result("fallback:lost", Some("-120")),
            result("fallback:tried", Some("-40")),
        ];
        let fallbacks = alternatives(&["fallback:lost", "fallback:tried", "accepted"]);
        assert_eq!(
            target("fallback:lost", &results, &fallbacks),
            Some("accepted".into())
        );
        // The running strategy is never its own rotation.
        assert_eq!(
            target("fallback:lost", &results, &alternatives(&["fallback:lost"])),
            None
        );
    }

    #[test]
    fn when_every_alternative_lost_the_smallest_loss_wins_and_ties_keep() {
        let results = [
            result("fallback:a", Some("-120")),
            result("fallback:b", Some("-60")),
            result("fallback:c", Some("-90")),
        ];
        let fallbacks = alternatives(&["fallback:a", "fallback:b", "fallback:c"]);
        assert_eq!(
            target("fallback:a", &results, &fallbacks),
            Some("fallback:b".into())
        );
        // Equal losses keep the running strategy: no flip between equals.
        let tied = [
            result("fallback:a", Some("-60")),
            result("fallback:b", Some("-60")),
        ];
        assert_eq!(
            target(
                "fallback:a",
                &tied,
                &alternatives(&["fallback:a", "fallback:b"])
            ),
            None
        );
    }

    #[test]
    fn the_reason_names_both_results_after_costs() {
        let results = [
            result("fallback:a", Some("-120")),
            result("fallback:b", Some("-60")),
        ];
        let reason = self::reason("fallback:a", "fallback:b", &results, true);
        assert!(
            reason.contains("fallback:a ran and lost this session (-120"),
            "{reason}"
        );
        assert!(reason.contains("fallback:b lost least (-60)"), "{reason}");
    }
}
