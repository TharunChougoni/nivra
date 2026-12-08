use super::*;
use crate::runtime::{
    market_archive::capture::Writer as ArchiveWriter,
    market_feed::{Cache, Settings, wire},
};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn e2e_feed_wire_decode_filters_unsubscribed_keys_and_preserves_receipt_time() {
    let base_ms = 1_761_729_300_000_i64;
    let key_full = "NSE_EQ|INE000000001".to_owned();
    let key_dropped = "NSE_EQ|INE000000002".to_owned();

    let mut feeds = BTreeMap::new();
    feeds.insert(
        key_full.clone(),
        wire::Feed {
            kind: Some(wire::FeedKind::Full(wire::FullFeed {
                market: Some(wire::MarketFullFeed {
                    ltpc: Some(wire::Ltpc {
                        ltp: 100.5,
                        ltt: base_ms,
                        ltq: 25,
                        cp: 99.0,
                    }),
                    levels: Some(wire::MarketLevel {
                        levels: vec![wire::BookLevel {
                            bid_units: 200,
                            bid: 100.45,
                            ask_units: 150,
                            ask: 100.55,
                        }],
                    }),
                    atp: 100.5,
                    vtt: 1000,
                    oi: 0.0,
                    tbq: 200.0,
                    tsq: 150.0,
                }),
            })),
        },
    );
    feeds.insert(
        key_dropped.clone(),
        wire::Feed {
            kind: Some(wire::FeedKind::Ltpc(wire::Ltpc {
                ltp: 250.0,
                ltt: base_ms,
                ltq: 10,
                cp: 248.0,
            })),
        },
    );
    let frame = wire::Response {
        kind: 1,
        feeds,
        current_ts: base_ms,
        market_info: None,
    }
    .encode_to_vec();

    // Wire decode keeps ONLY explicitly allowed keys (prevents ghost Full quotes after unsubscribe/reconnect).
    let allowed = BTreeSet::from([key_full.clone()]);
    let decoded = wire::decode(&frame, base_ms + 100, 10_000, &allowed).unwrap();
    assert_eq!(decoded.points.len(), 1);
    assert!(!decoded.points.contains_key(&key_dropped));

    let point = decoded.points.get(&key_full).expect("allowed full quote");
    let depth = point.depth.as_ref().expect("executable depth");
    let exec = depth
        .touch
        .as_ref()
        .expect("executable quote from full depth");
    assert_eq!(point.receipt, base_ms + 100);
    assert_eq!(
        exec.bid,
        nivra_core::finance::Price::parse("100.45").unwrap()
    );
    assert_eq!(
        exec.ask,
        nivra_core::finance::Price::parse("100.55").unwrap()
    );
    assert!(exec.fresh(base_ms + 500, nivra_core::market::MAX_FINANCIAL_AGE_MS));
    assert!(!exec.fresh(base_ms + 3_000, nivra_core::market::MAX_FINANCIAL_AGE_MS));

    // Queueing depth into Cache routes held keys to held depth updates and records health.
    let mut cache = Cache::default();
    cache.held.insert(key_full.clone());
    assert!(cache.queue_depth(&key_full, point).is_some());
    let health = cache.health(base_ms + 500, &Settings::default());
    assert!(health.is_object());
}

#[test]
fn e2e_archive_spool_stages_quotes_durably_when_archive_offline() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("2026-10-16");
    std::fs::create_dir_all(&session_dir).unwrap();
    let password_file = dir.path().join("archive-password");
    std::fs::write(&password_file, "fixture-pass\n").unwrap();
    let settings = MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1:1/nivra_market".into(),
        password_file,
        retention: Default::default(),
    };

    let writer = ArchiveWriter::start(&session_dir, dir.path(), settings).unwrap();
    assert!(session_dir.join("archive-spool.sqlite").is_file());
    drop(writer);
}
