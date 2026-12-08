//! Pure scanner/feed alert predicates.

use crate::alert::Event;
use crate::runtime::operational_health::{CalendarCoverage, DiskSpaceHealth, DiskSpaceStatus};

/// The calendar notice a coverage read calls for, with the key that makes it
/// one notice per loaded calendar. The coverage end names the calendar, not
/// the current operational date: a controller pass on every loop and every
/// later night of the same coverage are the same incident.
pub(crate) fn calendar_coverage_notice(
    coverage: &CalendarCoverage,
) -> Option<(Event, (Event, String))> {
    let event = if coverage.expired {
        Event::CalendarCoverageExpired
    } else if coverage.expiring {
        Event::CalendarCoverageExpiring
    } else {
        return None;
    };
    Some((event, (event, coverage.covered_to.clone())))
}

/// Whether the provider's own segment phase contradicts the verified calendar.
/// Only the two unambiguous phases are compared: pre-open and closing states
/// describe an auction around the continuous session, so they assert nothing
/// about whether that session should be running. A disagreement is reported to
/// the operator and never edits the reviewed holiday list.
pub(crate) fn market_status_mismatch(phase: &str, calendar_open: bool) -> Option<&'static str> {
    match (phase, calendar_open) {
        ("normal_open", false) => Some("provider_reports_open_while_calendar_closed"),
        ("normal_close" | "closing_start" | "closing_end", true) => {
            Some("provider_reports_closed_while_calendar_open")
        }
        _ => None,
    }
}

/// Deduplicates low-free-disk-space warnings per contiguous low-space episode.
/// Returns `Some(episode)` once when free space enters `Low`, suppresses repeats
/// while it stays `Low`, and re-arms once free space recovers to `Ok`.
#[derive(Clone, Debug, Default)]
pub(crate) struct LowDiskTracker {
    alerted: bool,
    episode: u64,
}

impl LowDiskTracker {
    pub(crate) fn observe(&mut self, health: &DiskSpaceHealth) -> Option<u64> {
        match health.status {
            DiskSpaceStatus::Low => {
                if self.alerted {
                    None
                } else {
                    self.alerted = true;
                    self.episode = self.episode.saturating_add(1);
                    Some(self.episode)
                }
            }
            DiskSpaceStatus::Ok => {
                self.alerted = false;
                None
            }
            DiskSpaceStatus::Unavailable => None,
        }
    }
}

pub(super) fn scanner_fresh_drop(previous: u64, current: u64, fraction: f64) -> bool {
    previous > 0 && current < previous && (previous - current) as f64 / previous as f64 > fraction
}

pub(super) fn scanner_fresh_drop_feed_ready(health: &serde_json::Value) -> bool {
    // Only a connected streaming feed is eligible. This explicitly suppresses
    // disconnected, warm-up, and rest_fallback projections while retaining
    // alerts for drops during established streaming.
    health["connected"].as_bool() == Some(true) && health["state"].as_str() == Some("streaming")
}
