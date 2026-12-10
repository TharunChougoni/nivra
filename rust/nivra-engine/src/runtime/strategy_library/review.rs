//! Strategy review gate: deterministic Luau static check bound to exact source
//! bytes, runner bytes, Luau runtime fingerprint and review-policy version.
use super::super::strategy::{WorkerConfig, runner_sha256};
use nivra_core::replay::digest;
use nivra_luau::luau::{action::static_check, luau_runtime_fingerprint};
use serde::{Deserialize, Serialize};

pub(crate) const REVIEW_POLICY_VERSION: u32 = 3;
pub(crate) const STATIC_CHECK_MODEL: &str = "luau_static_check";

/// Content hash of the review gate itself (policy version, Luau runtime
/// fingerprint, and action runner).
pub(crate) fn review_policy_sha256() -> String {
    digest(
        format!(
            "v={REVIEW_POLICY_VERSION}\npolicy={STATIC_CHECK_MODEL}\nruntime={}\nrunner={}",
            luau_runtime_fingerprint(),
            runner_sha256()
        )
        .as_bytes(),
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EntryReview {
    pub verdict: String,
    pub model: String,
    pub source_sha256: String,
    pub runner_sha256: String,
    pub policy_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    pub reviewed_at_ms: i64,
}

impl EntryReview {
    pub(crate) fn is_current(&self, source_sha256: &str) -> bool {
        self.verdict == "safe"
            && self.source_sha256 == source_sha256
            && self.runner_sha256 == runner_sha256()
            && self.policy_sha256 == review_policy_sha256()
    }
}

/// Validate UTF-8 and source size, compile `source` in the strategy sandbox,
/// run its top level and check that it defines its entrypoint. The sandbox
/// removes everything else a review would look for: files, network, clocks,
/// modules and bytecode.
pub(crate) fn luau_static_check(source: &[u8]) -> Result<(), Vec<String>> {
    static_check(source, WorkerConfig::default().budget().startup)
}

/// Run the deterministic Luau static check and return a current review record
/// (reusing `cached` if it matches current source, runner, and policy hashes).
pub(crate) fn review_source(
    source: &[u8],
    cached: Option<&EntryReview>,
    now_ms: i64,
) -> std::result::Result<EntryReview, Vec<String>> {
    luau_static_check(source)?;
    let source_sha256 = digest(source);
    if let Some(existing) = cached
        && existing.is_current(&source_sha256)
    {
        return Ok(existing.clone());
    }
    Ok(EntryReview {
        verdict: "safe".into(),
        model: STATIC_CHECK_MODEL.into(),
        source_sha256,
        runner_sha256: runner_sha256(),
        policy_sha256: review_policy_sha256(),
        reasons: Vec::new(),
        reviewed_at_ms: now_ms,
    })
}

/// Deterministic Luau static check for `archive_bars_luau_v1` swing strategies:
/// validates UTF-8, compiles inside the hardened bar sandbox, executes top-level
/// initialization under budget, and verifies `on_bars` is defined.
pub(crate) fn review_bar_source(
    source: &[u8],
    params_json: &str,
    cached: Option<&EntryReview>,
    now_ms: i64,
) -> std::result::Result<EntryReview, Vec<String>> {
    let text = std::str::from_utf8(source).map_err(|_| vec!["source_not_utf8".into()])?;
    nivra_luau::luau::bar::BarVm::new(&nivra_luau::luau::bar::BarWorkerInit {
        source: text.to_owned(),
        params_json: params_json.to_owned(),
        memory_limit: nivra_luau::luau::BAR_MEMORY_LIMIT as u64,
        wall_ms: 2_000,
    })
    .map_err(|e| vec![e.to_string()])?;
    let source_sha256 = digest(source);
    if let Some(existing) = cached
        && existing.is_current(&source_sha256)
    {
        return Ok(existing.clone());
    }
    Ok(EntryReview {
        verdict: "safe".into(),
        model: STATIC_CHECK_MODEL.into(),
        source_sha256,
        runner_sha256: runner_sha256(),
        policy_sha256: review_policy_sha256(),
        reasons: Vec::new(),
        reviewed_at_ms: now_ms,
    })
}
