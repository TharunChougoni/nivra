//! Local synthetic probe for the feed reader and observation preparation.
use super::*;
use crate::runtime::{
    controller_events::{Event, Inbox},
    strategy::{
        Market, Observation,
        selection::{Screen, Selection, executable},
    },
};
use nivra_core::execution::Portfolio;
use std::time::Instant;

const RATE: usize = 540;
const DURATION: Duration = Duration::from_secs(6);
const NAMES: usize = 2_000;
const FULL: usize = 20;

fn cpu_ns() -> u64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
#[ignore = "synthetic timing probe; set NIVRA_FEED_LOAD=1 and run in release mode"]
fn synthetic_feed_load() {
    if std::env::var_os("NIVRA_FEED_LOAD").is_none() {
        return;
    }
    if std::env::var_os("NIVRA_FEED_LOCK").is_some() {
        full_lock_probe();
        return;
    }
    for _ in 0..5 {
        sample(false);
        sample(true);
    }
}

fn sample(loaded: bool) {
    let instruments = (0..NAMES)
        .map(|n| {
            serde_json::from_value::<Instrument>(json!({
                "key":format!("NSE_EQ|LOAD{n:04}"),"symbol":format!("LOAD{n:04}"),
                "series":"EQ","tick":"0.05",
            }))
            .unwrap()
        })
        .collect::<Vec<_>>();
    let keys: BTreeSet<_> = instruments.iter().map(|i| i.key.clone()).collect();
    let selected: BTreeSet<_> = keys.iter().take(FULL).cloned().collect();
    let index = instruments
        .iter()
        .map(|i| (i.key.clone(), i.clone()))
        .collect::<BTreeMap<_, _>>();
    let settings = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        ..Settings::default()
    };
    let inbox = Inbox::new();
    let now = millis();
    let point = Point {
        price: Price::parse("100").unwrap(),
        source: now - 10,
        receipt: now - 10,
        sequence: 0,
        last_trade: now - 10,
        prior_close: None,
        depth: None,
        open_interest: None,
        buy_quantity: None,
        sell_quantity: None,
    };
    let live = Socket {
        connected: true,
        connected_since: Some(now),
        last_activity: Some(now),
        last_tick: Some(now),
        ..Socket::default()
    };
    let cache = Arc::new(Mutex::new(Cache {
        ltpc: Socket {
            points: keys
                .iter()
                .map(|key| {
                    let price = if selected.contains(key) {
                        Price::parse("90").unwrap()
                    } else {
                        point.price
                    };
                    (
                        key.clone(),
                        Point {
                            price,
                            ..point.clone()
                        },
                    )
                })
                .collect(),
            ..live
        },
        full: Socket {
            connected: true,
            last_activity: Some(now),
            ..Socket::default()
        },
        screening_keys: keys.clone(),
        strategy_keys: selected.clone(),
        controller_notify: Some(inbox.notify()),
        ..Cache::default()
    }));
    let all: Vec<String> = keys.iter().cloned().collect();
    let mut ltpc_link = super::ltpc_link(&all, &settings, &cache);
    ltpc_link.current = keys.clone();
    ltpc_link.token_checked = now;
    let (mut full_link, _) = super::full_link(&settings, &cache);
    full_link.current = selected.clone();
    full_link.token_checked = now;
    let worker = Worker {
        cache,
        wanted: None,
        universe: keys,
        cancelled: Default::default(),
        handles: Vec::new(),
        settings: settings.clone(),
    };
    let bytes = full_fixture();
    let full = Response::decode(bytes.as_slice())
        .unwrap()
        .feeds
        .into_values()
        .next()
        .unwrap();
    let ltpc = Response::decode(frame(now, 102.0).as_slice())
        .unwrap()
        .feeds
        .into_values()
        .next()
        .unwrap();
    let start = Instant::now();
    let end = start + DURATION;
    let reader = thread::spawn(move || {
        let mut transport = Mock {
            revision: "fixture".into(),
            polls: VecDeque::new(),
            subscriptions: Vec::new(),
            changes: Vec::new(),
            active: true,
        };
        let reader_cpu = cpu_ns();
        let mut poll_returns = 0;
        if loaded {
            for n in 0..RATE * DURATION.as_secs() as usize {
                let deadline = start + Duration::from_secs_f64(n as f64 / RATE as f64);
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                let receipt = millis();
                let full_message = n.is_multiple_of(NAMES / FULL);
                let index = if full_message {
                    (n / (NAMES / FULL)) % FULL
                } else {
                    FULL + n % (NAMES - FULL)
                };
                let key = &ltpc_link.keys[index];
                let payload = Response {
                    kind: 1,
                    current_ts: receipt - 1,
                    feeds: BTreeMap::from([(
                        key.clone(),
                        if full_message {
                            full.clone()
                        } else {
                            ltpc.clone()
                        },
                    )]),
                    market_info: None,
                };
                let link = if full_message {
                    &mut full_link
                } else {
                    &mut ltpc_link
                };
                link.ingest(&mut transport, &payload.encode_to_vec(), receipt);
                poll_returns += 1;
            }
        } else {
            while Instant::now() < end {
                thread::sleep(Duration::from_millis(
                    ltpc_link.settings.read_poll_timeout_ms
                        + ltpc_link.settings.worker_idle_sleep_ms,
                ));
                poll_returns += 1;
            }
        }
        let cache = ltpc_link.cache.lock().unwrap();
        (
            cpu_ns() - reader_cpu,
            cache.ltpc.ticks_total + cache.full.ticks_total,
            cache.ltpc.invalid + cache.full.invalid,
            poll_returns,
        )
    });

    let mut scan = Scanner::default();
    let mut selection = Selection::default();
    let screen =
        Screen::parse(&json!({"promotion":{"order":"rising","min_move_bps":300}})).unwrap();
    let costs =
        serde_json::from_str(include_str!("../../../../../../fixtures/paper-costs.json")).unwrap();
    let mut p = Portfolio::new();
    p.sizing = Some(crate::runtime::tests::test_sleeves("5000", "0").policies());
    let mut refresh_at = start;
    let mut notifications = 0;
    let mut refreshes = 0;
    let mut wait_returns = 0;
    let mut observations = 0;
    let mut full_updates = 0;
    let controller_cpu = cpu_ns();
    while Instant::now() < end {
        if Instant::now() >= refresh_at {
            let snapshot = worker.snapshot().unwrap();
            let at = snapshot.now;
            observe_cache(
                &mut scan,
                &instruments,
                &snapshot.points,
                &settings,
                at,
                snapshot.activity,
                None,
            )
            .unwrap();
            selection.refresh(
                &scan,
                at,
                screen.as_ref(),
                &BTreeSet::new(),
                instruments.iter().take(FULL).map(|i| i.key.as_str()),
                FULL,
            );
            refresh_at += Duration::from_secs(1);
            refreshes += 1;
        }
        let events = inbox.wait(
            refresh_at
                .min(end)
                .saturating_duration_since(Instant::now()),
        );
        wait_returns += 1;
        if !events.contains(Event::Feed) {
            continue;
        }
        notifications += 1;
        let updates = worker.drain_depth().unwrap();
        let now = millis();
        full_updates += updates.prospects.len();
        for (key, point) in updates.prospects {
            observe_point(
                &mut scan,
                &index[&key],
                &point,
                &settings,
                now,
                Some(point.receipt),
            )
            .unwrap();
        }
        let prospects = selection.prospects(&scan, now, FULL, |key| {
            executable(&scan, key, now).is_some()
        });
        let quotes = prospects
            .iter()
            .filter_map(|p| executable(&scan, &p.key, now).map(|q| (p.key.clone(), q)))
            .collect::<BTreeMap<_, _>>();
        if !quotes.is_empty() {
            let obs = Observation::new(now, Market::Cash(&prospects), &quotes, &p, &index, &costs)
                .unwrap();
            std::hint::black_box(obs.frame());
            observations += 1;
        }
    }
    let controller_cpu = cpu_ns() - controller_cpu;
    let (reader_cpu, messages, invalid, poll_returns) = reader.join().unwrap();
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "feed_load loaded={loaded} seconds={seconds:.3} messages={messages} invalid={invalid} reader_cpu_ms={:.3} controller_cpu_ms={:.3} depth_notifications={notifications} poll_returns={poll_returns} wait_returns={wait_returns} refreshes={refreshes} full_updates={full_updates} observations={observations}",
        reader_cpu as f64 / 1e6,
        controller_cpu as f64 / 1e6
    );
    assert_eq!(invalid, 0);
    if loaded {
        assert_eq!(messages, (RATE * DURATION.as_secs() as usize) as u64);
        assert_eq!(observations, notifications);
        assert!(notifications > 0 && notifications < messages);
    } else {
        assert_eq!((messages, notifications, observations), (0, 0, 0));
    }
}

/// Socket B under a busy book writer: back-to-back Full frames, each carrying
/// held, shortlist and tape depth that the archive keeps, while a writer
/// drains depth and envelopes every millisecond and times each cache lock.
fn full_lock_probe() {
    const FRAMES: usize = 20_000;
    const HELD: usize = 5;
    const SHORTLIST: usize = 40;
    const TAPE: usize = 15;
    let keys: Vec<String> = (0..HELD + SHORTLIST + TAPE)
        .map(|n| format!("NSE_EQ|LOCK{n:04}"))
        .collect();
    let settings = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        ..Settings::default()
    };
    let now = millis();
    let cache = Arc::new(Mutex::new(Cache {
        full: Socket {
            connected: true,
            connected_since: Some(now),
            last_activity: Some(now),
            ..Socket::default()
        },
        held: keys[..HELD].iter().cloned().collect(),
        strategy_keys: keys[HELD..HELD + SHORTLIST].iter().cloned().collect(),
        shortlist_keys: keys[HELD..HELD + SHORTLIST].iter().cloned().collect(),
        tape_keys: keys[HELD + SHORTLIST..].iter().cloned().collect(),
        ..Cache::default()
    }));
    let (mut link, _) = super::full_link(&settings, &cache);
    link.current = keys.iter().cloned().collect();
    link.token_checked = now;
    // What a reconcile leaves the link: every key here is archived.
    link.archived = keys.iter().cloned().collect();
    let full = Response::decode(full_fixture().as_slice())
        .unwrap()
        .feeds
        .into_values()
        .next()
        .unwrap();
    let payloads: Vec<Vec<u8>> = (0..64)
        .map(|n| {
            Response {
                kind: 1,
                current_ts: now + n,
                feeds: keys.iter().map(|key| (key.clone(), full.clone())).collect(),
                market_info: None,
            }
            .encode_to_vec()
        })
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let cache = cache.clone();
        let done = done.clone();
        thread::spawn(move || {
            let mut waits = Vec::new();
            let (mut envelopes, mut dropped, mut held) = (0usize, 0u64, 0usize);
            while !done.load(Ordering::Acquire) {
                let asked = Instant::now();
                let mut c = cache.lock().unwrap();
                waits.push(asked.elapsed().as_nanos() as u64);
                held += std::mem::take(&mut c.depth_updates).held.len();
                let (taken, gave_way) = c.take_archive();
                drop(c);
                envelopes += taken.len();
                dropped += gave_way;
                thread::sleep(Duration::from_millis(1));
            }
            let mut c = cache.lock().unwrap();
            held += std::mem::take(&mut c.depth_updates).held.len();
            let (taken, gave_way) = c.take_archive();
            (waits, envelopes + taken.len(), dropped + gave_way, held)
        })
    };
    let mut transport = Mock {
        revision: "fixture".into(),
        polls: VecDeque::new(),
        subscriptions: Vec::new(),
        changes: Vec::new(),
        active: true,
    };
    let started = Instant::now();
    let cpu = cpu_ns();
    for n in 0..FRAMES {
        // Each frame's source clock moves on, so every point replaces the last.
        let bytes = &payloads[n % payloads.len()];
        let receipt = now + (n % payloads.len()) as i64 + 1;
        link.ingest(&mut transport, bytes, receipt);
        if n % payloads.len() == payloads.len() - 1 {
            cache.lock().unwrap().full.points.clear();
        }
    }
    let ingest_cpu = cpu_ns() - cpu;
    let seconds = started.elapsed().as_secs_f64();
    done.store(true, Ordering::Release);
    let (mut waits, envelopes, dropped, held) = writer.join().unwrap();
    waits.sort_unstable();
    let pct = |p: f64| waits[((waits.len() - 1) as f64 * p) as usize] as f64 / 1e3;
    let c = cache.lock().unwrap();
    println!(
        "full_lock frames={FRAMES} points_per_frame={} seconds={seconds:.3} ingest_us_per_frame={:.2} ingest_cpu_ms={:.1} writer_locks={} wait_us_p50={:.2} wait_us_p99={:.2} wait_us_max={:.2} envelopes={envelopes} archive_dropped={dropped} held_queued={held} invalid={} ticks={}",
        keys.len(),
        seconds * 1e6 / FRAMES as f64,
        ingest_cpu as f64 / 1e6,
        waits.len(),
        pct(0.5),
        pct(0.99),
        *waits.last().unwrap() as f64 / 1e3,
        c.full.invalid,
        c.full.ticks_total,
    );
    assert_eq!(c.full.invalid, 0);
    assert_eq!(envelopes as u64 + dropped, 2 * FRAMES as u64);
}
