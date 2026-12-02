//! The last recorded reason the host or lane kept a session's incumbent.
use super::*;
use crate::runtime::{Config, Result};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Mutex;

static UPDATES: Mutex<()> = Mutex::new(());

/// Why this session's incumbent was kept, and what the host waits for.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Hold {
    pub running: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub awaiting: Vec<String>,
    pub at_ms: i64,
}

impl Hold {
    fn path(c: &Config, session: NaiveDate) -> Result<PathBuf> {
        Ok(crate::runtime::rollover::root(c)?
            .join("strategy-rotation")
            .join(format!("{session}.json")))
    }

    /// This session's hold, if one was recorded.
    pub(crate) fn read(c: &Config, session: NaiveDate) -> Result<Option<Self>> {
        let path = Self::path(c, session)?;
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("strategy_rotation_hold_unreadable".into()),
        }
        let bytes = crate::read_bounded(&path, 64 * 1024)
            .map_err(|_| "strategy_rotation_hold_unreadable")?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// Record the hold, and say whether it changed. A scan that sees the same
    /// reason does not write the same line again.
    pub(crate) fn write(c: &Config, session: NaiveDate, hold: &Self) -> Result<bool> {
        let _update = UPDATES.lock().map_err(|_| "strategy_rotation_hold_lock")?;
        let path = Self::path(c, session)?;
        if Self::read(c, session)?.is_some_and(|prior| {
            prior.running == hold.running
                && prior.reason == hold.reason
                && prior.awaiting == hold.awaiting
        }) {
            return Ok(false);
        }
        let directory = path.parent().ok_or("strategy_rotation_path_invalid")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        crate::runtime::rollover::atomic(&path, &serde_json::to_value(hold)?)?;
        Ok(true)
    }

    /// Drop the hold: the book rotated, or nothing is owed any more.
    pub(crate) fn clear(c: &Config, session: NaiveDate) -> Result<()> {
        let _update = UPDATES.lock().map_err(|_| "strategy_rotation_hold_lock")?;
        match std::fs::remove_file(Self::path(c, session)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hold_is_written_once_and_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = crate::runtime::tests::config(tmp.path());
        c.session = "2026-12-01".parse().unwrap();
        let hold = Hold {
            running: "fallback:a".into(),
            reason: "comparison_pending".into(),
            awaiting: vec!["compare-0123456789abcdef".into()],
            at_ms: 7,
        };
        assert_eq!(Hold::read(&c, c.session).unwrap(), None);
        assert!(
            Hold::write(&c, c.session, &hold).unwrap(),
            "the first write lands"
        );
        assert_eq!(Hold::read(&c, c.session).unwrap(), Some(hold.clone()));
        assert!(
            !Hold::write(
                &c,
                c.session,
                &Hold {
                    at_ms: 8,
                    ..hold.clone()
                }
            )
            .unwrap(),
            "the same reason is not written again"
        );
        assert_eq!(Hold::read(&c, c.session).unwrap(), Some(hold));
        Hold::clear(&c, c.session).unwrap();
        assert_eq!(Hold::read(&c, c.session).unwrap(), None);
        // Clearing twice is not an error: the record is already gone.
        Hold::clear(&c, c.session).unwrap();
    }
}
