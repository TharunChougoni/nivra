//! Reads, checks and hashes tape events on a second thread, a bounded
//! distance ahead of the replay that consumes them.
use crate::runtime::Result;
use nivra_cli::strategy_actions::EventCheck;
use nivra_core::historical::Event;
use sha2::{Digest as _, Sha256};
use std::sync::mpsc;
use std::thread::{Scope, ScopedJoinHandle};

/// Events the reader may hold ahead of the replay.
const AHEAD: usize = 64;

pub(super) struct Prefetch<'scope> {
    events: mpsc::Receiver<std::result::Result<Event, String>>,
    digest: ScopedJoinHandle<'scope, String>,
}

impl<'scope> Prefetch<'scope> {
    /// Each event passes `check` and enters the `nivra-replay-events-v1`
    /// digest, in tape order, before the replay receives it. The reader stops
    /// after the first error, or when the replay drops its end.
    pub(super) fn spawn<'env: 'scope>(
        scope: &'scope Scope<'scope, 'env>,
        events: Box<dyn Iterator<Item = Result<Event>> + Send + 'env>,
        mut check: EventCheck<'env>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(AHEAD);
        let digest = scope.spawn(move || {
            let mut digest = Sha256::new();
            digest.update(b"nivra-replay-events-v1\0");
            let mut encoding = Vec::new();
            for event in events {
                let event = event.map_err(|error| error.to_string()).and_then(|event| {
                    check.event(&event)?;
                    encoding.clear();
                    event.encode(&mut encoding);
                    digest.update(&encoding);
                    Ok(event)
                });
                let failed = event.is_err();
                if sender.send(event).is_err() || failed {
                    break;
                }
            }
            digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        });
        Self {
            events: receiver,
            digest,
        }
    }

    /// The digest of every event the reader passed on.
    pub(super) fn digest(self) -> String {
        drop(self.events);
        self.digest
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

impl Iterator for Prefetch<'_> {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        self.events
            .recv()
            .ok()
            .map(|event| event.map_err(Into::into))
    }
}
