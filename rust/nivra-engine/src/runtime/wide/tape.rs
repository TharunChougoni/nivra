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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_k_names_stay_on_the_depth_read_until_the_linger_ends() {
        let ranked = |keys: &[&str]| -> Vec<Ranked> {
            keys.iter()
                .map(|key| Ranked {
                    instrument_key: (*key).into(),
                    score: 20.0,
                })
                .collect()
        };
        let mut tape = TapeWatch::default();
        tape.observe(0, &ranked(&["A", "B", "C"]), 2);
        tape.observe(60_000, &ranked(&["C", "A", "B"]), 2);
        assert_eq!(tape.len(), 3, "B stays watched after it leaves the top K");

        let held = BTreeSet::from(["A"]);
        let carried = BTreeSet::from(["S".to_owned()]);
        let (keys, dropped) = tape.batch(&["S", "C"], &held, &carried, 10);
        assert_eq!(
            keys,
            ["C", "B"],
            "shortlist first, held, carried and duplicates skipped"
        );
        assert_eq!(dropped, 0);
        let (keys, dropped) = tape.batch(&["S", "T"], &BTreeSet::new(), &BTreeSet::new(), 3);
        assert_eq!(
            keys,
            ["S", "T", "A"],
            "a most recently ranked name fills the room"
        );
        assert_eq!(dropped, 2, "the batch had no room for C and B");

        // Socket B's keys read depth from the pushed frame and take no REST
        // room: only the unstreamed tail is left in the read.
        let carried = ["S", "T", "A", "B", "C"]
            .map(str::to_owned)
            .into_iter()
            .collect();
        let (keys, dropped) = tape.batch(&["S", "T"], &BTreeSet::new(), &carried, 2);
        assert!(keys.is_empty(), "the socket carries the whole batch");
        assert_eq!(dropped, 0, "a carried name is covered, never dropped");
        let carried = BTreeSet::from(["C".to_owned()]);
        let held = BTreeSet::from(["A"]);
        let (keys, dropped) = tape.batch(&["S", "T"], &held, &carried, 2);
        assert_eq!(
            (keys, dropped),
            (vec!["S", "T"], 1),
            "the uncovered names take the room; the carried C is covered"
        );

        tape.observe(LINGER_MS + 1, &[], 2);
        assert_eq!(tape.len(), 2, "B's watch ended; A and C ranked later");
        tape.observe(60_000 + LINGER_MS + 1, &[], 2);
        assert_eq!(tape.len(), 0);
    }
}
