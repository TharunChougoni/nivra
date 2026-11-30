//! Upstox V3 limits are per user, including when modes share a socket.
use std::collections::BTreeSet;

pub(super) const SINGLE_LTPC: usize = 5_000;
pub(super) const MIXED_LTPC: usize = 2_000;
pub(super) const MIXED_FULL: usize = 1_500;
const BATCH_SIZE: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Plan {
    pub ltpc: BTreeSet<String>,
    pub full: BTreeSet<String>,
}

impl Plan {
    // The stable LTPC core excludes promoted names. Index keys already have
    // priority in the supplied core. Remaining names are covered by REST.
    pub fn mixed(core: &BTreeSet<String>, full: BTreeSet<String>) -> Self {
        Self {
            ltpc: core.difference(&full).cloned().collect(),
            full,
        }
    }

    pub fn keys(&self) -> BTreeSet<String> {
        self.ltpc.union(&self.full).cloned().collect()
    }

    pub fn changes<'a>(
        &'a self,
        next: &'a Self,
    ) -> impl Iterator<Item = (&'static str, &'static str, Vec<String>)> + 'a {
        // Release both pools before adding to either pool. A swap can occur
        // when both pools are already at the combined subscription ceiling.
        [
            ("unsub", "ltpc", self.ltpc.difference(&next.ltpc)),
            ("unsub", "full", self.full.difference(&next.full)),
            ("sub", "ltpc", next.ltpc.difference(&self.ltpc)),
            ("sub", "full", next.full.difference(&self.full)),
        ]
        .into_iter()
        .flat_map(|(method, mode, keys)| {
            let keys: Vec<_> = keys.cloned().collect();
            keys.chunks(BATCH_SIZE)
                .map(|part| (method, mode, part.to_vec()))
                .collect::<Vec<_>>()
        })
    }
}

pub(super) fn promoted(
    held: impl IntoIterator<Item = String>,
    ranked: impl IntoIterator<Item = String>,
    desired: usize,
) -> Result<BTreeSet<String>, &'static str> {
    let mut full: BTreeSet<_> = held.into_iter().collect();
    if full.len() > MIXED_FULL {
        return Err("feed_held_subscription_limit");
    }
    for key in ranked {
        if full.len() >= desired.min(MIXED_FULL) {
            break;
        }
        full.insert(key);
    }
    Ok(full)
}

/// One scanner REST read. `Universe` walks every name for the metadata the
/// screens need; `Overflow` reads a price for names outside the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestChunk {
    Universe { start: usize, end: usize },
    Overflow { start: usize, end: usize },
}

/// Where the scanner's REST reads stand.
pub(crate) struct RestPosition {
    pub universe_cursor: usize,
    pub overflow_cursor: usize,
    pub last_walk_ms: i64,
}

/// Pick the next scanner read. Unstreamed names get every read except the
/// universe walk, paced to finish one pass in half of `metadata_stale_ms`;
/// the other half absorbs the read interval rounding each step up.
pub(crate) fn next_rest_chunk(
    at: &RestPosition,
    universe: usize,
    overflow: usize,
    batch: usize,
    now: i64,
    metadata_stale_ms: i64,
) -> RestChunk {
    let walk_chunks = universe.div_ceil(batch).max(1) as i64;
    let walk_due = now - at.last_walk_ms >= metadata_stale_ms / 2 / walk_chunks;
    if overflow == 0 || walk_due {
        let start = if at.universe_cursor < universe {
            at.universe_cursor
        } else {
            0
        };
        return RestChunk::Universe {
            start,
            end: (start + batch).min(universe),
        };
    }
    let start = if at.overflow_cursor < overflow {
        at.overflow_cursor
    } else {
        0
    };
    RestChunk::Overflow {
        start,
        end: (start + batch).min(overflow),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unstreamed_names_refresh_every_few_reads_while_the_walk_keeps_metadata_fresh() {
        // 2,779 names, 780 outside the stream, 500 keys a read, one read per
        // 8 s, metadata stale after 300 s.
        let (universe, overflow, batch, stale) = (2_779, 780, 500, 300_000);
        let mut at = RestPosition {
            universe_cursor: 0,
            overflow_cursor: 0,
            last_walk_ms: 0,
        };
        let mut overflow_reads = Vec::new();
        let mut walk_done_at = None;
        for read in 0..60 {
            let now = 1_000_000 + read * 8_000;
            match next_rest_chunk(&at, universe, overflow, batch, now, stale) {
                RestChunk::Universe { end, .. } => {
                    at.universe_cursor = end;
                    at.last_walk_ms = now;
                    if end == universe && walk_done_at.is_none() {
                        walk_done_at = Some(now - 1_000_000);
                    }
                }
                RestChunk::Overflow { start, end } => {
                    overflow_reads.push((now, start));
                    at.overflow_cursor = end;
                }
            }
        }
        // Each unstreamed name is read again within 4 reads (32 s).
        let starts: Vec<_> = overflow_reads.iter().filter(|(_, s)| *s == 0).collect();
        assert!(
            starts.windows(2).all(|w| w[1].0 - w[0].0 <= 4 * 8_000),
            "{starts:?}"
        );
        // The whole universe is walked before its metadata goes stale.
        assert!(walk_done_at.unwrap() <= stale, "{walk_done_at:?}");

        // Without unstreamed names every read walks the universe.
        assert_eq!(
            next_rest_chunk(&at, universe, 0, batch, 0, stale),
            RestChunk::Universe {
                start: at.universe_cursor % universe,
                end: (at.universe_cursor % universe + batch).min(universe)
            }
        );
    }

    #[test]
    fn mixed_plan_pins_holdings_and_releases_old_modes_before_subscribing() {
        let core = (0..MIXED_LTPC).map(|key| format!("k{key}")).collect();
        let desired = promoted(
            ["held".into(), "k0".into(), "k0".into()],
            ["k1".into(), "k2".into(), "k3".into()],
            3,
        )
        .unwrap();
        assert_eq!(
            desired,
            BTreeSet::from(["held".into(), "k0".into(), "k1".into()])
        );
        let current = Plan::mixed(&core, desired);
        assert_eq!(current.ltpc.len(), MIXED_LTPC - 2);
        let next = Plan::mixed(
            &core,
            BTreeSet::from(["held".into(), "k0".into(), "k2".into()]),
        );
        assert_eq!(
            current.changes(&next).collect::<Vec<_>>(),
            [
                ("unsub", "ltpc", vec!["k2".into()]),
                ("unsub", "full", vec!["k1".into()]),
                ("sub", "ltpc", vec!["k1".into()]),
                ("sub", "full", vec!["k2".into()]),
            ]
        );
        assert_eq!(
            promoted(["held".into()], ["k0".into()], 0).unwrap(),
            BTreeSet::from(["held".into()])
        );
        assert!(promoted((0..=MIXED_FULL).map(|n| n.to_string()), [], 0).is_err());
    }
}
