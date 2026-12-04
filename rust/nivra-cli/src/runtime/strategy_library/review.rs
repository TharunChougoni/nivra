//! Strategy review gate: deterministic Luau static check bound to exact source
//! bytes, runner bytes, Luau runtime fingerprint and review-policy version.
use super::super::strategy::{WorkerConfig, runner_sha256};
use nivra_core::replay::digest;
use nivra_sandbox::luau::{
    ACTION_MEMORY_LIMIT, LuauLimits, action::ACTION_ENTRYPOINT, compile_check,
    luau_runtime_fingerprint,
};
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
    let limits = LuauLimits {
        memory_limit_bytes: ACTION_MEMORY_LIMIT,
        wall_deadline: Some(WorkerConfig::default().budget().startup),
        ..LuauLimits::default()
    };
    if source.len() > limits.max_source_bytes {
        return Err(vec![format!(
            "source_too_large: {} bytes, limit {}",
            source.len(),
            limits.max_source_bytes
        )]);
    }
    let source = std::str::from_utf8(source).map_err(|_| vec!["invalid_utf8".to_owned()])?;
    compile_check(source, &[ACTION_ENTRYPOINT], &limits).map_err(|error| vec![error.to_string()])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_compile_check_names_the_line_and_needs_the_entrypoint() {
        let check = |source: &str| luau_static_check(source.as_bytes()).map_err(|r| r.join(","));
        assert_eq!(check("function on_observation(obs) return {} end"), Ok(()));
        for (source, reason) in [
            ("", "entrypoint_missing"),
            ("on_observation = 1", "entrypoint_missing"),
            (
                "def on_observation(obs):\n    return []",
                "syntax_error at line 1",
            ),
            ("\nlocal os = os.time()", "runtime_error at line 2"),
            ("require('x')", "runtime_error at line 1"),
        ] {
            let refused = check(source).unwrap_err();
            assert!(refused.contains(reason), "{source}: {refused}");
        }
        assert_eq!(luau_static_check(&[0xff]), Err(vec!["invalid_utf8".into()]));
        let oversized = vec![b' '; LuauLimits::default().max_source_bytes + 1];
        let refused = luau_static_check(&oversized).unwrap_err();
        assert!(refused[0].starts_with("source_too_large"), "{}", refused[0]);
    }

    #[test]
    fn deterministic_review_caches_by_source_runner_and_policy_and_blocks_unsafe() {
        let safe_src = b"function on_observation(obs) return {} end";
        let review = review_source(safe_src, None, 10).unwrap();
        assert_eq!(review.model, STATIC_CHECK_MODEL);
        assert_eq!(review.policy_sha256, review_policy_sha256());
        assert!(review.is_current(&digest(safe_src)));

        // Cached safe review keeps its original timestamp for identical source+runner+policy.
        let again = review_source(safe_src, Some(&review), 20).unwrap();
        assert_eq!(again, review);
        assert_eq!(again.reviewed_at_ms, 10);

        // Editing source bytes invalidates the cache and records a new review.
        let modified = b"function on_observation(obs) return { actions = {} } end";
        assert!(!review.is_current(&digest(modified)));
        let updated = review_source(modified, Some(&review), 30).unwrap();
        assert_eq!(updated.source_sha256, digest(modified));
        assert_eq!(updated.reviewed_at_ms, 30);

        // Invalid or sandbox-escaping source is refused deterministically.
        let err = review_source(b"os.execute('id')", None, 40).unwrap_err();
        assert!(err[0].contains("runtime_error"), "{err:?}");
    }
}
