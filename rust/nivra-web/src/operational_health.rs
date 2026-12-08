use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;

// The supported idle interval is the configured bound. Allow one minute for loop
// processing, independently of the two-second financial quote freshness gate.
const MAX_IDLE_MS: i64 = crate::MAX_IDLE_POLL_INTERVAL_MS as i64;
const PROCESSING_GRACE_MS: i64 = 60_000;
const MAX_SNAPSHOT_AGE_MS: i64 = MAX_IDLE_MS + PROCESSING_GRACE_MS;

/// One loop completion owns both `as_of_ms` and this heartbeat. The deadline is
/// the completion plus the interval the loop actually sleeps, never a request time.
pub fn heartbeat(completed_at_ms: i64, interval_ms: u64, loop_generation: u64) -> Value {
    json!({
        "version":1,
        "completed_at_ms":completed_at_ms,
        "next_deadline_ms":completed_at_ms.saturating_add(interval_ms as i64),
        "loop_generation":loop_generation,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LivenessStatus {
    Healthy,
    Unknown,
    Stale,
    Future,
    Malformed,
}

#[derive(Debug, Serialize)]
pub struct ControllerLiveness {
    pub status: LivenessStatus,
    last_completed_at_ms: Option<i64>,
    age_ms: Option<i64>,
    max_age_ms: i64,
    expected_deadline_ms: Option<i64>,
    loop_generation: Option<u64>,
}

pub fn controller_liveness(snapshot: &Value, now_ms: i64) -> ControllerLiveness {
    let mut result = ControllerLiveness {
        status: LivenessStatus::Unknown,
        last_completed_at_ms: snapshot["as_of_ms"].as_i64(),
        age_ms: None,
        max_age_ms: MAX_SNAPSHOT_AGE_MS,
        expected_deadline_ms: None,
        loop_generation: None,
    };
    let Some(completed) = result.last_completed_at_ms else {
        if !snapshot["as_of_ms"].is_null() {
            result.status = LivenessStatus::Malformed;
        }
        return result;
    };
    if completed <= 0 || now_ms <= 0 {
        result.status = LivenessStatus::Malformed;
        return result;
    }
    if let Some(heartbeat) = snapshot.get("controller_heartbeat") {
        let deadline = heartbeat["next_deadline_ms"].as_i64();
        let generation = heartbeat["loop_generation"].as_u64();
        if heartbeat["version"].as_u64() != Some(1)
            || heartbeat["completed_at_ms"].as_i64() != Some(completed)
            || generation.is_none()
            || deadline
                .is_none_or(|at| at < completed || at.saturating_sub(completed) > MAX_IDLE_MS)
        {
            result.status = LivenessStatus::Malformed;
            return result;
        }
        result.expected_deadline_ms = deadline;
        result.loop_generation = generation;
        if let Some(deadline) = deadline {
            result.max_age_ms =
                (deadline - completed + PROCESSING_GRACE_MS).min(MAX_SNAPSHOT_AGE_MS);
        }
    }
    if completed > now_ms {
        result.status = LivenessStatus::Future;
        return result;
    }
    let age = now_ms - completed;
    result.age_ms = Some(age);
    result.status = if age > result.max_age_ms {
        LivenessStatus::Stale
    } else {
        LivenessStatus::Healthy
    };
    result
}

/// Retained transport receipts are pruned by the sender after this window.
pub const ALERT_RETENTION_WINDOW_SECONDS: i64 = 3600;
/// The existing sender caps the retained delivery table at 20 rows. Counts are
/// therefore a lower bound on activity in the window, not lifetime history.
pub const ALERT_MAX_RETAINED_DELIVERY_ROWS: i64 = 20;
pub const ALERT_RETAINED_WINDOW_SCOPE: &str =
    "retained_rows_within_window_lower_bound_not_lifetime";
pub const ALERT_TIMESTAMP_SCOPE: &str = "retained_window_only_not_lifetime";
pub const ALERT_TRUNCATION_UNKNOWN: &str = "unknown_cap_or_lazy_pruning";
/// The existing sender caps the current host outbox at 64 rows. This is a
/// different scope from the retained delivery window (one hour, 20 rows).
pub const ALERT_MAX_OUTBOX_ROWS: i64 = 64;
pub const ALERT_OUTBOX_SCOPE: &str = "current_host_outbox_not_delivery_window";
pub const ALERT_OUTBOX_ROW_SCOPE: &str = "current_outbox_rows_not_retained_delivery_window";
pub const ALERT_OUTBOX_DEAD_SCOPE: &str = "current_outbox_quarantined_rows_not_delivery_window";

#[derive(Debug, Serialize)]
pub struct CalendarCoverage {
    pub source: String,
    pub covered_from: String,
    pub covered_to: String,
    pub current_operational_date: String,
    pub covered: bool,
    pub requested_session: String,
    pub requested_session_covered: bool,
    pub historical_session: String,
    pub historical_session_covered: bool,
    pub days_remaining: i64,
    pub expiring: bool,
    pub expired: bool,
    pub expiry_warning_days: i64,
    pub expiry_warning_basis: &'static str,
    pub update_prerequisite: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertStoreStatus {
    Available,
    Missing,
    Malformed,
    Unreadable,
    Disabled,
}

#[derive(Clone, Debug, Serialize)]
pub struct AlertScope {
    pub account: String,
    pub session: String,
    pub store_scope: &'static str,
}

impl AlertScope {
    pub fn admitted(account: &str, session: &str) -> Self {
        Self {
            account: account.to_owned(),
            session: session.to_owned(),
            store_scope: "host_alert_outbox",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AlertRetainedWindow {
    pub start_ms: i64,
    pub end_ms: i64,
    pub scope: &'static str,
    pub max_retained_rows: i64,
    pub retained_delivery_rows: i64,
    pub rows_in_window: i64,
    pub truncation: &'static str,
    pub clock_anomaly: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct AlertCounts {
    pub queued: i64,
    pub retrying: i64,
    pub transport_accepted: i64,
    pub transport_accepted_scope: &'static str,
    pub dead: i64,
    pub dead_definition: &'static str,
    pub dropped: Option<i64>,
    pub in_flight_or_transport_error: i64,
    pub in_flight_or_transport_error_definition: &'static str,
    /// The queued/retrying/dead counts are current host-outbox rows, capped at
    /// 64, not rows in the retained delivery window.
    pub outbox_scope: &'static str,
    pub outbox_max_rows: i64,
    pub queued_scope: &'static str,
    pub retrying_scope: &'static str,
    pub dead_scope: &'static str,
    pub in_flight_or_transport_error_scope: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct AlertTransportStatus {
    pub status: AlertStoreStatus,
    pub store: &'static str,
    pub counts_scope: &'static str,
    pub scope: AlertScope,
    pub counts: Option<AlertCounts>,
    pub retained_window: Option<AlertRetainedWindow>,
    pub last_accepted_at_ms: Option<i64>,
    pub last_accepted_scope: &'static str,
    pub last_failure_at_ms: Option<i64>,
    pub last_failure_category: Option<&'static str>,
    pub last_failure_scope: &'static str,
    pub failure_marker_present: bool,
    pub failure_marker_definition: &'static str,
    pub retention_window_seconds: i64,
    pub timestamp_normalization: &'static str,
    pub dropped_source: &'static str,
    pub ack_meaning: &'static str,
    pub delivery_guarantee: bool,
}

impl AlertTransportStatus {
    pub fn unavailable(
        status: AlertStoreStatus,
        scope: AlertScope,
        failure_marker_present: bool,
    ) -> Self {
        Self {
            status,
            store: "alert_outbox",
            counts_scope: "host_alert_outbox_not_account_filtered",
            scope,
            counts: None,
            retained_window: None,
            last_accepted_at_ms: None,
            last_accepted_scope: ALERT_TIMESTAMP_SCOPE,
            last_failure_at_ms: None,
            last_failure_category: None,
            last_failure_scope: ALERT_TIMESTAMP_SCOPE,
            failure_marker_present,
            failure_marker_definition: "marker_presence_not_attempt_outcome",
            retention_window_seconds: ALERT_RETENTION_WINDOW_SECONDS,
            timestamp_normalization: "delivery_at_unix_seconds_checked_mul_1000_unknown_on_overflow",
            dropped_source: "not_recorded",
            ack_meaning: "sender_http_2xx_receipt_not_human_read",
            delivery_guarantee: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskSpaceStatus {
    Ok,
    Low,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiskSpaceHealth {
    pub status: DiskSpaceStatus,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub available_percent: Option<u8>,
    pub min_free_bytes: u64,
    pub min_free_percent: u8,
}

/// Evaluate filesystem free space against configured thresholds.
pub fn evaluate_disk_space(
    total_bytes: u64,
    available_bytes: u64,
    min_free_bytes: u64,
    min_free_percent: u8,
) -> DiskSpaceHealth {
    let available_percent = if total_bytes > 0 {
        ((u128::from(available_bytes) * 100) / u128::from(total_bytes)).min(100) as u8
    } else {
        0
    };
    let low = available_bytes < min_free_bytes
        || (total_bytes > 0 && available_percent < min_free_percent);
    DiskSpaceHealth {
        status: if low {
            DiskSpaceStatus::Low
        } else {
            DiskSpaceStatus::Ok
        },
        total_bytes: Some(total_bytes),
        available_bytes: Some(available_bytes),
        available_percent: Some(available_percent),
        min_free_bytes,
        min_free_percent,
    }
}

/// Probe free space for the mount backing `path` without exposing any host path.
pub fn disk_space_at(path: &Path, min_free_bytes: u64, min_free_percent: u8) -> DiskSpaceHealth {
    let stat = rustix::fs::statvfs(path)
        .or_else(|_| {
            path.parent()
                .ok_or(rustix::io::Errno::NOENT)
                .and_then(rustix::fs::statvfs)
        })
        .ok();
    let Some(st) = stat else {
        return DiskSpaceHealth {
            status: DiskSpaceStatus::Unavailable,
            total_bytes: None,
            available_bytes: None,
            available_percent: None,
            min_free_bytes,
            min_free_percent,
        };
    };
    let unit = if st.f_frsize > 0 {
        st.f_frsize
    } else {
        st.f_bsize
    };
    let total_bytes = st.f_blocks.saturating_mul(unit);
    let available_bytes = st.f_bavail.saturating_mul(unit);
    evaluate_disk_space(
        total_bytes,
        available_bytes,
        min_free_bytes,
        min_free_percent,
    )
}

#[derive(Debug, Serialize)]
pub struct OperationalHealth {
    pub version: u32,
    pub captured_at_ms: i64,
    pub calendar: CalendarCoverage,
    pub alert_transport: AlertTransportStatus,
    pub disk_space: DiskSpaceHealth,
}

pub fn capture(
    captured_at_ms: i64,
    calendar: CalendarCoverage,
    alert_transport: AlertTransportStatus,
    disk_space: DiskSpaceHealth,
) -> OperationalHealth {
    OperationalHealth {
        version: 2,
        captured_at_ms,
        calendar,
        alert_transport,
        disk_space,
    }
}
