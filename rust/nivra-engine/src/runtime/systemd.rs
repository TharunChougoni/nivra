//! systemd readiness and watchdog notifications for the paper loop.
//!
//! The paper unit runs `Type=notify` with `WatchdogSec=`, so a controller that
//! is alive but no longer passing is restarted instead of holding open
//! positions forever. The loop proves liveness here: `READY=1` once the book is
//! open and every worker is up, then `WATCHDOG=1` after each pass. The protocol
//! is one datagram to `NOTIFY_SOCKET`, so nothing here needs `unsafe`.
use std::{env, os::unix::net::UnixDatagram, path::PathBuf, time::Duration};

/// The packaged unit's `WatchdogSec`, used when the manager named no period.
pub(crate) const WATCHDOG_SEC: u64 = 120;

/// The period the service manager measures: its own `WATCHDOG_USEC` when it
/// exports one, otherwise the unit's `WatchdogSec`. Anything under a second is
/// not a period a pass can meet, so it is ignored rather than trusted.
pub(crate) fn watchdog_period(configured: Option<&str>) -> Duration {
    configured
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|micros| *micros >= 1_000_000)
        .map_or_else(|| Duration::from_secs(WATCHDOG_SEC), Duration::from_micros)
}

/// The longest the loop sleeps: a quarter of the period, so an idle controller
/// still pings four times per period while a pass that stops returning sends
/// nothing and expires the watchdog.
pub(crate) fn ping_interval(period: Duration) -> Duration {
    period / 4
}

/// The service manager's notification socket, when one handed this process its
/// address. A manual run has none and every call is a no-op.
#[derive(Debug)]
pub(crate) struct LoopNotify {
    socket: Option<UnixDatagram>,
    address: Option<PathBuf>,
    period: Duration,
    reported: bool,
}

impl LoopNotify {
    /// Read the manager's contract from the environment. A socket this process
    /// cannot use is reported once and never stops the loop that protects the
    /// book.
    pub(crate) fn start() -> Self {
        let period = watchdog_period(env::var("WATCHDOG_USEC").ok().as_deref());
        let Some(address) = env::var_os("NOTIFY_SOCKET").map(PathBuf::from) else {
            return Self {
                socket: None,
                address: None,
                period,
                reported: false,
            };
        };
        let socket = UnixDatagram::unbound().ok();
        let mut notify = Self {
            socket,
            address: Some(address),
            period,
            reported: false,
        };
        if notify.socket.is_none() {
            notify.report("systemd_notify_socket_unavailable");
        }
        notify
    }

    /// The book is open and every worker is up, so the unit may be admitted.
    pub(crate) fn ready(&mut self) {
        self.send(b"READY=1");
    }

    /// One pass finished: the controller is not stuck.
    pub(crate) fn pass(&mut self) {
        self.send(b"WATCHDOG=1");
    }

    /// Cap an idle wait so the next ping lands inside the watchdog period.
    pub(crate) fn idle_wait(&self, due: Duration) -> Duration {
        due.min(ping_interval(self.period))
    }

    fn send(&mut self, line: &[u8]) {
        let failure = match (&self.socket, self.address.as_deref()) {
            // No unit asked for notifications.
            (_, None) => return,
            (None, Some(_)) => Some("systemd_notify_socket_unavailable"),
            // An abstract-namespace address is not a path this process can name.
            (Some(_), Some(address)) if address.to_string_lossy().starts_with('@') => {
                Some("systemd_notify_socket_unsupported")
            }
            (Some(socket), Some(address)) => socket
                .send_to(line, address)
                .err()
                .map(|_| "systemd_notify_send_failed"),
        };
        if let Some(code) = failure {
            self.report(code);
        }
    }

    fn report(&mut self, code: &'static str) {
        if !self.reported {
            eprintln!("systemd_notify_degraded reason={code}");
            self.reported = true;
        }
    }
}

/// The packaged unit contract: the loop's pings are what `WatchdogSec` measures.
#[cfg(test)]
pub(crate) fn unit_watchdog() -> std::result::Result<(u64, String), String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/rust/nivra-paper.service");
    let text = std::fs::read_to_string(&path).map_err(|_| "unit_unreadable".to_string())?;
    let value = text
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("WatchdogSec="))
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| "unit_watchdog_sec_missing".to_string())?;
    Ok((value, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A datagram the test reads back is the same bytes systemd would parse.
    fn socket(dir: &Path) -> (UnixDatagram, PathBuf) {
        let path = dir.join("notify.sock");
        let reader = UnixDatagram::bind(&path).unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (reader, path)
    }

    fn line(reader: &UnixDatagram) -> String {
        let mut buffer = [0u8; 64];
        let read = reader.recv(&mut buffer).unwrap();
        String::from_utf8(buffer[..read].to_vec()).unwrap()
    }

    fn loop_notify(directory: &Path) -> LoopNotify {
        LoopNotify {
            socket: Some(UnixDatagram::unbound().unwrap()),
            address: Some(directory.join("notify.sock")),
            period: Duration::from_secs(WATCHDOG_SEC),
            reported: false,
        }
    }

    #[test]
    fn the_loop_reports_ready_and_each_finished_pass_only() {
        let dir = tempfile::tempdir().unwrap();
        let (reader, _) = socket(dir.path());
        let mut notify = loop_notify(dir.path());
        notify.ready();
        assert_eq!(line(&reader), "READY=1");
        // A pass that stops returning sends nothing, which is what expires
        // `WatchdogSec`. Readiness alone must not page over a stuck controller.
        reader
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let mut buffer = [0u8; 64];
        assert!(
            reader.recv(&mut buffer).is_err(),
            "no ping may arrive without a finished pass"
        );
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        notify.pass();
        assert_eq!(line(&reader), "WATCHDOG=1");
    }

    #[test]
    fn notify_failures_are_reported_once_and_never_stop_the_loop() {
        // A manual run has no unit to notify and reports nothing.
        let mut manual = LoopNotify {
            socket: Some(UnixDatagram::unbound().unwrap()),
            address: None,
            period: Duration::from_secs(WATCHDOG_SEC),
            reported: false,
        };
        manual.ready();
        manual.pass();
        assert!(!manual.reported);
        // A unit asked for notifications but this process cannot use its
        // socket: report once and keep protecting the book.
        let dir = tempfile::tempdir().unwrap();
        let mut notify = LoopNotify {
            socket: None,
            address: Some(dir.path().join("absent.sock")),
            period: Duration::from_secs(WATCHDOG_SEC),
            reported: false,
        };
        notify.ready();
        assert!(notify.reported);
        let mut notify = LoopNotify {
            socket: Some(UnixDatagram::unbound().unwrap()),
            address: Some(dir.path().join("absent.sock")),
            period: Duration::from_secs(WATCHDOG_SEC),
            reported: false,
        };
        notify.pass();
        assert!(notify.reported);
    }

    #[test]
    fn the_loop_waits_a_quarter_of_the_period_the_manager_gave_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut notify = loop_notify(dir.path());
        assert_eq!(
            notify.idle_wait(Duration::from_secs(3600)),
            Duration::from_secs(WATCHDOG_SEC / 4),
            "an hour-away deadline still pings inside the period"
        );
        assert_eq!(
            notify.idle_wait(Duration::from_millis(150)),
            Duration::from_millis(150),
            "a near deadline is not delayed"
        );
        // The manager's own period wins; impossible values fall back to the
        // packaged unit's.
        for (value, expected) in [
            (Some("240000000"), Duration::from_secs(240)),
            (None, Duration::from_secs(WATCHDOG_SEC)),
            (Some(""), Duration::from_secs(WATCHDOG_SEC)),
            (Some("2000"), Duration::from_secs(WATCHDOG_SEC)),
            (Some("not a number"), Duration::from_secs(WATCHDOG_SEC)),
        ] {
            let period = watchdog_period(value);
            assert_eq!(period, expected, "{value:?}");
            notify.period = period;
            assert_eq!(
                notify.idle_wait(Duration::from_secs(3600)),
                period / 4,
                "{value:?}"
            );
        }
    }

    #[test]
    fn the_packaged_unit_asks_for_the_pings_this_loop_sends() {
        let (seconds, unit) = unit_watchdog().unwrap();
        assert_eq!(seconds, WATCHDOG_SEC);
        assert!(
            unit.lines().any(|line| line.trim() == "Type=notify"),
            "the unit needs Type=notify for READY=1"
        );
        assert!(
            unit.lines().any(|line| line.trim() == "NotifyAccess=main"),
            "the loop's pings come from the main process"
        );
        assert!(
            ping_interval(Duration::from_secs(WATCHDOG_SEC)).as_secs() > 0,
            "the loop must ping inside the watchdog period"
        );
    }
}
