//! Upstox V3 applies key limits per socket. A socket that carries one mode
//! gets that mode's individual limit, so Nivra opens one socket per mode.
use std::collections::BTreeSet;

const BATCH_SIZE: usize = 100;

/// The subscription mode a socket carries. Never mixed on one socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SocketMode {
    /// Last price only: the whole cash universe and the index keys.
    Ltpc,
    /// First-level depth: held names, the shortlist and derivatives.
    Full,
}

impl SocketMode {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::Ltpc => "ltpc",
            Self::Full => "full",
        }
    }

    /// The individual limit of a single-mode socket.
    pub(crate) const fn limit(self) -> usize {
        match self {
            Self::Ltpc => 5_000,
            Self::Full => 2_000,
        }
    }
}

/// What socket B should carry, highest priority first. Held keys are never
/// dropped; the other groups fill the room that is left in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FullDemand {
    pub held: BTreeSet<String>,
    /// The tradeable option chain.
    pub chain: Vec<String>,
    /// Strategy and ranking shortlist, already cut to its slot count.
    pub shortlist: Vec<String>,
    /// Derivative context families in priority order.
    pub families: Vec<String>,
}

/// The keys socket B subscribes, and the shortlist keys that made it in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FullPlan {
    pub keys: BTreeSet<String>,
    pub shortlist: BTreeSet<String>,
}

pub(crate) fn full_plan(demand: &FullDemand) -> Result<FullPlan, &'static str> {
    let limit = SocketMode::Full.limit();
    if demand.held.len() > limit {
        return Err("feed_held_subscription_limit");
    }
    let mut plan = FullPlan {
        keys: demand.held.clone(),
        shortlist: BTreeSet::new(),
    };
    for key in &demand.chain {
        if plan.keys.len() >= limit {
            return Ok(plan);
        }
        plan.keys.insert(key.clone());
    }
    for key in &demand.shortlist {
        if plan.keys.len() >= limit {
            return Ok(plan);
        }
        if !demand.held.contains(key) {
            plan.shortlist.insert(key.clone());
        }
        plan.keys.insert(key.clone());
    }
    for key in &demand.families {
        if plan.keys.len() >= limit {
            break;
        }
        plan.keys.insert(key.clone());
    }
    Ok(plan)
}

/// Release keys before adding them, in provider-sized batches.
pub(crate) fn changes(
    current: &BTreeSet<String>,
    next: &BTreeSet<String>,
) -> Vec<(&'static str, Vec<String>)> {
    [
        ("unsub", current.difference(next)),
        ("sub", next.difference(current)),
    ]
    .into_iter()
    .flat_map(|(method, keys)| {
        let keys: Vec<_> = keys.cloned().collect();
        keys.chunks(BATCH_SIZE)
            .map(|part| (method, part.to_vec()))
            .collect::<Vec<_>>()
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}{i}")).collect()
    }

    #[test]
    fn full_socket_pins_holdings_and_never_exceeds_its_individual_limit() {
        let limit = SocketMode::Full.limit();
        assert_eq!(limit, 2_000);
        assert_eq!(SocketMode::Ltpc.limit(), 5_000);
        let demand = FullDemand {
            held: BTreeSet::from(["held".into(), "s0".into()]),
            chain: keys("c", 82),
            shortlist: keys("s", 40),
            families: keys("f", 344),
        };
        let plan = full_plan(&demand).unwrap();
        assert_eq!(plan.keys.len(), 2 + 82 + 39 + 344);
        assert!(plan.keys.contains("held"));
        assert_eq!(plan.shortlist.len(), 39, "a held name is not a prospect");
        assert!(!plan.shortlist.contains("s0"));

        // Families give way first, then the shortlist; holdings never do.
        let crowded = FullDemand {
            held: keys("h", 1_990).into_iter().collect(),
            chain: keys("c", 5),
            shortlist: keys("s", 40),
            families: keys("f", 344),
        };
        let plan = full_plan(&crowded).unwrap();
        assert_eq!(plan.keys.len(), limit);
        assert!(keys("h", 1_990).iter().all(|key| plan.keys.contains(key)));
        assert!(keys("c", 5).iter().all(|key| plan.keys.contains(key)));
        assert_eq!(plan.shortlist.len(), 5);
        assert!(!plan.keys.iter().any(|key| key.starts_with('f')));

        let too_many = FullDemand {
            held: keys("h", limit + 1).into_iter().collect(),
            ..FullDemand::default()
        };
        assert_eq!(full_plan(&too_many), Err("feed_held_subscription_limit"));
    }

    #[test]
    fn changes_release_before_subscribing_in_batches() {
        let current: BTreeSet<_> = keys("a", 150).into_iter().collect();
        let next: BTreeSet<_> = keys("b", 120).into_iter().chain(["a0".into()]).collect();
        let changes = changes(&current, &next);
        let methods: Vec<_> = changes.iter().map(|(m, k)| (*m, k.len())).collect();
        assert_eq!(
            methods,
            [("unsub", 100), ("unsub", 49), ("sub", 100), ("sub", 20)]
        );
        assert!(super::changes(&next, &next).is_empty());
    }
}
