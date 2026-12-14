//! Which action strategy the executor runs now. One fold answers the
//! executor, the lane briefs and the dashboard, so they never disagree.
//!
//! An owner pin has priority. An explicit desk choice includes fallbacks and
//! stand-down. Without a choice the newest eligible cash version runs, or
//! the first configured reference when no version can run on this build.
//!
//! The options sleeve runs the lane's choice: an accepted options version
//! (see [`super::options`]) or a configured options reference that passes the
//! static review, else the first such reference. An options version that is
//! disabled or fails the review hands over to the references. A lane
//! stand-down there runs nothing.
//!
//! The swing sleeve runs the owner's pin whatever its rung, else the lane's
//! choice of an eligible swing version, else a configured daily swing fallback
//! when no accepted version has been selected (a lane stand-down or a refused
//! accepted choice runs nothing and triggers protective exits). Paper only.
use super::options::OptionsEntry;
use super::reference::{self, FALLBACK_PREFIX, ReferenceAction, ReferenceSwing};
use super::swing::SwingEntry;
use super::{Entry, Library, Resolved, build_mismatch};
use crate::runtime::Result;
use nivra_core::book::{SessionSlot, SleeveId};
use serde_json::Value;

/// What runs and on what authority.
#[derive(Clone, Debug)]
pub(crate) enum Running {
    Accepted {
        entry: Box<Entry>,
        report: Value,
    },
    /// An accepted options version.
    OptionsAccepted(Box<OptionsEntry>),
    /// An accepted `archive_bars_luau_v1` CNC swing version.
    SwingAccepted(Box<SwingEntry>),
    /// A shipped `archive_bars_luau_v1` daily CNC swing fallback.
    SwingFallback(ReferenceSwing),
    Fallback(ReferenceAction),
}

impl Running {
    /// The id strategy actions, fills and refusals carry.
    pub(crate) fn run_id(&self) -> String {
        match self {
            Self::Accepted { entry, .. } => entry.strategy_id.clone(),
            Self::OptionsAccepted(entry) => entry.strategy_id.clone(),
            Self::SwingAccepted(entry) => entry.strategy_id.clone(),
            Self::SwingFallback(reference) => reference.run_id(),
            Self::Fallback(reference) => reference.run_id(),
        }
    }
    pub(crate) fn params(&self) -> &Value {
        match self {
            Self::Accepted { entry, .. } => &entry.params,
            Self::OptionsAccepted(entry) => &entry.params,
            Self::SwingAccepted(entry) => &entry.params,
            Self::SwingFallback(reference) => &reference.params,
            Self::Fallback(reference) => &reference.params,
        }
    }
    /// Prospects shown to each call: the accepted replay's, else the default.
    pub(crate) fn top_n(&self) -> Result<usize> {
        match self {
            Self::Accepted { report, .. } => accepted_top_n(report),
            Self::OptionsAccepted(_)
            | Self::SwingAccepted(_)
            | Self::SwingFallback(_)
            | Self::Fallback(_) => Ok(20),
        }
    }
    /// The exact source bytes it runs.
    pub(crate) fn source(&self, library: &Library) -> Result<Vec<u8>> {
        match self {
            Self::Accepted { entry, .. } => library.source(entry),
            Self::OptionsAccepted(entry) => library.source_bytes(&entry.source_sha256),
            Self::SwingAccepted(entry) => library.source_bytes(&entry.source_sha256),
            Self::SwingFallback(reference) => Ok(reference.source.to_vec()),
            Self::Fallback(reference) => Ok(reference.source.to_vec()),
        }
    }
    /// `accepted` for a library version, else `fallback`.
    pub(crate) fn basis(&self) -> &'static str {
        match self {
            Self::Accepted { .. } | Self::OptionsAccepted(_) | Self::SwingAccepted(_) => "accepted",
            Self::SwingFallback(_) | Self::Fallback(_) => "fallback",
        }
    }
}

pub(crate) fn accepted_top_n(report: &Value) -> Result<usize> {
    Ok(report["parameters"]["top_n"]
        .as_u64()
        .map_or(Ok(20), usize::try_from)?)
}

/// What the planner policy says about strategy choice: the configured
/// fallbacks, and the digest of the execution settings (strategy execution,
/// exit policy, risk) that each lane choice is bound to. Research and
/// acceptance edits leave the digest, and so the choice, unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChoicePolicy {
    pub sleeve: SleeveId,
    /// Options session slot this choice applies to (`None` for non-options
    /// sleeves or unslotted lookups).
    pub slot: Option<SessionSlot>,
    pub fallback: Vec<String>,
    pub policy_sha256: String,
}

impl ChoicePolicy {
    pub(crate) fn with_slot(&self, slot: Option<SessionSlot>) -> Self {
        let mut next = self.clone();
        next.slot = slot;
        next
    }
}

impl Default for ChoicePolicy {
    fn default() -> Self {
        Self {
            sleeve: SleeveId::CashIntraday,
            slot: None,
            fallback: Vec::new(),
            policy_sha256: String::new(),
        }
    }
}

pub(crate) struct Choice {
    pub resolved: Resolved,
    pub running: Option<Running>,
    /// Why no accepted version runs: set for a fallback and for nothing.
    pub reason: Option<&'static str>,
}

impl Choice {
    /// Every entry the lane could select on this build with the current review
    /// policy, newest first.
    pub(crate) fn runnable(&self, library: &Library) -> Vec<&Entry> {
        self.resolved
            .eligible()
            .rev()
            .filter(|entry| {
                library
                    .entry_build_mismatch(entry)
                    .is_ok_and(|reason| reason.is_none())
                    && library
                        .entry_review_mismatch(entry)
                        .is_ok_and(|reason| reason.is_none())
            })
            .collect()
    }

    /// Whether the sleeve was told to run nothing: a lane stand-down, or a
    /// chosen or pinned version refused here (not qualified, disabled, its
    /// review changed). No choice made yet, or an unreadable library, is not.
    pub(crate) fn refused(&self) -> bool {
        self.running.is_none()
            && !matches!(
                self.reason,
                None | Some("no_active_strategy" | "strategy_library_unavailable")
            )
    }

    /// An entry the lane could select on this build with the current review policy.
    pub(crate) fn eligible_id(&self, library: &Library) -> Option<&str> {
        match &self.running {
            Some(Running::Accepted { entry, .. }) => return Some(&entry.strategy_id),
            Some(Running::OptionsAccepted(entry)) => return Some(&entry.strategy_id),
            Some(Running::SwingAccepted(entry)) => return Some(&entry.strategy_id),
            _ => {}
        }
        self.runnable(library)
            .first()
            .map(|entry| entry.strategy_id.as_str())
    }
}

/// A run id names a fallback reference.
pub(crate) fn is_fallback(run_id: &str) -> bool {
    run_id.starts_with(FALLBACK_PREFIX)
}

pub(crate) use nivra_core::decision::is_strategy_run;

pub(crate) fn choose(library: &Library, policy: &ChoicePolicy) -> Result<Choice> {
    let fallback = &policy.fallback;
    let resolved = library.resolve_for(policy)?;
    let lane_choice = resolved
        .lane_selection
        .as_ref()
        .map(|s| s.strategy_id.as_deref());
    let preferred = lane_choice
        .flatten()
        .and_then(|id| id.strip_prefix(FALLBACK_PREFIX))
        .filter(|name| fallback.iter().any(|f| f == name));
    if policy.sleeve == SleeveId::Options {
        let stood_down = lane_choice == Some(None);
        let mut blocked = None;
        if let Some(id) = lane_choice.flatten().filter(|id| !is_fallback(id)) {
            match library.runnable_options(id, policy.slot) {
                Ok(Ok(entry)) => {
                    return Ok(Choice {
                        resolved,
                        running: Some(Running::OptionsAccepted(Box::new(entry))),
                        reason: None,
                    });
                }
                Ok(Err(reason)) => blocked = Some(reason),
                // An unreadable options entry never stops the references.
                Err(_) => blocked = Some("strategy_library_unavailable"),
            }
        }
        let running = if stood_down {
            None
        } else {
            let reviewed = |name: &str| reference::action(name).filter(|r| r.is_reviewed());
            preferred
                .and_then(reviewed)
                .or_else(|| {
                    let candidates: Vec<_> = fallback
                        .iter()
                        .filter_map(|name| reviewed(name.as_str()))
                        .collect();
                    if let Some(slot) = policy.slot {
                        candidates
                            .iter()
                            .find(|r| r.slot_dedicated(slot))
                            .or_else(|| candidates.iter().find(|r| r.slot_overlaps(slot)))
                            .or_else(|| candidates.first())
                            .cloned()
                    } else {
                        candidates.into_iter().next()
                    }
                })
                .map(Running::Fallback)
        };
        return Ok(Choice {
            resolved,
            running,
            reason: Some(if stood_down {
                "strategy_lane_stood_down"
            } else {
                blocked.unwrap_or("no_active_strategy")
            }),
        });
    }
    if policy.sleeve == SleeveId::CashSwing {
        // The owner's pin runs its version whatever its rung.
        let pin = super::pinned(&library.controls()?, SleeveId::CashSwing);
        if let Some(id) = &pin {
            let (running, reason) = match library.swing_by_id(id) {
                Ok(Ok(entry)) => (Some(Running::SwingAccepted(Box::new(entry))), None),
                Ok(Err(reason)) => (None, Some(reason)),
                Err(_) => (None, Some("strategy_library_unavailable")),
            };
            return Ok(Choice {
                resolved: Resolved {
                    pinned: pin,
                    ..resolved
                },
                running,
                reason,
            });
        }
        let stood_down = lane_choice == Some(None);
        if !stood_down && let Some(id) = lane_choice.flatten().filter(|id| !is_fallback(id)) {
            match library.runnable_swing(id) {
                Ok(Ok(entry)) => {
                    return Ok(Choice {
                        resolved,
                        running: Some(Running::SwingAccepted(Box::new(entry))),
                        reason: None,
                    });
                }
                Ok(Err(reason)) => {
                    return Ok(Choice {
                        resolved,
                        running: None,
                        reason: Some(reason),
                    });
                }
                Err(_) => {
                    return Ok(Choice {
                        resolved,
                        running: None,
                        reason: Some("strategy_library_unavailable"),
                    });
                }
            }
        }
        let running = if stood_down {
            None
        } else {
            preferred
                .into_iter()
                .chain(fallback.iter().map(String::as_str))
                .filter_map(reference::swing)
                .find(|reference| reference.is_reviewed())
                .map(Running::SwingFallback)
        };
        return Ok(Choice {
            resolved,
            running,
            reason: Some(if stood_down {
                "strategy_lane_stood_down"
            } else {
                "no_active_strategy"
            }),
        });
    }
    let reason = match resolved.active.as_deref() {
        Some(id) => {
            let entry = resolved
                .entries
                .iter()
                .find(|e| e.strategy_id == id)
                .ok_or("strategy_not_found")?
                .clone();
            let report = library.report(&entry)?;
            let mismatch = build_mismatch(&report).or(library.entry_review_mismatch(&entry)?);
            match mismatch {
                None => {
                    return Ok(Choice {
                        resolved,
                        running: Some(Running::Accepted {
                            entry: Box::new(entry),
                            report,
                        }),
                        reason: None,
                    });
                }
                Some(reason) if resolved.pinned.as_deref() == Some(id) => {
                    return Ok(Choice {
                        resolved,
                        running: None,
                        reason: Some(reason),
                    });
                }
                Some(reason) => reason,
            }
        }
        None if resolved.pinned.is_none() && lane_choice == Some(None) => {
            return Ok(Choice {
                resolved,
                running: None,
                reason: Some("strategy_lane_stood_down"),
            });
        }
        None => "no_active_strategy",
    };
    let running = preferred
        .or(fallback.first().map(String::as_str))
        .and_then(reference::action)
        .filter(|reference| reference.is_reviewed())
        .map(Running::Fallback);
    Ok(Choice {
        resolved,
        running,
        reason: Some(reason),
    })
}
