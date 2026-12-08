//! Public BOD metadata for authenticated display, isolated from execution admission.
use super::{Config, Result, data, digest, millis};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const COMPLETE: &str =
    "https://assets.upstox.com/market-quote/instruments/exchange/complete.json.gz";
pub use nivra_web::instrument_catalog::{
    Catalog, Display, Projection, Row, Settings, Source, project,
};

/// One worker per session. Public metadata I/O never delays a financial transaction.
pub(super) fn start(c: &Config, catalog: &Arc<Mutex<Option<Catalog>>>, started: &AtomicBool) {
    if started.load(Ordering::Acquire) {
        return;
    }
    let cash = match catalog.lock() {
        Ok(value) => value.as_ref().map(|catalog| catalog.cash.clone()),
        Err(_) => None,
    };
    let Some(cash) = cash else { return };
    if started.swap(true, Ordering::AcqRel) {
        return;
    }
    let c = c.clone();
    let catalog = Arc::clone(catalog);
    let worker_catalog = Arc::clone(&catalog);
    let session = c.session.to_string();
    let expected_hash = cash["source_hashes"]["upstox_nse_bod_sha256"].clone();
    let worker_session = session.clone();
    let worker_hash = expected_hash.clone();
    let work = std::thread::Builder::new()
        .name("instrument-display".into())
        .spawn(move || {
            let display = load(&c, &cash).map_err(|error| {
                let code = super::failure_code(error.as_ref());
                if code.starts_with("instrument_display_") {
                    code
                } else {
                    "instrument_display_source_invalid_or_unavailable".into()
                }
            });
            publish(&worker_catalog, &worker_session, &worker_hash, display);
        });
    if work.is_err() {
        publish(
            &catalog,
            &session,
            &expected_hash,
            Err("instrument_display_worker_unavailable".into()),
        );
    }
}
/// Nonblocking summary status; a catalog reader must not stall the paper loop.
pub(super) fn status(catalog: &Arc<Mutex<Option<Catalog>>>) -> Option<Value> {
    let catalog = catalog.try_lock().ok()?;
    Some(match catalog.as_ref().map(|catalog| &catalog.display) {
        None => json!({"status":"not_prepared"}),
        Some(None) => json!({"status":"loading"}),
        Some(Some(Err(_))) => {
            json!({"status":"unavailable","source_sha256":null,"received_at_ms":null})
        }
        Some(Some(Ok(display))) => {
            json!({"status":"ready","source_sha256":display.bod_sha256,"received_at_ms":display.received_at_ms})
        }
    })
}

fn publish(catalog: &Arc<Mutex<Option<Catalog>>>, session: &str, hash: &Value, display: Display) {
    if let Ok(mut catalog) = catalog.lock()
        && let Some(current) = catalog.as_mut()
        && current.cash["session"] == session
        && current.cash["source_hashes"]["upstox_nse_bod_sha256"] == *hash
    {
        current.display = Some(display);
    }
}

fn load(c: &Config, cash: &Value) -> Result<Projection> {
    if cash["session"] != c.session.to_string() {
        return Err("instrument_display_session_mismatch".into());
    }
    let settings = c.dashboard.instrument_catalog.clone().unwrap_or_default();
    settings.validate()?;
    let (bytes, received, hash, source) = match settings.source {
        Source::SessionNse => {
            let bytes = read_source(
                &c.directory.join("upstox-NSE.json.gz"),
                settings.max_source_bytes,
            )?;
            let hash = digest(&bytes);
            if cash["source_hashes"]["upstox_nse_bod_sha256"] != hash {
                return Err("instrument_display_source_hash".into());
            }
            let received = cash["received_at_ms"]
                .as_i64()
                .filter(|n| *n > 0)
                .ok_or("instrument_display_receipt_missing")?;
            (bytes, received, hash, "session_nse_bod")
        }
        Source::Complete => {
            let archive = c.directory.join("upstox-display-complete.json.gz");
            let receipt = c.directory.join("instrument-display-source.json");
            // Never replace an original or incomplete/failed capture.
            if !archive.exists() && !receipt.exists() {
                let client = data::Client::new(&c.market_data_transport)?;
                let bytes = client.bytes(COMPLETE, settings.max_source_bytes)?;
                let received = millis();
                let hash = digest(&bytes);
                use std::io::Write;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&archive)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&receipt)?;
                file.write_all(&serde_json::to_vec(&json!({"source":"upstox_complete_bod","received_at_ms":received,"sha256":hash,"session":c.session}))?)?;
                file.sync_all()?;
                fs::File::open(&c.directory)?.sync_all()?;
            }
            let bytes = read_source(&archive, settings.max_source_bytes)?;
            let receipt: Value = serde_json::from_slice(&read_source(
                &receipt,
                c.dashboard.history_read_max_bytes as u64,
            )?)?;
            let hash = digest(&bytes);
            if receipt["sha256"] != hash
                || receipt["source"] != "upstox_complete_bod"
                || receipt["session"] != c.session.to_string()
            {
                return Err("instrument_display_source_hash".into());
            }
            let received = receipt["received_at_ms"]
                .as_i64()
                .filter(|n| *n > 0)
                .ok_or("instrument_display_receipt_missing")?;
            (bytes, received, hash, "upstox_complete_bod")
        }
    };
    project(&bytes, &settings, cash, received, &hash, source)
}

fn read_source(path: &std::path::Path, max: u64) -> Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "instrument_display_source_unreadable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "instrument_display_source_unreadable")?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > max {
        return Err("instrument_display_source_invalid".into());
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err("instrument_display_source_limit".into());
    }
    Ok(bytes)
}
