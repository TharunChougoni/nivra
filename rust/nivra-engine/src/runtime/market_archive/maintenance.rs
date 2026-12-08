//! Operator maintenance: the measured layout and a bounded retention pass.
//!
//! The floor is the start of the previous session from the reviewed calendar.
//! Every retention window is clamped to it, so no configured number can reach
//! the current or previous session. A pass reports before it deletes: the
//! command only applies when the operator asks for it.

use super::{Config, Result, connect};
use chrono::NaiveDate;
use nivra_core::{
    market::Calendar,
    time::{ExchangeDate, ist_date_opt, ist_midnight_ms},
};
use nivra_store::market_archive::{MaintenanceReport, MaintenanceRequest, maintenance};
use std::path::Path;

/// The session floor for a pass run at `now_ms`.
pub(super) fn retention_floor(config: &Config, now_ms: i64) -> Result<(i64, NaiveDate)> {
    let today = ist_date_opt(now_ms).ok_or("archive_retention_cutoff_invalid")?;
    let calendar = config.calendar_at(today)?;
    previous_session_floor(&calendar, today)
}

/// The start of the session before the most recent one on or before `today`.
/// Deleting only rows older than its midnight always keeps the current and
/// previous session, including across a holiday or a weekend.
pub(super) fn previous_session_floor(
    calendar: &Calendar,
    today: NaiveDate,
) -> Result<(i64, NaiveDate)> {
    let mut day = today;
    let mut seen = false;
    for _ in 0..366 {
        let hours = calendar.hours(ExchangeDate::parse(&day.to_string())?)?;
        if hours.is_some() {
            if seen {
                return Ok((ist_midnight_ms(day), day));
            }
            seen = true;
        }
        day = day.pred_opt().ok_or("archive_retention_floor_missing")?;
    }
    Err("archive_retention_floor_missing".into())
}

/// Plan a maintenance pass, and apply it when `apply` is set.
pub(super) fn run(
    config: &Config,
    now_ms: i64,
    apply: bool,
    require_verified_backup: Option<&Path>,
) -> Result<MaintenanceReport> {
    let settings = config.archive_settings()?;
    settings.retention.validate()?;
    if let Some(backup_dir) = require_verified_backup {
        // Fail closed before connecting if the backup directory or manifest is
        // missing, corrupt, or hash-mismatched.
        nivra_store::market_archive::verify_backup(backup_dir)?;
    }
    let (floor_ms, floor_session) = retention_floor(config, now_ms)?;
    let mut db = connect(settings)?;
    maintenance(
        &mut db,
        &MaintenanceRequest {
            windows: &settings.retention,
            now_ms,
            floor_ms,
            floor_session,
            apply,
            require_verified_backup,
        },
    )
}
