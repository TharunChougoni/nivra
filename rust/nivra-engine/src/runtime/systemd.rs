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
