//! Upstox V3 applies key limits per socket. A socket that carries one mode
//! gets that mode's individual limit, so Nivra opens one socket per mode.
//!
//! The provider also publishes a smaller mixed pool for a socket that carries
//! several modes (2,000 LTPC, 1,500 Full). Nivra never mixes modes on one
//! socket, so each socket is planned to the number it can carry (#53):
//! socket A to LTPC's individual 5,000, and socket B to 1,500 — the smaller
//! Full pool, taken as the budget because the Full socket always runs beside
//! the LTPC socket.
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

    /// The keys one socket may carry. LTPC is the individual limit the paper
    /// host streams 2,766 cash names under; Full is the mixed-layout pool,
    /// because socket B always runs beside socket A.
    pub(crate) const fn limit(self) -> usize {
        match self {
            Self::Ltpc => 5_000,
            Self::Full => 1_500,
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
    /// The research tape's watched names, most recently ranked first. They
    /// ride the socket for after-close replay evidence instead of an 8 s REST
    /// depth poll; a watched name the socket has no room for keeps its read.
    pub tape: Vec<String>,
}

/// The keys socket B subscribes, and the shortlist keys that made it in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FullPlan {
    pub keys: BTreeSet<String>,
    pub shortlist: BTreeSet<String>,
    /// The tape's watched names the socket carries, for feed health.
    pub tape: BTreeSet<String>,
}

pub(crate) fn full_plan(demand: &FullDemand) -> Result<FullPlan, &'static str> {
    let limit = SocketMode::Full.limit();
    if demand.held.len() > limit {
        return Err("feed_held_subscription_limit");
    }
    let mut plan = FullPlan {
        keys: demand.held.clone(),
        shortlist: BTreeSet::new(),
        tape: BTreeSet::new(),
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
    // The tape is replay evidence, not live context: it takes the room the
    // live demand leaves, and a watched name with no room stays on REST.
    for key in &demand.tape {
        if plan.keys.len() >= limit {
            break;
        }
        if plan.keys.insert(key.clone()) {
            plan.tape.insert(key.clone());
        }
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
        assert_eq!(limit, 1_500, "the mixed-layout Full pool");
        assert_eq!(SocketMode::Ltpc.limit(), 5_000);
        let demand = FullDemand {
            held: BTreeSet::from(["held".into(), "s0".into()]),
            chain: keys("c", 82),
            shortlist: keys("s", 40),
            families: keys("f", 344),
            ..FullDemand::default()
        };
        let plan = full_plan(&demand).unwrap();
        assert_eq!(plan.keys.len(), 2 + 82 + 39 + 344);
        assert!(plan.keys.contains("held"));
        assert_eq!(plan.shortlist.len(), 39, "a held name is not a prospect");
        assert!(!plan.shortlist.contains("s0"));

        // The tape rides the socket after the live demand, and a name it
        // already carries for another reason is not tape evidence.
        let watched = FullDemand {
            held: BTreeSet::from(["held".into()]),
            chain: keys("c", 2),
            shortlist: keys("s", 3),
            families: keys("f", 4),
            tape: [
                "s0".to_owned(),
                "t0".to_owned(),
                "t1".to_owned(),
                "held".to_owned(),
            ]
            .to_vec(),
        };
        let plan = full_plan(&watched).unwrap();
        assert_eq!(
            plan.tape,
            BTreeSet::from(["t0".to_owned(), "t1".to_owned()])
        );
        assert!(plan.keys.contains("t1"));

        // The tape gives way first, then the families, then the shortlist;
        // holdings never do.
        let crowded = FullDemand {
            held: keys("h", limit - 10).into_iter().collect(),
            chain: keys("c", 5),
            shortlist: keys("s", 40),
            families: keys("f", 344),
            tape: keys("t", 3),
        };
        let plan = full_plan(&crowded).unwrap();
        assert_eq!(plan.keys.len(), limit);
        assert!(
            keys("h", limit - 10)
                .iter()
                .all(|key| plan.keys.contains(key))
        );
        assert!(keys("c", 5).iter().all(|key| plan.keys.contains(key)));
        assert_eq!(plan.shortlist.len(), 5);
        assert!(!plan.keys.iter().any(|key| key.starts_with('f')));
        assert!(!plan.keys.iter().any(|key| key.starts_with('t')));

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
