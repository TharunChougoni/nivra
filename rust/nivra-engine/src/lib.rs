//! Nivra paper trading engine, market feed, autoresearch coordinator, pi agent
//! bridge, dashboard server, alerting, and offline replay libraries.
#![recursion_limit = "512"]

use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

pub mod alert;
pub mod archive_reconcile;
pub mod canonical_json;
pub mod catalog_measure;
pub use nivra_web::dashboard_host;
pub use nivra_web::event_feed;
pub mod lock;
pub mod runtime;
pub mod strategy_actions;
pub mod strategy_archive;
pub mod updater_status;

#[allow(clippy::result_unit_err)]
pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, ()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| ())?;
    if !file.metadata().map_err(|_| ())?.is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > limit {
        return Err(());
    }
    Ok(bytes)
}
