//! Authenticated read-only dashboard server, v1 API, SSE event stream, and
//! embedded React v2 frontend bundle. Paper-only display layer; never opens
//! broker order APIs or trading controls.

pub mod dashboard_host;
pub mod event_feed;
pub mod instrument_catalog;
pub mod operational_health;
pub mod settings;
pub mod transcript;
pub mod web;

use std::{
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub const LIVE_ENABLED: bool = false;
pub const MAX_IDLE_POLL_INTERVAL_MS: u64 = 300_000;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn digest(bytes: &[u8]) -> String {
    nivra_core::hash::sha256_hex(bytes)
}

#[allow(clippy::result_unit_err)]
pub fn read_bounded(path: &Path, limit: u64) -> std::result::Result<Vec<u8>, ()> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_o_nofollow())
        .open(path)
        .map_err(|_| ())?;
    if !file.metadata().map_err(|_| ())?.is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > limit {
        return Err(());
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
const fn libc_o_nofollow() -> i32 {
    0x20000
}

#[cfg(not(target_os = "linux"))]
const fn libc_o_nofollow() -> i32 {
    0
}
