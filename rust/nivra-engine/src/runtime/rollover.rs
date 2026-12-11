//! Model-led paper session rollover.
use super::phases::{IdleStatus, PreviewStatus, SealVerdict};
use super::*;
use crate::lock::AdvisoryLock;
use chrono::Datelike;
use nivra_core::book_phase::BookPhase;
use nivra_core::execution::Portfolio;
use serde_json::{Value, json};

pub(super) fn root(c: &Config) -> Result<PathBuf> {
    match &c.sessions_root {
        Some(p) if p.is_absolute() => Ok(p.clone()),
        Some(_) => Err(Fail::new("sessions_root_must_be_absolute").into()),
        None => Ok(PathBuf::from(std::env::var("HOME")?).join("nivra-data/sessions")),
    }
}
pub(super) fn atomic(path: &Path, value: &Value) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    std::io::Write::write_all(&mut f, &serde_json::to_vec_pretty(value)?)?;
    f.sync_all()?;
    fs::rename(tmp, path)?;
    fs::File::open(path.parent().ok_or("session_parent")?)?.sync_all()?;
    Ok(())
}

/// The files a rollover commits into the successor session directory. Each one
/// is written through [`atomic`], which renames last, so a crash can leave its
/// `<committed>.tmp` and never a half-written committed name.
const SUCCESSOR_FILES: [&str; 2] = ["strategy-decision.json", "carry-over.json"];

/// A leftover temp file is this rollover's own interrupted write: the value in
/// it was never committed, so it can be removed and the value written anew.
fn interrupted_write(name: &std::ffi::OsStr) -> bool {
    SUCCESSOR_FILES
        .iter()
        .any(|committed| Path::new(committed).with_extension("tmp").as_os_str() == name)
}

pub(super) fn current(c: &Config) -> Result<Config> {
    let pointer = root(c)?.join("current.json");
    if !pointer.exists() {
        if fresh::pending_for(c)?.is_some() {
            return Ok(c.clone());
        }
        if fresh::pending_other_session(c)?.is_some() {
            return Err(Fail::new("session_pointer_pending_fresh_book").into());
        }
        return Ok(c.clone());
    }
    let bytes = fs::read(pointer).map_err(|_| Fail::new("session_pointer_unreadable"))?;
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|_| Fail::new("session_pointer_invalid"))?;
    let date: NaiveDate = serde_json::from_value(v["session"].clone())
        .map_err(|_| Fail::new("session_pointer_invalid"))?;
    if v["account"] != c.account || date < c.session {
        return Err(Fail::new("session_pointer_identity").into());
    }
    let mut next = c.clone();
    next.session = date;
    next.previous_session = c.next_sessions(date)?.1;
    next.directory = root(c)?.join(date.to_string());
    let saved: Value = serde_json::from_slice(
        &crate::read_bounded(&next.directory.join("strategy-decision.json"), 1_048_576)
            .map_err(|_| Fail::new("session_decision_missing"))?,
    )?;
    verify_decision(&next, &saved)?;
    Ok(next)
}
/// The config whose hash binds this session's book. A reviewed cost-only
/// transition binds the source book to the saved prior config.
pub(super) fn original_config(c: &Config) -> Result<Config> {
    if let Some(transition) = c
        .paper_cost_transition
        .as_ref()
        .filter(|t| t.source_session == c.session)
    {
        let old: Config = serde_json::from_slice(
            &crate::read_bounded(&transition.prior_config, 65536)
                .map_err(|_| "prior_config_unreadable")?,
        )?;
        let mut old_identity = serde_json::to_value(&old)?;
        let mut new_identity = serde_json::to_value(c)?;
        old_identity
            .as_object_mut()
            .ok_or("paper_cost_transition_invalid")?
            .remove("paper_costs");
        new_identity
            .as_object_mut()
            .ok_or("paper_cost_transition_invalid")?
            .remove("paper_costs");
        if old_identity != new_identity
            || old.paper_costs == c.paper_costs
            || c.paper_costs.is_none()
        {
            return Err("paper_cost_transition_not_cost_only".into());
        }
        let journal = fs::symlink_metadata(&c.read_journal)?;
        if !journal.is_file()
            || journal.dev() != c.read_journal_device
            || journal.ino() != c.read_journal_inode
        {
            return Err("prior_config_journal_identity_mismatch".into());
        }
        let db = Connection::open_with_flags(
            c.directory.join("paper.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let (_, portfolio) = super::book_db::load_bound(&db)?
            .ok_or("paper_cost_transition_requires_closed_healthy_source")?;
        portfolio.reconcile()?;
        if !portfolio.closed
            || portfolio.stopped
            || portfolio.halted
            || !portfolio.model_led
            || portfolio.costs != old.paper_costs
        {
            return Err("paper_cost_transition_requires_closed_healthy_source".into());
        }
        return Ok(old);
    }
    Ok(c.clone())
}
fn migration_evidence(c: &Config, day: NaiveDate) -> Result<Value> {
    let cost_transition = c
        .paper_cost_transition
        .as_ref()
        .is_some_and(|t| t.source_session == c.session);
    if !cost_transition {
        return Ok(Value::Null);
    }
    let old = original_config(c)?;
    let mut successor = c.clone();
    successor.session = day;
    successor.previous_session = c.next_sessions(day)?.1;
    successor.directory = root(c)?.join(day.to_string());
    let result = json!({
        "kind": "explicit_paper_cost_transition",
        "old_binding": digest(&serde_json::to_vec(&old)?),
        "new_binding": digest(&serde_json::to_vec(&successor)?),
        "original_state_preserved": true
    });
    Ok(result)
}
fn book_metadata(path: &Path) -> Result<fs::Metadata> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(m),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(Fail::new("paper_book_missing").into())
        }
        Err(_) => Err(Fail::new("paper_book_unreadable").into()),
    }
}
fn book_anchor(c: &Config) -> Result<Value> {
    let bytes = match fs::read(c.directory.join("book-identity.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Fail::new("book_identity_missing").into());
        }
        Err(_) => return Err(Fail::new("book_identity_unreadable").into()),
    };
    serde_json::from_slice(&bytes).map_err(|_| Fail::new("book_identity_invalid").into())
}
/// The current session's config as the controller starts on it. A book
/// closed before the file was edited opens by its own anchor, so the
/// controller can run the rollover that binds the edit to the next session.
/// An open book keeps the file's binding, and opening it refuses an edit.
pub(super) fn controller_config(c: &Config) -> Result<Config> {
    let mut c = current(c)?;
    if !c.directory.join("book-identity.json").try_exists()? {
        return Ok(c);
    }
    let anchored = anchored_binding(&c)?;
    if anchored == book_binding(&c)? {
        return Ok(c);
    }
    let (_, body) = bound_as(&c, &anchored, read_only)?;
    let (_, _, _, closed) = book_flags(&body)?;
    if closed {
        c.closed_book = Some(super::config::ClosedBookBinding {
            directory: c.directory.clone(),
            binding: anchored,
        });
    }
    Ok(c)
}
/// Whether `c` still matches the binding of the book its sessions root
/// points at: `unchanged`, `changed`, or `no_book` before the first book.
/// The planner never enters the binding. Any other edit binds the next
/// session's book at its rollover.
pub(super) fn binding_status(c: &Config) -> Result<&'static str> {
    let current = current(c)?;
    if !current.directory.join("book-identity.json").try_exists()? {
        return Ok("no_book");
    }
    Ok(if anchored_binding(&current)? == book_binding(&current)? {
        "unchanged"
    } else {
        "changed"
    })
}
pub(super) fn bound_state(c: &Config) -> Result<(Connection, String)> {
    bound_as(c, &book_binding(c)?, read_only)
}
/// The binding the book in `c.directory` records in its identity anchor.
fn anchored_binding(c: &Config) -> Result<String> {
    Ok(book_anchor(c)?["binding"]
        .as_str()
        .ok_or_else(|| Fail::new("book_identity_invalid"))?
        .to_owned())
}
/// Read a rollover's source book by its own identity anchor. A config edit
/// made after the close binds the next session, not this book, so the
/// source never has to match the edited file.
fn source_state(c: &Config) -> Result<(Connection, String)> {
    bound_as(c, &anchored_binding(c)?, read_only)
}
fn read_only(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}
/// Read the book in `c.directory` when its identity anchor names this file
/// and `binding`, and its stored state carries the same binding. `open`
/// opens the file read-only.
fn bound_as(
    c: &Config,
    binding: &str,
    open: impl FnOnce(&Path) -> Result<Connection>,
) -> Result<(Connection, String)> {
    let path = c.directory.join("paper.sqlite");
    let m = book_metadata(&path)?;
    let anchor = book_anchor(c)?;
    if !m.is_file()
        || anchor["device"] != m.dev()
        || anchor["inode"] != m.ino()
        || anchor["binding"] != binding
    {
        return Err(Fail::new("rollover_book_identity_mismatch").into());
    }
    let db = open(&path)?;
    let (bound, body) = super::book_db::load_canonical(&db)?;
    if bound != binding {
        return Err(Fail::new("rollover_state_identity_mismatch").into());
    }
    Ok((db, body))
}

fn book_flags(body: &str) -> Result<(u64, bool, bool, bool)> {
    let p: Portfolio = serde_json::from_str(body)?;
    p.reconcile()?;
    Ok((p.positions.len() as u64, p.stopped, p.halted, p.closed))
}
const STOPPED_CARRY_FILE: &str = "stopped-carry-acceptance.json";
const STOPPED_CARRY_REASON: &str = "operator_accepted_closed_stopped_carry";

fn stopped_carry_evidence(c: &Config, db: &Connection, body: &str) -> Result<Value> {
    let p: Portfolio = serde_json::from_str(body)?;
    p.reconcile()?;
    if LIVE_ENABLED
        || c.strategy != "model_planner_v1"
        || !p.model_led
        || !p.closed
        || !p.stopped
        || p.halted
        || p.positions.is_empty()
    {
        return Err("stopped_carry_requires_closed_stopped_non_halted_model_led_positions".into());
    }
    let operator_stop: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM ticks WHERE event='operator_stopped')",
        [],
        |r| r.get(0),
    )?;
    if !operator_stop {
        return Err("stopped_carry_operator_stop_evidence_missing".into());
    }
    let report = matching_report(c, body)?;
    let reported: Value = serde_json::from_slice(&report)?;
    if reported["live_enabled"] != false {
        return Err("stopped_carry_requires_paper_report".into());
    }
    let seal: Value = serde_json::from_slice(
        &crate::read_bounded(&c.directory.join("review.json"), 1_048_576)
            .map_err(|_| "stopped_carry_review_unavailable")?,
    )?;
    if seal["session"] != json!(c.session)
        || seal["closed"] != true
        || seal["state_hash"] != digest(body.as_bytes())
        || seal["report_hash"] != digest(&report)
    {
        return Err("stopped_carry_review_binding_changed".into());
    }
    Ok(json!({"binding":anchored_binding(c)?,"session":c.session,
        "state_hash":digest(body.as_bytes()),"report_hash":digest(&report),
        "live_enabled":false}))
}
fn accepted_stopped_carry(c: &Config, db: &Connection, body: &str) -> Result<Option<Value>> {
    let path = c.directory.join(STOPPED_CARRY_FILE);
    if !path.try_exists()? {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&private(&path)?)?;
    if value["reason"] != STOPPED_CARRY_REASON
        || value["accepted_at_ms"].as_i64().is_none()
        || value["evidence"] != stopped_carry_evidence(c, db, body)?
    {
        return Err("stopped_carry_acceptance_binding_changed".into());
    }
    Ok(Some(value))
}
fn accept_stopped_carry(c: &Config, confirmed: bool, now: i64) -> Result<Value> {
    if !confirmed {
        return Err("stopped_carry_confirm_paper_review_required".into());
    }
    c.validate()?;
    let _root_lock = controller_lock(c)?;
    let c = current(c)?;
    let _lock = AdvisoryLock::try_acquire(&c.directory.join("controller.lock"))?;
    let (db, body) = source_state(&c)?;
    if let Some(previous) = accepted_stopped_carry(&c, &db, &body)? {
        return Ok(previous);
    }
    let value = json!({"reason":STOPPED_CARRY_REASON,"accepted_at_ms":now,
        "evidence":stopped_carry_evidence(&c, &db, &body)?,"original_state_preserved":true});
    // A single append-only audit receipt: never truncate or replace an acceptance.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(c.directory.join(STOPPED_CARRY_FILE))?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&value)?)?;
    file.sync_all()?;
    fs::File::open(&c.directory)?.sync_all()?;
    Ok(value)
}
pub fn accept_stopped_carry_entry(path: &Path, confirmed: bool) -> ExitCode {
    let result = (|| -> Result<Value> {
        let c: Config = serde_json::from_slice(&fs::read(path)?)?;
        accept_stopped_carry(&c, confirmed, millis())
    })();
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "stopped_carry_refused_original_state_preserved: {}",
                failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
const HALTED_CARRY_FILE: &str = "halted-carry-acceptance.json";
const HALTED_CARRY_REASON: &str = "operator_accepted_closed_halted_protective_carry";
/// Protections-only halt health carried into the successor book.
pub(super) const PROTECTIVE_HEALTH: &str = "risk_halted_protective_exits_only";
const PROTECTIVE_CARRY_TICK: &str = "operator_protective_carry_adopted";

/// A closed, halted, non-flat model-led book may reach the next session only
/// through this reviewed acceptance. The halt, positions and original evidence
/// stay untouched; the successor runs protection-only with entries blocked.
fn halted_carry_evidence(c: &Config, db: &Connection, body: &str) -> Result<Value> {
    let p: Portfolio = serde_json::from_str(body)?;
    p.reconcile()?;
    if LIVE_ENABLED
        || c.strategy != "model_planner_v1"
        || !p.model_led
        || !p.closed
        || !p.halted
        || p.stopped
        || p.positions.is_empty()
    {
        return Err("halted_carry_requires_closed_halted_non_stopped_model_led_positions".into());
    }
    let (halt_reason, halt_source) = wide::last_halt_reason(db)?;
    let report = matching_report(c, body)?;
    let reported: Value = serde_json::from_slice(&report)?;
    if reported["live_enabled"] != json!(false) {
        return Err("halted_carry_requires_paper_report".into());
    }
    let seal: Value = serde_json::from_slice(
        &crate::read_bounded(&c.directory.join("review.json"), 1_048_576)
            .map_err(|_| "halted_carry_review_unavailable")?,
    )?;
    if seal["session"] != json!(c.session)
        || seal["closed"] != true
        || seal["state_hash"] != digest(body.as_bytes())
        || seal["report_hash"] != digest(&report)
    {
        return Err("halted_carry_review_binding_changed".into());
    }
    Ok(json!({"binding":anchored_binding(c)?,"session":c.session,
        "state_hash":digest(body.as_bytes()),"report_hash":digest(&report),
        "halt_reason":halt_reason,"halt_source":halt_source,"health":p.health,
        "open_positions":p.positions.len(),"live_enabled":false}))
}
fn accepted_halted_carry(c: &Config, db: &Connection, body: &str) -> Result<Option<Value>> {
    let path = c.directory.join(HALTED_CARRY_FILE);
    if !path.try_exists()? {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&private(&path)?)?;
    if value["reason"] != HALTED_CARRY_REASON
        || value["accepted_at_ms"].as_i64().is_none()
        || value["evidence"] != halted_carry_evidence(c, db, body)?
    {
        return Err("halted_carry_acceptance_binding_changed".into());
    }
    Ok(Some(value))
}
fn accept_halted_carry(c: &Config, confirmed: bool, now: i64) -> Result<Value> {
    if !confirmed {
        return Err("halted_carry_confirm_paper_review_required".into());
    }
    c.validate()?;
    let _root_lock = controller_lock(c)?;
    let c = current(c)?;
    let _lock = AdvisoryLock::try_acquire(&c.directory.join("controller.lock"))?;
    let (db, body) = source_state(&c)?;
    if let Some(previous) = accepted_halted_carry(&c, &db, &body)? {
        return Ok(previous);
    }
    let value = json!({"reason":HALTED_CARRY_REASON,"accepted_at_ms":now,
        "evidence":halted_carry_evidence(&c, &db, &body)?,"original_state_preserved":true});
    // A single append-only audit receipt: never truncate or replace an acceptance.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(c.directory.join(HALTED_CARRY_FILE))?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&value)?)?;
    file.sync_all()?;
    fs::File::open(&c.directory)?.sync_all()?;
    Ok(value)
}
pub fn accept_halted_carry_entry(path: &Path, confirmed: bool) -> ExitCode {
    let result = (|| -> Result<Value> {
        let c: Config = serde_json::from_slice(&fs::read(path)?)?;
        accept_halted_carry(&c, confirmed, millis())
    })();
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "halted_carry_refused_original_state_preserved: {}",
                failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
/// Exact successor evidence for the accepted halt. Recomputed on verification.
fn halted_carry_over(receipt: &Value) -> Result<Value> {
    Ok(json!({"reason":HALTED_CARRY_REASON,
        "acceptance_sha256":digest(&serde_json::to_vec(receipt)?),
        "halt_reason":receipt["evidence"]["halt_reason"],
        "halt_source":receipt["evidence"]["halt_source"],
        "health":PROTECTIVE_HEALTH,"halted":true,"entries_blocked":true}))
}
/// Record the adopted protection-only carry once, under the controller lock.
pub(super) fn record_protective_carry(db: &mut Connection, carry: &Value, at: i64) -> Result<()> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM ticks WHERE event=?)",
        [PROTECTIVE_CARRY_TICK],
        |r| r.get(0),
    )?;
    if exists {
        return Ok(());
    }
    let evidence = json!({"mode":"protection_only","source_session":carry["source_session"],
        "source_state_sha256":carry["source_state_hash"],
        "acceptance_sha256":carry["halted_carry"]["acceptance_sha256"],
        "halt_reason":carry["halted_carry"]["halt_reason"],
        "halt_source":carry["halted_carry"]["halt_source"],
        "entries_blocked":true,"halted":true,"paper_only":true,"live_enabled":false});
    db.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,?)",
        rusqlite::params![at, serde_json::to_string(&evidence)?, PROTECTIVE_CARRY_TICK],
    )?;
    Ok(())
}
/// Read-only proof for the reviewed clear of a carried protective halt: the
/// successor carry survives revalidation and its adoption tick matches exactly.
pub(super) fn protective_carry_evidence(c: &Config, db: &Connection) -> Result<Option<Value>> {
    let path = c.directory.join("carry-over.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(
        &crate::read_bounded(&path, 16_000_000).map_err(|_| "protective_carry_unreadable")?,
    )?;
    let Some(halted) = value.get("halted_carry").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    verify_carry(c, &value)?;
    use rusqlite::OptionalExtension;
    let recorded: Option<String> = db
        .query_row(
            "SELECT body FROM ticks WHERE event=? ORDER BY id DESC LIMIT 1",
            [PROTECTIVE_CARRY_TICK],
            |r| r.get(0),
        )
        .optional()?;
    let Some(recorded) = recorded else {
        return Ok(None);
    };
    let recorded: Value = serde_json::from_str(&recorded)?;
    if recorded["source_session"] != value["source_session"]
        || recorded["source_state_sha256"] != value["source_state_hash"]
        || recorded["acceptance_sha256"] != halted["acceptance_sha256"]
        || recorded["entries_blocked"] != true
        || recorded["halted"] != true
    {
        return Err("protective_carry_evidence_changed".into());
    }
    Ok(Some(halted.clone()))
}
pub(super) fn review(c: &Config) -> Result<Value> {
    let (db, body) = source_state(c)?;
    let (open, stopped, halted, closed) = book_flags(&body)?;
    if closed
        && open == 0
        && !halted
        && c.directory.join("review.json").exists()
        && let Some(ack) = acknowledged_review(c, &body)?
    {
        return Ok(ack);
    }
    let acceptance = accepted_stopped_carry(c, &db, &body)?;
    let halted_acceptance = accepted_halted_carry(c, &db, &body)?;
    let halted_admitted = halted_acceptance.is_some();
    // The sealed pre-stop report must prove the same already-closed flat book.
    // Accepting rollover never clears stopped or reopens this original state.
    let accepted_stop =
        stopped && closed && open == 0 && !halted && sealed_before_stop(c, &body).unwrap_or(false);
    let model_led = serde_json::from_str::<Portfolio>(&body).is_ok_and(|p| p.model_led);
    // A halted carry keeps the halt: only an explicitly reviewed acceptance can
    // admit a closed non-flat halted book, and a stopped halted book never can.
    let phase = BookPhase::from_flags(stopped, halted, closed);
    let carry = c.strategy == "model_planner_v1"
        && (!phase.stopped() || acceptance.is_some())
        && (!phase.halted() || halted_admitted)
        && !phase.carry_blocked()
        && phase.closed()
        && model_led;
    let verdict = SealVerdict::from_review(
        open,
        carry,
        phase.halted() && !halted_admitted,
        phase.stopped() && !accepted_stop && acceptance.is_none(),
    );
    let report = c.directory.join("report.json");
    let mut result = json!({"status":verdict.as_str(),"session":c.session,"open_unresolved":if carry {0}else{open},"carried_positions":if carry {open}else{0},"model_led":model_led,"carry_admitted":carry,"stopped":stopped,"halted":halted,"closed":closed,"state_hash":digest(body.as_bytes()),"report_hash":if report.exists(){Some(digest(&fs::read(report)?))}else{None}});
    if let Some(acceptance) = acceptance {
        result["reason"] = json!(STOPPED_CARRY_REASON);
        result["acceptance_hash"] = json!(digest(&serde_json::to_vec(&acceptance)?));
    }
    if let Some(acceptance) = halted_acceptance {
        result["reason"] = json!(HALTED_CARRY_REASON);
        result["halted_carry_admitted"] = json!(true);
        result["halt_reason"] = acceptance["evidence"]["halt_reason"].clone();
        result["acceptance_hash"] = json!(digest(&serde_json::to_vec(&acceptance)?));
    }
    if accepted_stop {
        use rusqlite::OptionalExtension;
        let stop: Option<(i64, String)> = db.query_row(
            "SELECT at,event FROM ticks WHERE event IN ('operator_stopped','stopped') ORDER BY id DESC LIMIT 1",
            [], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        let state: Value = serde_json::from_str(&body)?;
        result["reason"] = json!("stop_after_close_flat_book_accepted");
        result["stop_reason"] = stop
            .as_ref()
            .map(|(_, reason)| json!(reason))
            .unwrap_or_else(|| state["health"].clone());
        result["stop_at_ms"] = json!(stop.map(|(at, _)| at));
    }
    Ok(result)
}
fn sealed_before_stop(c: &Config, body: &str) -> Result<bool> {
    let bytes = crate::read_bounded(&c.directory.join("report.json"), 16_000_000)
        .map_err(|_| "report_unreadable")?;
    let seal: Value = serde_json::from_slice(&fs::read(c.directory.join("review.json"))?)?;
    if seal["session"] != json!(c.session)
        || seal["closed"] != true
        || seal["open_unresolved"] != 0
        || seal["report_hash"] != digest(&bytes)
    {
        return Ok(false);
    }
    let report: Value = serde_json::from_slice(&bytes)?;
    let mut prior = report
        .get("portfolio")
        .or_else(|| report.get("book"))
        .ok_or("report_book_missing")?
        .clone();
    if report["account"] != c.account
        || report["session"] != json!(c.session)
        || report["paper_only"] != true
        || prior["closed"] != true
        || prior["halted"] != false
        || prior["stopped"] != false
    {
        return Ok(false);
    }
    let mut current: Value = serde_json::from_str(body)?;
    for value in [&mut prior, &mut current] {
        let object = value.as_object_mut().ok_or("report_book_invalid")?;
        object.remove("stopped");
        object.remove("health");
    }
    Ok(prior == current)
}
const ACK_REASON: &str = "operator_acknowledged_closed_stopped_book";
fn acknowledged_body(body: &str, ack: &Value) -> Result<String> {
    if ack["state_hash"] == digest(body.as_bytes()) {
        return Ok(body.to_owned());
    }
    Err(Fail::new("acknowledgment_binding_changed").into())
}
fn matching_report(c: &Config, body: &str) -> Result<Vec<u8>> {
    let bytes = crate::read_bounded(&c.directory.join("report.json"), 16_000_000)
        .map_err(|_| Fail::new("acknowledge_report_unavailable"))?;
    let report: Value = serde_json::from_slice(&bytes)?;
    let state: Value = serde_json::from_str(body)?;
    let reported = report.get("portfolio").or_else(|| report.get("book"));
    if report["paper_only"] != true
        || report["account"] != c.account
        || report["session"] != json!(c.session)
        || reported != Some(&state)
    {
        return Err(Fail::new("acknowledge_report_state_mismatch").into());
    }
    Ok(bytes)
}
fn acknowledged_review(c: &Config, body: &str) -> Result<Option<Value>> {
    let bytes = crate::read_bounded(&c.directory.join("review.json"), 1_048_576)
        .map_err(|_| "acknowledgment_unavailable")?;
    let ack: Value = serde_json::from_slice(&bytes)?;
    if ack["reason"] != ACK_REASON {
        return Ok(None);
    }
    let sealed_body = acknowledged_body(body, &ack)?;
    if ack["status"] != SealVerdict::EligibleToSeal.as_str()
        || ack["session"] != json!(c.session)
        || ack["closed"] != true
        || ack["open_unresolved"] != 0
        || ack["halted"] != false
        || ack["acknowledged_at_ms"].as_i64().is_none()
        || ack["state_hash"] != digest(sealed_body.as_bytes())
        || ack["report_hash"] != digest(&matching_report(c, &sealed_body)?)
    {
        return Err(Fail::new("acknowledgment_binding_changed").into());
    }
    Ok(Some(ack))
}
fn acknowledge(c: &Config, confirmed: bool, now: i64) -> Result<Value> {
    if !confirmed {
        return Err(Fail::new("acknowledge_confirm_paper_review_required").into());
    }
    c.validate()?;
    // Serialize with rollover and with writers/resume of the selected original book.
    let _root_lock = controller_lock(c)?;
    let c = current(c)?;
    let _lock = AdvisoryLock::try_acquire(&c.directory.join("controller.lock"))?;
    let (_db, body) = source_state(&c)?;
    let (open, stopped, halted, closed) = book_flags(&body)?;
    if LIVE_ENABLED {
        return Err(Fail::new("acknowledge_live_enabled").into());
    }
    if !closed {
        return Err(Fail::new("acknowledge_book_not_closed").into());
    }
    if open != 0 {
        return Err(Fail::new("acknowledge_book_has_open_positions").into());
    }
    if halted {
        return Err(Fail::new("acknowledge_book_halted").into());
    }
    let report = matching_report(&c, &body)?;
    let path = c.directory.join("review.json");
    if path.exists() {
        // Preserve the first acknowledgment timestamp. Changed bindings require inspection.
        if let Some(previous) = acknowledged_review(&c, &body)? {
            return Ok(previous);
        }
    }
    let state: Value = serde_json::from_str(&body)?;
    let ack = json!({"status":SealVerdict::EligibleToSeal.as_str(),"reason":ACK_REASON,"session":c.session,
        "closed":closed,"open_unresolved":open,"stopped":stopped,"halted":halted,
        "acknowledged_at_ms":now,"report_hash":digest(&report),"state_hash":digest(body.as_bytes()),
        "stop_health":state["health"],"model_led":state["model_led"].as_bool().unwrap_or(false),"carry_admitted":false,"live_enabled":false});
    atomic(&path, &ack)?;
    Ok(ack)
}
pub fn acknowledge_entry(path: &Path, confirmed: bool) -> ExitCode {
    let result = (|| -> Result<Value> {
        let bytes = fs::read(path).map_err(|_| Fail::new("config_unreadable"))?;
        let c: Config = serde_json::from_slice(&bytes).map_err(|_| Fail::new("config_invalid"))?;
        acknowledge(&c, confirmed, millis())
    })();
    match result {
        Ok(v) => {
            println!("{v}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "closed_book_acknowledgment_refused_original_state_preserved: {}",
                failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
fn verify_decision(c: &Config, v: &Value) -> Result<()> {
    if v["reviewer"] != "none_model_led"
        || v["live_enabled"] != false
        || v["chosen"]["strategy_id"] != "model_led_v1"
        || v["chosen"]["execution_selector"] != c.strategy
        || v["capital"] != json!(c.allocation()?)
        || v["chosen"]["capital"] != v["capital"]
    {
        return Err(Fail::new("session_decision_model_led_mismatch").into());
    }
    Ok(())
}
/// The successor's strategy decision. `chosen` is the config the successor
/// binds; `c` is the source session's.
fn decision(c: &Config, chosen: &Config, old: &Value, day: NaiveDate) -> Result<Value> {
    Ok(json!({"reviewer":"none_model_led","live_enabled":false,
        "chosen":{"strategy_id":"model_led_v1","execution_selector":chosen.strategy,"capital":chosen.allocation()?},
        "capital":chosen.allocation()?,"carry_required":old.get("carry_admitted").unwrap_or(&old["model_led_account"])==true,
        "prior_review_hash":digest(&serde_json::to_vec(old)?),
        "migration":migration_evidence(c, day)?}))
}

pub(super) fn preview(c: &Config, now: i64) -> Result<Value> {
    let day = local(now).date_naive();
    if !c.is_trading_day(day)? {
        return Ok(
            json!({"status":PreviewStatus::from_calendar(day.weekday().number_from_monday()>5).as_str(),"live_enabled":false}),
        );
    }
    if day <= c.session {
        return Ok(json!({"status":PreviewStatus::CurrentSession.as_str(),"session":c.session}));
    }
    let old = review(c)?;
    Ok(
        json!({"status":PreviewStatus::from_review(old["status"].as_str().and_then(|status| SealVerdict::parse(status).ok()), minute(now)).as_str(),"session":day,"previous_session":c.next_sessions(day)?.1,"session_dir":root(c)?.join(day.to_string()),"review":old,"strategy_decision":decision(c,c,&old,day)?,"live_enabled":false}),
    )
}
/// Idle/blocked status shown when no rollover advance happened. A passed
/// pre-open window is a normal wait for the next session, not a review blocker
/// (#159): the dashboard must say so instead of demanding inspection.
pub(super) fn idle_status(c: &Config, day: NaiveDate, now: i64) -> Result<&'static str> {
    if day.weekday().number_from_monday() > 5 {
        return Ok(IdleStatus::WeekendIdle.as_str());
    }
    if !c.is_trading_day(day)? {
        return Ok(IdleStatus::HolidayIdle.as_str());
    }
    if preview(c, now).ok().is_some_and(|value| {
        value["status"]
            .as_str()
            .and_then(|status| PreviewStatus::parse(status).ok())
            == Some(PreviewStatus::MissedPreopenIdle)
    }) {
        return Ok(IdleStatus::MissedPreopenIdle.as_str());
    }
    Ok(IdleStatus::RolloverBlockedInspectReviewHumanRequired.as_str())
}

/// Carry evidence binds the untouched predecessor body, not a new allocation.
pub(super) fn verify_carry(c: &Config, value: &Value) -> Result<()> {
    verify_carry_with(c, value, false)
}

fn verify_carry_with(c: &Config, value: &Value, immutable: bool) -> Result<()> {
    if value["destination_binding"] != book_binding(c)? {
        return Err("carry_destination_binding_changed".into());
    }
    let source: NaiveDate = serde_json::from_value(value["source_session"].clone())?;
    if source >= c.session {
        return Err("carry_source_session".into());
    }
    let mut prior = c.clone();
    prior.session = source;
    prior.previous_session = serde_json::from_value(value["source_previous_session"].clone())?;
    prior.directory = root(c)?.join(source.to_string());
    // The source book keeps the config it was bound to, which an edit made
    // after its close no longer matches: its own anchor names its binding.
    let binding = anchored_binding(&prior)?;
    if value["source_binding"] != binding.as_str() {
        return Err("carry_source_changed".into());
    }
    // A live/uncheckpointed source WAL OR SHM must be read through SQLite.
    // A clean closed source is read immutably so no `-wal`/`-shm` sidecar is
    // made. The strict predecessor reader still refuses a non-empty sidecar.
    let book = prior.directory.join("paper.sqlite");
    let sidecar = ["-wal", "-shm"].iter().any(|suffix| {
        let path = PathBuf::from(format!("{}{suffix}", book.display()));
        fs::symlink_metadata(&path)
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false)
    });
    let (db, body) = bound_as(&prior, &binding, |path| {
        if sidecar && !immutable {
            read_only(path)
        } else {
            super::open_book_immutable(path)
        }
    })?;
    if value["source_state_hash"] != digest(body.as_bytes()) {
        return Err("carry_source_changed".into());
    }
    let mut p: Portfolio = serde_json::from_str(&body)?;
    if let Some(receipt) = accepted_halted_carry(&prior, &db, &body)? {
        // Halt stays sticky: only the reviewed protection-only successor is admitted.
        if p.stopped || !p.halted || !p.closed || !p.model_led || p.positions.is_empty() {
            return Err("carry_source_terminal".into());
        }
        p.stopped = false;
        p.closed = false;
        p.health = PROTECTIVE_HEALTH.into();
        if value["portfolio"] != serde_json::to_value(&p)? {
            return Err("carry_state_changed".into());
        }
        if value["halted_carry"] != halted_carry_over(&receipt)? {
            return Err("carry_state_changed".into());
        }
        return Ok(());
    }
    let accepted = accepted_stopped_carry(&prior, &db, &body)?.is_some();
    if (p.stopped && !accepted) || p.halted || !p.closed || !p.model_led {
        return Err("carry_source_terminal".into());
    }
    if !value["halted_carry"].is_null() {
        return Err("carry_state_changed".into());
    }
    p.stopped = false;
    p.closed = false;
    p.health = "carried_waiting_for_fresh_quotes".into();
    if value["portfolio"] != serde_json::to_value(p)? {
        return Err("carry_state_changed".into());
    }
    Ok(())
}
/// The config the next session binds: the file `c` was read from, read and
/// checked again, so an edit made after the close takes effect at the next
/// session. A config read from no file carries over as it is.
fn successor(c: &Config) -> Result<Config> {
    let Some(path) = &c.source else {
        return Ok(c.clone());
    };
    let next = Config::read(path)?;
    next.planner()?;
    next.log_trade_risk_above_loss_limit();
    if root(&next)? != root(c)? {
        return Err(Fail::new("rollover_config_sessions_root_changed").into());
    }
    Ok(next)
}
pub(super) fn advance(c: &Config, now: i64) -> Result<Option<Config>> {
    advance_checked(c, now, false)
}

pub(super) fn advance_pi(c: &Config, now: i64) -> Result<Option<Config>> {
    advance_checked(c, now, true)
}

fn configured_for_pi(c: &Config) -> bool {
    c.planner()
        .ok()
        .flatten()
        .is_some_and(|cfg| cfg.uses_pi_paper())
}

fn advance_checked(c: &Config, now: i64, require_pi: bool) -> Result<Option<Config>> {
    let mut plan = preview(c, now)?;
    let source = if plan["status"] == "rollover_ready" {
        // Check the dated successor before changing the original review, the
        // successor directory or the current pointer. Read the original policy
        // receipt as well because the selected planner file can change.
        let (db, body) = source_state(c)?;
        if require_pi && !configured_for_pi(c) {
            return Err(Fail::new("rollover_pi_paper_config_required").into());
        }
        Some((db, body))
    } else {
        None
    };
    if let Some(old) = plan.get("review")
        && old["reason"] != STOPPED_CARRY_REASON
        && old["reason"] != HALTED_CARRY_REASON
        && old["reason"] != ACK_REASON
    {
        atomic(&c.directory.join("review.json"), old)?;
    }
    let Some((source_db, body)) = source else {
        return Ok(None);
    };
    // The controller must persist its closed state and report before this commit.
    if plan["review"]["closed"] != true || plan["review"]["report_hash"].is_null() {
        return Err(Fail::new("rollover_requires_sealed_report").into());
    }
    let mut next = successor(c)?;
    next.session = serde_json::from_value(plan["session"].clone())?;
    next.previous_session = serde_json::from_value(plan["previous_session"].clone())?;
    next.directory = root(c)?.join(next.session.to_string());
    next.validate()?;
    // Sleeve capital funds a fresh book only. A carried book keeps the
    // closed book's allocation ledger, and its store refuses other capitals.
    let source_book: Portfolio = serde_json::from_str(&body)?;
    if super::book_db::config_capitals(&next)?
        != super::book_db::allocations_capitals(&source_book.allocations)?
    {
        return Err(Fail::new("rollover_sleeve_capital_changed").into());
    }
    fs::create_dir_all(root(c)?)?;
    if next.directory.exists() {
        // A crash may leave only the decision before the pointer commit. Anything
        // else must be inspected, never adopted as a second primary book. The
        // rollover's own temp files are not a second book: they hold a value it
        // never committed, so it removes them and writes again.
        let mut interrupted = Vec::new();
        for entry in fs::read_dir(&next.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if interrupted_write(&name) {
                interrupted.push(entry.path());
            } else if name != "carry-over.json"
                && name != "strategy-decision.json"
                && !(name == "model-review-attempt.json"
                    && next.directory.join("strategy-decision.json").is_file())
            {
                return Err(Fail::new("rollover_existing_book_requires_review").into());
            }
        }
        // Only once nothing else is left: drop this rollover's own leftovers.
        for path in interrupted {
            fs::remove_file(path)?;
        }
    } else {
        fs::create_dir(&next.directory)?;
    }
    fs::set_permissions(&next.directory, fs::Permissions::from_mode(0o700))?;
    let saved = next.directory.join("strategy-decision.json");
    plan["strategy_decision"] = if saved.exists() {
        serde_json::from_slice(
            &crate::read_bounded(&saved, 1_048_576).map_err(|_| "saved_decision_unreadable")?,
        )?
    } else {
        decision(c, &next, &plan["review"], next.session)?
    };
    verify_decision(&next, &plan["strategy_decision"])?;
    atomic(
        &next.directory.join("strategy-decision.json"),
        &plan["strategy_decision"],
    )?;
    if let Ok(mut p) = serde_json::from_str::<Portfolio>(&body)
        && p.model_led
    {
        let halted_acceptance = accepted_halted_carry(c, &source_db, &body)?;
        if halted_acceptance.is_some() {
            // Carried as halted protection-only: the halt, positions and source
            // evidence are preserved; entries stay blocked until planner-recover.
            if p.stopped || !p.halted || !p.closed || p.positions.is_empty() {
                return Err("carry_terminal_state".into());
            }
            p.health = PROTECTIVE_HEALTH.into();
        } else if (p.stopped && accepted_stopped_carry(c, &source_db, &body)?.is_none())
            || p.halted
            || !p.closed
        {
            return Err("carry_terminal_state".into());
        }
        p.stopped = false;
        p.closed = false;
        if halted_acceptance.is_none() {
            p.health = "carried_waiting_for_fresh_quotes".into();
        }
        let mut carry = json!({"source_session":c.session,"source_previous_session":c.previous_session,"source_binding":anchored_binding(c)?,"source_state_hash":digest(body.as_bytes()),"destination_binding":book_binding(&next)?,"portfolio":p});
        if let Some(receipt) = &halted_acceptance {
            carry["halted_carry"] = halted_carry_over(receipt)?;
        }
        let path = next.directory.join("carry-over.json");
        if path.exists() {
            let existing: Value = serde_json::from_slice(
                &crate::read_bounded(&path, 16_000_000).map_err(|_| "carry_unreadable")?,
            )?;
            if existing != carry {
                return Err("carry_changed".into());
            }
        } else {
            atomic(&path, &carry)?;
        }
    }
    atomic(
        &root(c)?.join("current.json"),
        &json!({"account":c.account,"session":next.session}),
    )?;
    Ok(Some(next))
}
fn offline_migration(c: &Config, target: NaiveDate) -> Value {
    if let Ok(evidence) = migration_evidence(c, target) {
        return evidence;
    }
    if c.paper_cost_transition
        .as_ref()
        .is_none_or(|t| t.source_session != c.session)
    {
        return Value::Null;
    }
    json!({"kind":"explicit_paper_cost_transition","original_state_preserved":true})
}
/// Advance an already-validated rollover while the controller is stopped.
/// The root lock is always taken before the selected source book lock. The
/// committed pointer, not the config's `session`, selects the source: a
/// stopped controller can leave the reviewed config naming the original
/// session after later sessions have already started. The requested `--now`
/// session guards the transition; the command never advances backwards or
/// replays a transition that the pointer already contains.
fn advance_offline(c: &Config, now: i64, confirmed: bool) -> Result<Value> {
    if !confirmed {
        return Err(Fail::new("rollover_advance_confirm_paper_review_required").into());
    }
    c.validate()?;
    if LIVE_ENABLED {
        return Err(Fail::new("rollover_advance_live_enabled").into());
    }
    let _root_lock = controller_lock(c)?;
    let selected = current(c)?;
    let _source_lock = AdvisoryLock::try_acquire(&selected.directory.join("controller.lock"))?;
    if selected.session >= local(now).date_naive() {
        // Preserve the first transition. The pointer already contains the
        // requested target (or a stale --now is behind it); change nothing.
        let migration = offline_migration(c, selected.session);
        return Ok(json!({
            "status":"already_advanced",
            "source_session":c.session,
            "target_session":selected.session,
            "source_binding":book_binding(c)?,
            "target_binding":book_binding(&selected)?,
            "migration":migration,
            "migration_kind":migration.get("kind").cloned().unwrap_or(Value::Null),
            "source_unchanged":true,
            "live_enabled":false
        }));
    }
    let plan = preview(&selected, now)?;
    if plan["status"] != "rollover_ready" {
        return Err(Fail::new("rollover_advance_not_ready").into());
    }
    // The existing transition/closed-book/carry checks run here exactly once.
    let next = advance(&selected, now)?.ok_or_else(|| Fail::new("rollover_advance_not_ready"))?;
    let migration = plan["strategy_decision"]["migration"].clone();
    Ok(json!({
        "status":"advanced",
        "preview_status":"rollover_ready",
        "source_session":selected.session,
        "target_session":next.session,
        "source_binding":anchored_binding(&selected)?,
        "target_binding":book_binding(&next)?,
        "migration":migration,
        "migration_kind":migration.get("kind").cloned().unwrap_or(Value::Null),
        "source_unchanged":true,
        "live_enabled":false
    }))
}
pub fn advance_entry(path: &Path, now: Option<DateTime<FixedOffset>>, confirmed: bool) -> ExitCode {
    let result = (|| -> Result<Value> {
        let now = now
            .ok_or_else(|| Fail::new("rollover_advance_now_required"))?
            .timestamp_millis();
        let bytes = fs::read(path).map_err(|_| Fail::new("config_unreadable"))?;
        let c: Config = serde_json::from_slice(&bytes).map_err(|_| Fail::new("config_invalid"))?;
        advance_offline(&c, now, confirmed)
    })();
    match result {
        Ok(v) => {
            println!("{v}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "rollover_advance_refused_original_state_preserved: {}",
                failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}
pub fn entry(path: &Path, now: i64) -> ExitCode {
    let result = (|| -> Result<Value> {
        let c: Config = serde_json::from_slice(&fs::read(path)?)?;
        c.validate()?;
        preview(&current(&c)?, now)
    })();
    match result {
        Ok(v) => {
            println!("{v}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "rollover_preview_unavailable_inspect_original_book: {}",
                failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}

pub(super) fn published_decision(c: &Config) -> Value {
    fs::read(c.directory.join("strategy-decision.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}
/// Release the flock when its owning operation ends, even if a concurrent
/// fork still holds the open file description until exec closes CLOEXEC fds.
pub(super) struct ControllerLock(pub(super) fs::File);

impl Drop for ControllerLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(super) fn controller_lock(c: &Config) -> Result<ControllerLock> {
    fs::create_dir_all(root(c)?)?;
    let f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root(c)?.join("controller.lock"))?;
    f.try_lock_exclusive()?;
    Ok(ControllerLock(f))
}

pub(super) fn record_review(c: &Config) -> Result<()> {
    let reviewed = review(c)?;
    if reviewed["reason"] == ACK_REASON
        || reviewed["reason"] == STOPPED_CARRY_REASON
        || reviewed["reason"] == HALTED_CARRY_REASON
    {
        return Ok(());
    }
    atomic(&c.directory.join("review.json"), &reviewed)
}

/// Bounded, read-only book admission for release activation. Unknown state defers.
pub struct BookAdmission {
    pub open_positions: u64,
    pub halted: bool,
    /// An open session book that an operator stopped; a restart keeps it stopped.
    pub open_stopped: bool,
    pub flat_safe: bool,
    pub stopped_safe: bool,
    /// A closed, settled model-led book already carrying positions. The
    /// updater may adopt it only while the exchange is closed (#153).
    pub carried_safe: bool,
}
pub(super) fn update_book(path: &Path) -> Result<BookAdmission> {
    let c: Config = serde_json::from_slice(&fs::read(path)?)?;
    c.validate()?;
    // The book as the controller would start on it: a closed book by its own
    // anchor even after the file was edited, an open one only by the file.
    let c = controller_config(&c)?;
    let (_, body) = bound_state(&c)?;
    let (open, stopped, halted, closed) = book_flags(&body)?;
    let portfolio = serde_json::from_str::<Portfolio>(&body).ok();
    // The flat rule stays the in-session contract. A carried book can only be
    // adopted read-only when every journal is settled; the successor session
    // still starts through the reviewed rollover/carry path.
    let carried_safe = closed
        && !halted
        && portfolio.as_ref().is_some_and(|p| {
            p.reconcile().is_ok()
                && p.closed
                && p.model_led
                && !p.stopped
                && !p.halted
                && !p.positions.is_empty()
        });
    Ok(BookAdmission {
        open_positions: open,
        halted,
        open_stopped: stopped && !closed,
        flat_safe: open == 0 && closed && !halted,
        // Carried holdings are allowed because the book is preserved and the
        // controller stays stopped until an explicit resume. A closed flat book
        // needs no restart either, even when a planner halt remains: this is the
        // reviewed path that deploys first and clears the halt with the new
        // release, avoiding a cross-version authority rebind (#158).
        // A closed book that carries positions is safe too: with the service
        // stopped nothing trades, and the next start rolls it over.
        stopped_safe: carried_safe
            || portfolio
                .as_ref()
                .is_some_and(|p| (p.stopped && !p.halted) || (p.closed && p.positions.is_empty())),
        carried_safe,
    })
}

/// Exchange-closed probe for the carried-adoption rule. The NSE calendar is
/// authoritative; an unreadable calendar defers (returns false).
pub(super) fn market_closed(path: &Path, now: i64) -> Result<bool> {
    let c: Config = serde_json::from_slice(&fs::read(path)?)?;
    Ok(!c
        .calendar_at(local(now).date_naive())?
        .is_open(nivra_core::time::Timestamp::from_epoch_millis(now)?)?)
}

/// Operator-stopped deployment admission: a stopped, non-halted book, a closed
/// flat book, or a closed book carrying settled model-led positions. Carried
/// holdings are allowed because the book is preserved byte-for-byte and the
/// controller stays stopped until the operator starts it.
pub(super) fn stopped_book_safe(path: &Path) -> Result<bool> {
    if let Ok(book) = update_book(path) {
        return Ok(book.stopped_safe);
    }
    // A stopped host with no `paper.sqlite` yet (a fresh paper book) has no
    // open positions or active risk to protect, so `--operator-stopped` may
    // safely swap the release before the new book starts.
    let c: Config = serde_json::from_slice(&fs::read(path)?)?;
    let c = current(&c)?;
    Ok(!c.directory.join("paper.sqlite").exists())
}

mod fresh;
pub use fresh::open_fresh_entry;
pub(super) use fresh::pending_for as pending_fresh_book;
