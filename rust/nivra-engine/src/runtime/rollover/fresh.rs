//! A reviewed fresh book beside a closed, flat predecessor in the same
//! sessions root. The predecessor's book, report and strategy library stay in
//! place; only the session pointer moves aside, so the next start opens a new
//! book funded by the config's sleeves.
use super::*;

const RECEIPT: &str = "fresh-book.json";
const REASON: &str = "operator_fresh_book_closed_flat_predecessor";

/// A fresh-book receipt waiting for the next session to open its SQLite book.
pub(in crate::runtime) struct PendingFreshBook {
    pub predecessor_session: NaiveDate,
    pub predecessor_config: Config,
}

fn moved_pointer_name(session: NaiveDate) -> String {
    format!("current.before-{session}.json")
}

/// Inspect `c.directory/fresh-book.json` and the moved `current.before-<session>.json`
/// pointer when `current.json` was moved aside for `c.session`.
pub(in crate::runtime) fn pending_for(c: &Config) -> Result<Option<PendingFreshBook>> {
    let receipt_path = c.directory.join(RECEIPT);
    if !receipt_path.try_exists()? {
        return Ok(None);
    }
    let bytes = crate::read_bounded(&receipt_path, 32_768)
        .map_err(|_| Fail::new("fresh_book_receipt_unreadable"))?;
    let receipt: Value =
        serde_json::from_slice(&bytes).map_err(|_| Fail::new("fresh_book_receipt_invalid"))?;
    let session: NaiveDate = serde_json::from_value(receipt["session"].clone())
        .map_err(|_| Fail::new("fresh_book_receipt_invalid"))?;
    let predecessor_session: NaiveDate =
        serde_json::from_value(receipt["predecessor"]["source_session"].clone())
            .map_err(|_| Fail::new("fresh_book_receipt_invalid"))?;
    if receipt["reason"] != REASON || session != c.session || predecessor_session >= c.session {
        return Err(Fail::new("fresh_book_receipt_invalid").into());
    }
    let root = root(c)?;
    let moved = root.join(moved_pointer_name(c.session));
    if !moved.try_exists()? {
        return Err(Fail::new("fresh_book_pointer_missing").into());
    }
    let moved_bytes =
        crate::read_bounded(&moved, 4096).map_err(|_| Fail::new("fresh_book_pointer_invalid"))?;
    let moved_json: Value = serde_json::from_slice(&moved_bytes)
        .map_err(|_| Fail::new("fresh_book_pointer_invalid"))?;
    let moved_session: NaiveDate = serde_json::from_value(moved_json["session"].clone())
        .map_err(|_| Fail::new("fresh_book_pointer_invalid"))?;
    if moved_json["account"] != c.account || moved_session != predecessor_session {
        return Err(Fail::new("fresh_book_pointer_invalid").into());
    }
    let mut predecessor_config = c.clone();
    predecessor_config.session = predecessor_session;
    predecessor_config.previous_session = predecessor_config.next_sessions(predecessor_session)?.1;
    predecessor_config.directory = root.join(predecessor_session.to_string());
    Ok(Some(PendingFreshBook {
        predecessor_session,
        predecessor_config,
    }))
}

/// Detect whether `current.json` was moved aside by a fresh-book receipt for a
/// newer session than `c.session`.
pub(in crate::runtime) fn pending_other_session(c: &Config) -> Result<Option<NaiveDate>> {
    let root = root(c)?;
    if !root.is_dir() {
        return Ok(None);
    }
    let mut pending = None;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(date_str) = name
            .strip_prefix("current.before-")
            .and_then(|rest| rest.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(session) = date_str.parse::<NaiveDate>() else {
            continue;
        };
        if session <= c.session {
            continue;
        }
        let receipt_path = root.join(session.to_string()).join(RECEIPT);
        if !receipt_path.try_exists()? {
            continue;
        }
        let Ok(moved_bytes) = crate::read_bounded(&entry.path(), 4096) else {
            continue;
        };
        let Ok(moved_json) = serde_json::from_slice::<Value>(&moved_bytes) else {
            continue;
        };
        if moved_json["account"] == c.account {
            pending = Some(pending.map_or(session, |prev: NaiveDate| prev.max(session)));
        }
    }
    Ok(pending)
}

/// What the predecessor's stored state says, read as plain JSON so a book of
/// an older format can be inspected without being opened as a portfolio.
fn predecessor(root: &Path) -> Result<(NaiveDate, Value)> {
    let pointer: Value = serde_json::from_slice(
        &crate::read_bounded(&root.join("current.json"), 4096)
            .map_err(|_| Fail::new("fresh_book_pointer_missing"))?,
    )?;
    let session: NaiveDate = serde_json::from_value(pointer["session"].clone())
        .map_err(|_| Fail::new("fresh_book_pointer_invalid"))?;
    let db = super::super::open_book_current_read_only(
        &root.join(session.to_string()).join("paper.sqlite"),
    )?;
    let body: String = db.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))?;
    let state: Value = serde_json::from_str(&body)?;
    if state["closed"] != true
        || state["halted"] != false
        || state["positions"].as_object().is_none_or(|p| !p.is_empty())
    {
        return Err(Fail::new("fresh_book_requires_closed_flat_unhalted_predecessor").into());
    }
    Ok((
        session,
        json!({"source_session":session,"source_state_sha256":digest(body.as_bytes()),
            "source_cash":state["cash"],"source_fills":state["fills"].as_array().map_or(0, Vec::len)}),
    ))
}

fn open_fresh(c: &Config, confirmed: bool, now: i64) -> Result<Value> {
    if !confirmed {
        return Err(Fail::new("fresh_book_confirm_paper_review_required").into());
    }
    c.validate()?;
    if LIVE_ENABLED {
        return Err(Fail::new("fresh_book_live_enabled").into());
    }
    let root = root(c)?;
    let _root_lock = controller_lock(c)?;
    let target = c.directory.clone();
    if target != root.join(c.session.to_string()) {
        return Err(Fail::new("fresh_book_directory_must_be_dated_session").into());
    }
    let receipt_path = target.join(RECEIPT);
    let moved = root.join(format!("current.before-{}.json", c.session));
    if receipt_path.try_exists()? && moved.try_exists()? && !root.join("current.json").exists() {
        // Already done: the pointer moved after the receipt was written.
        return Ok(serde_json::from_str(&private(&receipt_path)?)?);
    }
    let (source, evidence) = predecessor(&root)?;
    if source >= c.session {
        return Err(Fail::new("fresh_book_session_not_after_predecessor").into());
    }
    let _source_lock =
        AdvisoryLock::try_acquire(&root.join(source.to_string()).join("controller.lock"))?;
    if target.exists() {
        let names: Vec<_> = fs::read_dir(&target)?.collect::<std::io::Result<Vec<_>>>()?;
        if names.iter().any(|e| e.file_name() != RECEIPT) {
            return Err(Fail::new("fresh_book_target_not_empty").into());
        }
    } else {
        fs::create_dir(&target)?;
    }
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
    let receipt = json!({"reason":REASON,"accepted_at_ms":now,"session":c.session,
        "capital":c.allocation()?,"sleeves":c.sleeves,"predecessor":evidence,
        "original_state_preserved":true,"live_enabled":false});
    if receipt_path.try_exists()? {
        let existing: Value = serde_json::from_str(&private(&receipt_path)?)?;
        if existing["predecessor"] != receipt["predecessor"]
            || existing["sleeves"] != receipt["sleeves"]
        {
            return Err(Fail::new("fresh_book_receipt_changed").into());
        }
    } else {
        // A single append-only receipt: never truncate or replace it.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&receipt_path)?;
        std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&receipt)?)?;
        file.sync_all()?;
        fs::File::open(&target)?.sync_all()?;
    }
    fs::rename(root.join("current.json"), &moved)?;
    fs::File::open(&root)?.sync_all()?;
    Ok(serde_json::from_str(&private(&receipt_path)?)?)
}

/// `nivra rollover --open-fresh-book`: CONFIG names the new session.
pub fn open_fresh_entry(path: &Path, confirmed: bool) -> ExitCode {
    let result = (|| -> Result<Value> {
        let c: Config = serde_json::from_slice(&fs::read(path)?)?;
        open_fresh(&c, confirmed, millis())
    })();
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "fresh_book_refused_original_state_preserved: {}",
                failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
