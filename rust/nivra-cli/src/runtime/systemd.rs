//! systemd readiness and watchdog notifications for the paper loop.
//!
//! The paper unit runs `Type=notify` with `WatchdogSec=`, so a controller that
//! is alive but no longer passing is restarted instead of holding open
//! positions forever. The loop proves liveness here: `READY=1` once the book is
//! open and every worker is up, then `WATCHDOG=1` after each pass. The protocol
//! is one datagram to `NOTIFY_SOCKET`, so nothing here needs `unsafe`.
use std::{
    env,
    os::unix::net::UnixDatagram,
    path::PathBuf,
    time::Duration,
};

/// The unit's `WatchdogSec`. The loop pings four times per period while idle,
/// so one slow session close cannot trip it, while a stuck pass is restarted
/// inside the period.
pub(crate) const WATCHDOG_SEC: u64 = 120;

/// The longest the loop sleeps without pinging.
pub(crate) const PING: Duration = Duration::from_secs(WATCHDOG_SEC / 4);

/// The service manager's notification socket, when one handed this process its
/// address. A manual run has none and every call is a no-op.
#[derive(Debug)]
pub(crate) struct LoopNotify {
    socket: Option<UnixDatagram>,
    address: Option<PathBuf>,
    reported: bool,
}

impl LoopNotify {
    /// Read `NOTIFY_SOCKET` from the environment. A socket this process cannot
    /// use is reported once and never stops the loop that protects the book.
    pub(crate) fn start() -> Self {
        let Some(address) = env::var_os("NOTIFY_SOCKET").map(PathBuf::from) else {
            return Self {
                socket: None,
                address: None,
                reported: false,
            };
        };
        let socket = UnixDatagram::unbound().ok();
        let mut notify = Self {
            socket,
            address: Some(address),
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
pub(crate) fn unit_watchdog() -> std::result::Result<(u64, bool), String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/rust/nivra-paper.service");
    let text = std::fs::read_to_string(&path).map_err(|_| "unit_unreadable".to_string())?;
    let value = text
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("WatchdogSec="))
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| "unit_watchdog_sec_missing".to_string())?;
    Ok((value, text.contains("Type=notify")))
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

    #[test]
    fn the_loop_reports_ready_and_each_pass() {
        let dir = tempfile::tempdir().unwrap();
        let (reader, path) = socket(dir.path());
        let mut notify = LoopNotify {
            socket: Some(UnixDatagram::unbound().unwrap()),
            address: Some(path),
            reported: false,
        };
        notify.ready();
        assert_eq!(line(&reader), "READY=1");
        notify.pass();
        assert_eq!(line(&reader), "WATCHDOG=1");
    }

    #[test]
    fn a_manual_run_sends_nothing_and_reports_nothing() {
        let mut notify = LoopNotify {
            socket: Some(UnixDatagram::unbound().unwrap()),
            address: None,
            reported: false,
        };
        notify.ready();
        notify.pass();
        assert!(!notify.reported);
    }

    #[test]
    fn an_unusable_socket_is_reported_once_and_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        let mut notify = LoopNotify {
            socket: None,
            address: Some(dir.path().join("absent.sock")),
            reported: false,
        };
        notify.ready();
        assert!(notify.reported);
        let mut notify = LoopNotify {
            socket: Some(UnixDatagram::unbound().unwrap()),
            address: Some(dir.path().join("absent.sock")),
            reported: false,
        };
        notify.pass();
        assert!(notify.reported);
    }

    #[test]
    fn the_packaged_unit_asks_for_the_pings_this_loop_sends() {
        let (seconds, notify_type) = unit_watchdog().unwrap();
        assert_eq!(seconds, WATCHDOG_SEC);
        assert!(notify_type, "the unit needs Type=notify for READY=1");
        assert!(
            PING.as_secs() < WATCHDOG_SEC,
            "the loop must ping inside the watchdog period"
        );
    }
}
