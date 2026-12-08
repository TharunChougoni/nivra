//! Sealed closed-book proof. A closed book whose report and review seal match its
//! state is never reopened by planner initialization or incident handling.
use super::*;
use nivra_core::execution::Portfolio;
use serde_json::Value;

// The report timestamp is the durable close boundary, authenticated by review.json.
fn sealed(c: &Config, p: &Portfolio) -> Result<()> {
    let report = crate::read_bounded(&c.directory.join("report.json"), 16_000_000)
        .map_err(|_| "disposition_report_unreadable")?;
    let review = crate::read_bounded(&c.directory.join("review.json"), 1_048_576)
        .map_err(|_| "disposition_review_unreadable")?;
    let r: Value = nivra_core::native::decode(&report)?;
    let seal: Value = nivra_core::native::decode(&review)?;
    let reported: Portfolio = serde_json::from_value(r["portfolio"].clone())?;
    reported.reconcile()?;
    if LIVE_ENABLED
        || r["account"] != c.account
        || r["session"] != c.session.to_string()
        || r["paper_only"] != true
        || r["live_enabled"] != false
        || !reported.closed
        || seal["session"] != c.session.to_string()
        || seal["closed"] != true
        || seal["halted"] != reported.halted
        || seal["open_unresolved"] != 0
        || seal["report_hash"] != digest(&report)
        || seal["state_hash"] != digest(serde_json::to_string(&reported)?.as_bytes())
    {
        return Err("disposition_report_seal_mismatch".into());
    }
    let mut comparable = p.clone();
    comparable.health.clone_from(&reported.health);
    comparable.stopped = reported.stopped;
    comparable.halted = reported.halted;
    if comparable != reported || !reported.positions.is_empty() {
        return Err("disposition_financial_state_changed".into());
    }
    Ok(())
}
pub(super) fn closed_sealed(c: &Config, p: &Portfolio) -> bool {
    p.closed && sealed(c, p).is_ok()
}
