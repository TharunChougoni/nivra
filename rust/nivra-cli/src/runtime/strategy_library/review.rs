//! Strategy review gate: a deterministic compile check plus cheap model
//! review, bound to exact source bytes, runner bytes and review-policy version.
use super::super::strategy::{WorkerConfig, runner_sha256};
use crate::runtime::agent::{AgentClient, AgentSettings};
use crate::runtime::planner::StrategyReviewSettings;
use nivra_core::replay::digest;
use nivra_sandbox::luau::{
    ACTION_MEMORY_LIMIT, LuauLimits, action::ACTION_ENTRYPOINT, compile_check,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(crate) const REVIEW_POLICY_VERSION: u32 = 2;

/// Content hash of the review gate itself (policy version and runner).
pub(crate) fn review_policy_sha256() -> String {
    digest(format!("v={REVIEW_POLICY_VERSION}\n{}", runner_sha256()).as_bytes())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewVerdict {
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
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

/// Compile `source` in the strategy sandbox, run its top level and check that
/// it defines its entrypoint. The sandbox takes away everything else a review
/// would look for: files, network, clocks, modules and bytecode.
pub(crate) fn static_check(source: &[u8]) -> Result<(), Vec<String>> {
    let source = std::str::from_utf8(source).map_err(|_| vec!["invalid_utf8".to_owned()])?;
    let limits = LuauLimits {
        memory_limit_bytes: ACTION_MEMORY_LIMIT,
        wall_deadline: Some(WorkerConfig::default().budget().startup),
        ..LuauLimits::default()
    };
    compile_check(source, &[ACTION_ENTRYPOINT], &limits).map_err(|error| vec![error.to_string()])
}

/// Review gate result combining both the compile check and model review.
pub(crate) trait ModelReviewer {
    fn review_source(
        &mut self,
        source: &str,
    ) -> std::result::Result<(String, ReviewVerdict), String>;
}

/// Model reviewer backed by a short-lived `nivra-agent` process in an
/// ephemeral in-memory session (`review_strategy`).
pub(crate) struct PiModelReviewer<'a> {
    pub settings: &'a AgentSettings,
    pub target: &'a StrategyReviewSettings,
    pub request_id: String,
    pub source_sha256: String,
}

impl ModelReviewer for PiModelReviewer<'_> {
    fn review_source(
        &mut self,
        source: &str,
    ) -> std::result::Result<(String, ReviewVerdict), String> {
        let mut client = AgentClient::spawn(self.settings, &[])
            .map_err(|e| crate::runtime::failure_code(e.as_ref()))?;
        let outcome = client.review_strategy(
            &self.request_id,
            &self.target.model,
            self.target.fallback.as_ref(),
            source,
            &self.source_sha256,
            Duration::from_millis(self.target.timeout_ms),
        );
        let _ = client.shutdown();
        outcome.map_err(|e| crate::runtime::failure_code(e.as_ref()))
    }
}

/// Run both the compile check and model review (reusing a cached safe review if
/// `cached` matches current source, runner, and policy hashes).
pub(crate) fn review_source(
    source: &[u8],
    cached: Option<&EntryReview>,
    reviewer: &mut dyn ModelReviewer,
    now_ms: i64,
) -> std::result::Result<EntryReview, Vec<String>> {
    static_check(source)?;
    let source_sha256 = digest(source);
    if let Some(existing) = cached
        && existing.is_current(&source_sha256)
    {
        return Ok(existing.clone());
    }
    let text = std::str::from_utf8(source).map_err(|_| vec!["invalid_utf8".to_owned()])?;
    let (model, verdict) = reviewer.review_source(text).map_err(|err| vec![err])?;
    if verdict.verdict != "safe" {
        return Err(if verdict.reasons.is_empty() {
            vec!["strategy_review_model_unsafe".to_owned()]
        } else {
            verdict.reasons
        });
    }
    Ok(EntryReview {
        verdict: "safe".into(),
        model,
        source_sha256,
        runner_sha256: runner_sha256(),
        policy_sha256: review_policy_sha256(),
        reasons: verdict.reasons,
        reviewed_at_ms: now_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_compile_check_names_the_line_and_needs_the_entrypoint() {
        let check = |source: &str| static_check(source.as_bytes()).map_err(|r| r.join(","));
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
        assert_eq!(static_check(&[0xff]), Err(vec!["invalid_utf8".into()]));
    }

    struct StubReviewer {
        calls: usize,
        verdict: &'static str,
        reasons: Vec<&'static str>,
    }

    impl ModelReviewer for StubReviewer {
        fn review_source(
            &mut self,
            _source: &str,
        ) -> std::result::Result<(String, ReviewVerdict), String> {
            self.calls += 1;
            Ok((
                "fake:gate".into(),
                ReviewVerdict {
                    verdict: self.verdict.into(),
                    reasons: self.reasons.iter().map(|s| (*s).to_owned()).collect(),
                },
            ))
        }
    }

    #[test]
    fn model_review_caches_by_source_runner_and_policy_and_blocks_unsafe() {
        let safe_src = b"function on_observation(obs) return {} end";
        let mut ok_reviewer = StubReviewer {
            calls: 0,
            verdict: "safe",
            reasons: Vec::new(),
        };
        let review = review_source(safe_src, None, &mut ok_reviewer, 10).unwrap();
        assert_eq!(ok_reviewer.calls, 1);
        assert!(review.is_current(&digest(safe_src)));

        // Cached safe review skips a second model call for identical source+runner+policy.
        let again = review_source(safe_src, Some(&review), &mut ok_reviewer, 20).unwrap();
        assert_eq!(again, review);
        assert_eq!(ok_reviewer.calls, 1);

        // Editing source bytes invalidates the cache and triggers re-review.
        let modified = b"function on_observation(obs) return { actions = {} } end";
        assert!(!review.is_current(&digest(modified)));
        let updated = review_source(modified, Some(&review), &mut ok_reviewer, 30).unwrap();
        assert_eq!(ok_reviewer.calls, 2);
        assert_eq!(updated.source_sha256, digest(modified));

        // Model flagging unsafe blocks approval.
        let mut bad_reviewer = StubReviewer {
            calls: 0,
            verdict: "unsafe",
            reasons: vec!["suspicious_loop"],
        };
        let err = review_source(safe_src, None, &mut bad_reviewer, 40).unwrap_err();
        assert_eq!(err, vec!["suspicious_loop".to_owned()]);
    }
}
