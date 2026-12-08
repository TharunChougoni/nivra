//! The research quote tape. Every name that reaches the live top K rides the
//! shortlist depth read from that scan until `LINGER_MS` after it last ranked
//! there, so after-close replays have depth for every name the strategy
//! could have traded. It first rides socket B's pushed Full depth, and only a
//! name the socket has no room for joins the REST read (#53).
use super::super::agent::Ranked;
use std::collections::{BTreeMap, BTreeSet};

/// How long a name stays on the tape after it leaves the top K.
pub(super) const LINGER_MS: i64 = 30 * 60_000;

#[derive(Default)]
pub(super) struct TapeWatch {
    /// Watched instrument key and the end of its watch, epoch ms.
    until: BTreeMap<String, i64>,
}

impl TapeWatch {
    pub(super) fn observe(&mut self, now: i64, ranking: &[Ranked], top_k: usize) {
        for row in ranking.iter().take(top_k) {
            self.until
                .insert(row.instrument_key.clone(), now.saturating_add(LINGER_MS));
        }
        self.until.retain(|_, until| *until >= now);
    }

    pub(super) fn len(&self) -> usize {
        self.until.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.until.is_empty()
    }

    /// The watched keys, for socket B's demand. The socket takes what it has
    /// room for, so a watched name's depth arrives on the push.
    pub(super) fn watched(&self) -> impl Iterator<Item = &String> {
        self.until.keys()
    }

    /// The keys one REST depth read covers: the shortlist first, then watched
    /// names, most recently ranked first, up to `cap` keys. A key socket B
    /// carries is left out because its depth comes from the pushed frame;
    /// `dropped` counts only names no socket covers. Held names are skipped
    /// because the protection read covers them.
    pub(super) fn batch<'a>(
        &'a self,
        shortlist: &[&'a str],
        held: &BTreeSet<&str>,
        carried: &BTreeSet<String>,
        cap: usize,
    ) -> (Vec<&'a str>, usize) {
        let mut keys: Vec<&str> = shortlist
            .iter()
            .copied()
            .filter(|key| !carried.contains(*key))
            .collect();
        let mut watched: Vec<(&String, &i64)> = self
            .until
            .iter()
            .filter(|(key, _)| {
                !held.contains(key.as_str())
                    && !shortlist.contains(&key.as_str())
                    && !carried.contains(key.as_str())
            })
            .collect();
        watched.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let room = cap.saturating_sub(keys.len());
        let dropped = watched.len().saturating_sub(room);
        keys.extend(watched.into_iter().take(room).map(|(key, _)| key.as_str()));
        (keys, dropped)
    }
}
