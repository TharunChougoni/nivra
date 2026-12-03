use super::*;
use nivra_core::decision::{Intent, PlanSide, Proposer, Verdict, validate_actions};
use nivra_core::execution::{Instrument, Portfolio};
use nivra_core::market::Segment;
use serde_json::Value;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TradePlan {
    pub actions: Vec<Value>,
    pub stance: String,
    pub notes: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_reasons: Vec<CandidateReason>,
    /// Optional advisory acknowledgements of directive IDs delivered to decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_acknowledgements: Option<Vec<String>>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateReason {
    pub instrument_key: String,
    pub reason: String,
}
fn balanced_object_spans(raw: &str) -> Vec<(usize, usize)> {
    let bytes = raw.as_bytes();
    let mut spans = Vec::new();
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    for (index, byte) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if *byte == b'\\' {
                escape = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match *byte {
            b'"' => in_string = true,
            b'{' => stack.push(index),
            b'}' => {
                if let Some(start) = stack.pop() {
                    spans.push((start, index + 1));
                }
            }
            _ => {}
        }
    }
    spans
}
fn decode_plan(raw: &str) -> Option<Value> {
    let value = nivra_core::native::decode(raw.as_bytes()).ok()?;
    serde_json::from_value::<TradePlan>(value.clone()).ok()?;
    Some(value)
}
/// The whole document, or the last balanced object that is a trade plan.
/// Prose before the JSON object is kept out of schema validation.
pub(crate) fn plan_document(raw: &str) -> Result<Value> {
    let mut found = decode_plan(raw);
    if found.is_none() {
        for (start, end) in balanced_object_spans(raw) {
            if let Some(value) = decode_plan(&raw[start..end]) {
                found = Some(value);
            }
        }
    }
    found.ok_or_else(|| "planner_json_invalid".into())
}
/// Reserve sequential cash/units so individually valid actions cannot overspend together.
#[cfg(test)]
pub(crate) fn validate(
    raw: &str,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
) -> Result<Vec<Verdict>> {
    validate_for_decision(raw, p, instruments, now)
}
/// Validate an fno-lane plan's schema, sizing, cash and holdings.
pub(crate) fn validate_for_decision(
    raw: &str,
    p: &Portfolio,
    instruments: &[Instrument],
    now: i64,
) -> Result<Vec<Verdict>> {
    let decoded = plan_document(raw)?;
    let plan: TradePlan = serde_json::from_value(decoded).map_err(|_| "planner_schema_invalid")?;
    if plan.actions.len() > 200
        || plan.stance.len() > 256
        || plan.notes.len() > 8192
        || plan.candidate_reasons.len() > 200
        || plan.candidate_reasons.iter().any(|r| {
            r.instrument_key.is_empty()
                || r.instrument_key.len() > 256
                || r.reason.is_empty()
                || r.reason.len() > 2048
        })
    {
        return Err("planner_plan_bounds".into());
    }
    validate_actions(
        plan.actions.into_iter().map(Intent::from).collect(),
        p,
        instruments,
        now,
        Proposer::Decision,
        &|_| None,
    )
}
/// The fno lane trades Nifty options; strategies own cash entries. True
/// when the plan would buy a cash name. Sells and exit revisions stay allowed.
pub(crate) fn buys_cash(verdicts: &[Verdict]) -> bool {
    verdicts.iter().filter_map(|v| v.action.as_ref()).any(|a| {
        matches!(a.side, PlanSide::Buy)
            && Segment::from_key(&a.instrument_key) != Some(Segment::NseFo)
    })
}
