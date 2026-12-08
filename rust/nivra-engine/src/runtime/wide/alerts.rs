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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_drop_requires_strict_threshold_and_nonzero_previous() {
        assert!(!scanner_fresh_drop(100, 50, 0.5));
        assert!(scanner_fresh_drop(100, 49, 0.5));
        assert!(!scanner_fresh_drop(100, 51, 0.5));
        assert!(!scanner_fresh_drop(0, 0, 0.5));
        assert!(!scanner_fresh_drop(0, 10, 0.5));
        assert!(!scanner_fresh_drop(100, 101, 0.5));
        assert!(!scanner_fresh_drop(100, 100, 0.5));
        assert!(scanner_fresh_drop(100, 0, 0.5));
        assert!(!scanner_fresh_drop(100, 0, 1.0));
        let open_projection = serde_json::json!({"connected":false,"state":"rest_fallback"});
        assert!(!scanner_fresh_drop_feed_ready(&open_projection));
        assert!(!scanner_fresh_drop_feed_ready(
            &serde_json::json!({"connected":true,"state":"rest_fallback"})
        ));
        let streaming = serde_json::json!({"connected":true,"state":"streaming"});
        assert!(scanner_fresh_drop_feed_ready(&streaming));
        assert!(scanner_fresh_drop(2696, 200, 0.5));
        assert!(scanner_fresh_drop_feed_ready(&streaming) && scanner_fresh_drop(2696, 200, 0.5));
    }

    #[test]
    fn only_unambiguous_provider_phases_disagree_with_the_calendar() {
        assert_eq!(market_status_mismatch("normal_open", true), None);
        assert_eq!(market_status_mismatch("normal_close", false), None);
        assert_eq!(
            market_status_mismatch("normal_open", false),
            Some("provider_reports_open_while_calendar_closed")
        );
        for phase in ["normal_close", "closing_start", "closing_end"] {
            assert_eq!(
                market_status_mismatch(phase, true),
                Some("provider_reports_closed_while_calendar_open")
            );
            assert_eq!(market_status_mismatch(phase, false), None);
        }
        // An auction around the continuous session asserts nothing about it,
        // and neither does a phase this build cannot name.
        for phase in ["pre_open_start", "pre_open_end", "unspecified", ""] {
            assert_eq!(market_status_mismatch(phase, true), None);
            assert_eq!(market_status_mismatch(phase, false), None);
        }
    }

    #[test]
    fn low_disk_space_alert_dedupes_per_episode_and_rearms_after_recovery() {
        use crate::runtime::operational_health::{
            DiskSpaceHealth, DiskSpaceStatus, disk_space_at, evaluate_disk_space,
        };

        let gib = 1024u64 * 1024 * 1024;
        // Healthy: 20 GiB free out of 100 GiB (20% >= 10% and 20 GiB >= 2 GiB).
        let ok = evaluate_disk_space(100 * gib, 20 * gib, 2 * gib, 10);
        assert_eq!(ok.status, DiskSpaceStatus::Ok);
        assert_eq!(ok.available_percent, Some(20));

        // Low by percentage: 8 GiB free out of 100 GiB (8% < 10%).
        let low_pct = evaluate_disk_space(100 * gib, 8 * gib, 2 * gib, 10);
        assert_eq!(low_pct.status, DiskSpaceStatus::Low);
        assert_eq!(low_pct.available_percent, Some(8));

        // Low by absolute bytes: 1 GiB free out of 4 GiB (25% >= 10%, but 1 GiB < 2 GiB).
        let low_bytes = evaluate_disk_space(4 * gib, gib, 2 * gib, 10);
        assert_eq!(low_bytes.status, DiskSpaceStatus::Low);

        let unavailable = DiskSpaceHealth {
            status: DiskSpaceStatus::Unavailable,
            total_bytes: None,
            available_bytes: None,
            available_percent: None,
            min_free_bytes: 2 * gib,
            min_free_percent: 10,
        };

        // Episode deduplication: fires once per contiguous Low episode, ignores
        // Unavailable, and re-arms once free space recovers to Ok.
        let mut tracker = LowDiskTracker::default();
        assert_eq!(tracker.observe(&ok), None);
        assert_eq!(tracker.observe(&low_pct), Some(1));
        assert_eq!(tracker.observe(&low_pct), None);
        assert_eq!(tracker.observe(&low_bytes), None);
        assert_eq!(tracker.observe(&unavailable), None);
        assert_eq!(tracker.observe(&low_pct), None);
        assert_eq!(tracker.observe(&ok), None);
        assert_eq!(tracker.observe(&low_bytes), Some(2));
        assert_eq!(tracker.observe(&low_bytes), None);

        // Live statvfs probe on a real directory returns Available status.
        let dir = tempfile::tempdir().unwrap();
        let probed = disk_space_at(dir.path(), 0, 0);
        assert_eq!(probed.status, DiskSpaceStatus::Ok);
        assert!(probed.total_bytes.is_some_and(|total| total > 0));

        // Config validation enforces bounds on low-disk thresholds.
        let mut cfg = crate::runtime::tests::config(dir.path());
        cfg.alert_low_disk_free_percent = 0;
        assert!(cfg.validate().is_err());
        cfg.alert_low_disk_free_percent = 51;
        assert!(cfg.validate().is_err());
        cfg.alert_low_disk_free_percent = 10;
        cfg.alert_low_disk_free_mb = 63;
        assert!(cfg.validate().is_err());
        cfg.alert_low_disk_free_mb = 2048;
        assert!(cfg.validate().is_ok());
    }
}
