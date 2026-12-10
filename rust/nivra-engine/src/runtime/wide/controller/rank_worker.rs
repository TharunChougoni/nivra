//! The universe rank, off the controller thread.
//!
//! Projecting and scoring every universe name costs far more than one pushed
//! frame, so it runs here and the controller keeps committing depth and
//! protecting positions meanwhile. The worker owns nothing of the book: it
//! reads an immutable [`RankRequest`] and hands back a [`RankResult`]. The
//! controller alone applies it to the shortlist, the tape and socket demand.
//!
//! One request slot and one result slot: a request the worker has not started
//! is replaced by a newer one, and an unread result by a newer result, so a
//! slow pass never builds a queue.
use super::Universe;
use crate::runtime::controller_events::{Event as ControllerEvent, Notify};
use crate::runtime::discovery;
use nivra_core::execution::Scanner;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Everything one rank reads, captured on the controller thread.
pub(in crate::runtime) struct RankRequest {
    /// The book reset that was current when the request was made. A result
    /// from an earlier epoch belongs to a book the controller has left.
    pub(in crate::runtime) epoch: u64,
    pub(in crate::runtime) scan: Scanner,
    /// The dated universe, shared: a request never copies it.
    pub(in crate::runtime) universe: Arc<Universe>,
    pub(in crate::runtime) settings: discovery::Settings,
    /// The clock the projection ages its samples against.
    pub(in crate::runtime) now: i64,
}

/// One finished rank.
pub(in crate::runtime) struct RankResult {
    pub(in crate::runtime) epoch: u64,
    /// The projection clock, which the dashboard ages it by.
    pub(in crate::runtime) ranked_at: i64,
    pub(in crate::runtime) instruments_scanned: usize,
    pub(in crate::runtime) projection: serde_json::Value,
    /// The built-in ranking, best first.
    pub(in crate::runtime) ranking: Vec<crate::runtime::agent::Ranked>,
    /// Scanner prospects for the shortlist, best first.
    pub(in crate::runtime) candidates: Vec<(String, Option<f64>)>,
    /// Time spent ranking on the worker.
    pub(in crate::runtime) elapsed: Duration,
}

impl RankRequest {
    fn rank(self) -> RankResult {
        let started = Instant::now();
        let instruments = &self.universe.instruments;
        let projection = discovery::project(&self.scan, instruments, &self.settings, self.now);
        RankResult {
            epoch: self.epoch,
            ranked_at: self.now,
            instruments_scanned: instruments.len(),
            ranking: crate::runtime::agent::service::ranking(&projection),
            candidates: discovery::candidates(&projection),
            projection,
            elapsed: started.elapsed(),
        }
    }
}

#[derive(Default)]
struct Slots {
    request: Option<RankRequest>,
    result: Option<RankResult>,
    running: bool,
    stop: bool,
    /// Requests replaced before the worker started them.
    coalesced: u64,
}

#[derive(Default)]
struct Shared {
    slots: Mutex<Slots>,
    ready: Condvar,
}

impl Shared {
    fn slots(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The rank thread. Dropping it stops the thread and joins it.
pub(in crate::runtime) struct RankWorker {
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
}

impl RankWorker {
    pub(in crate::runtime) fn start(notify: Notify) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("universe-rank".into())
            .spawn(move || run(&worker, &notify))?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    /// Ask for a rank. A request still waiting is replaced, never queued.
    pub(in crate::runtime) fn request(&self, request: RankRequest) {
        let mut slots = self.shared.slots();
        if slots.request.replace(request).is_some() {
            slots.coalesced = slots.coalesced.saturating_add(1);
        }
        drop(slots);
        self.shared.ready.notify_one();
    }

    /// The newest finished rank, once.
    pub(in crate::runtime) fn take(&self) -> Option<RankResult> {
        self.shared.slots().result.take()
    }

    /// True while a request waits or runs.
    pub(in crate::runtime) fn busy(&self) -> bool {
        let slots = self.shared.slots();
        slots.running || slots.request.is_some()
    }

    pub(in crate::runtime) fn coalesced(&self) -> u64 {
        self.shared.slots().coalesced
    }
}

impl Drop for RankWorker {
    fn drop(&mut self) {
        self.shared.slots().stop = true;
        self.shared.ready.notify_one();
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            eprintln!("universe_rank_worker_panicked");
        }
    }
}

fn run(shared: &Shared, notify: &Notify) {
    loop {
        let request = {
            let mut slots = shared
                .ready
                .wait_while(shared.slots(), |slots| {
                    !slots.stop && slots.request.is_none()
                })
                .unwrap_or_else(|e| e.into_inner());
            if slots.stop {
                return;
            }
            slots.running = true;
            slots.request.take().expect("signalled with a request")
        };
        let result = request.rank();
        {
            let mut slots = shared.slots();
            slots.running = false;
            slots.result = Some(result);
        }
        notify.signal(ControllerEvent::Rank);
    }
}
