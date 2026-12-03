//! One lineage read: how the newest ideas became the strategies that run.
//! Campaigns come with their trial use and holdout **metadata** only — the
//! sealed report never leaves the store. Experiments come with their attempts
//! and the digests that pin the frozen source, params, tape manifest and
//! evaluator; promotions name the registrations, shadow windows the forward
//! evidence, cells the selections.
use super::*;
use chrono::NaiveDate;
use nivra_core::autoresearch::{Regime, Stage};
use serde::Serialize;
use serde_json::Value;

/// Newest campaigns one lineage read returns.
const MAX_CAMPAIGNS: usize = 10;
/// Ideas one lineage read follows, matching the record's history page.
const MAX_IDEAS: usize = 30;
/// Experiments per idea, attempts per experiment, windows, sessions per window.
const EXPERIMENTS_PER_IDEA: usize = 4;
const ATTEMPTS_PER_EXPERIMENT: usize = 3;
const MAX_SHADOW_WINDOWS: usize = 10;
const SESSIONS_PER_WINDOW: usize = 30;

/// A campaign's reserved or graded holdout, as metadata only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HoldoutMetadata {
    pub finalist: i64,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub state: String,
    pub verdict: Option<String>,
}

/// One campaign: its window, its trial use and its holdout metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CampaignLineage {
    pub id: i64,
    pub name: String,
    pub segment: String,
    pub status: String,
    pub development_from: NaiveDate,
    pub development_to: NaiveDate,
    pub selection_from: NaiveDate,
    pub trial_cap: u32,
    pub trials_used: u32,
    pub holdout: Option<HoldoutMetadata>,
}

/// How one attempt of an experiment stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttemptSummary {
    pub attempt_no: u32,
    pub state: String,
    pub failure: Option<String>,
}

/// One experiment's lineage: its graded state, the digests that pin the frozen
/// source, params, tape manifest and evaluator, and its attempts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExperimentLineage {
    pub id: i64,
    pub idea_id: i64,
    pub parent_id: Option<i64>,
    pub stage: Stage,
    pub ordinal: u32,
    pub status: String,
    pub verdict: Option<String>,
    pub reason: Option<String>,
    pub interpreted: bool,
    pub source_sha256: String,
    pub params_sha256: String,
    pub manifest_sha256: String,
    pub evaluator_sha256: String,
    pub attempts: Vec<AttemptSummary>,
}

/// A promotion: the registration an accepted experiment earned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Registration {
    pub experiment_id: i64,
    pub library_id: Option<String>,
    pub state: String,
}

/// A shadow window: the forward evidence one registered strategy is collecting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShadowEntry {
    pub strategy_id: String,
    pub state: String,
    pub reason: Option<String>,
    pub end_ms: i64,
    pub sessions: Vec<NaiveDate>,
}

/// One cell's incumbent: the experiment selection kept for a family and regime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Incumbent {
    pub campaign_id: i64,
    pub segment: String,
    pub family: String,
    pub regime: Regime,
    pub incumbent_experiment_id: i64,
}

/// A bounded lineage read over the whole record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Lineage {
    pub campaigns: Vec<CampaignLineage>,
    pub experiments: Vec<ExperimentLineage>,
    pub registrations: Vec<Registration>,
    pub shadow: Vec<ShadowEntry>,
    pub incumbents: Vec<Incumbent>,
}

/// `?1,?2,…` placeholders for an IN list of `count` bound values.
fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// One `YYYY-MM-DD` column value.
fn parse_date(text: &str) -> Result<NaiveDate> {
    text.parse()
        .map_err(|_| Error("research_store_record_invalid"))
}

impl Store {
    /// The lineage of the newest `ideas`: their campaigns with trial use and
    /// holdout metadata, their experiments with attempts and frozen digests,
    /// the registrations those experiments earned, the shadow windows, and
    /// the incumbent cells. Holdout metadata never carries the report.
    pub fn lineage(&self, ideas: &[i64]) -> Result<Lineage> {
        let ideas: Vec<i64> = ideas.iter().copied().take(MAX_IDEAS).collect();
        let mut lineage = Lineage::default();
        self.campaign_lineage(&mut lineage.campaigns)?;
        let experiments = self.experiment_lineage(&ideas, &mut lineage.experiments)?;
        self.registrations(&experiments, &mut lineage.registrations)?;
        self.shadow_lineage(&mut lineage.shadow)?;
        self.incumbents(&lineage.campaigns, &mut lineage.incumbents)?;
        Ok(lineage)
    }

    /// The newest campaigns with their trial use and holdout metadata.
    fn campaign_lineage(&self, out: &mut Vec<CampaignLineage>) -> Result<()> {
        let mut statement = self.db.prepare(
            "SELECT c.id,c.name,c.segment,c.status,c.development_from,c.development_to,
                    c.selection_from,c.trial_cap,
                    (SELECT count(*) FROM experiment e WHERE e.campaign_id=c.id)
             FROM campaign c ORDER BY c.id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([MAX_CAMPAIGNS as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, u32>(7)?,
                row.get::<_, u32>(8)?,
            ))
        })?;
        for row in rows {
            let (id, name, segment, status, from, to, selection, cap, used) = row?;
            let holdout = self.holdout(id)?.map(|h| HoldoutMetadata {
                finalist: h.finalist,
                from: h.from,
                to: h.to,
                verdict: (h.state == "retired").then_some(h.verdict).flatten(),
                state: h.state,
            });
            out.push(CampaignLineage {
                id,
                name,
                segment,
                status,
                development_from: parse_date(&from)?,
                development_to: parse_date(&to)?,
                selection_from: parse_date(&selection)?,
                trial_cap: cap,
                trials_used: used,
                holdout,
            });
        }
        out.reverse();
        Ok(())
    }

    /// The experiments of `ideas`, newest four per idea, with attempts and the
    /// digests that pin the frozen source, params, tape manifest and evaluator.
    /// Returns the experiment ids the caller can follow to promotions.
    fn experiment_lineage(
        &self,
        ideas: &[i64],
        out: &mut Vec<ExperimentLineage>,
    ) -> Result<Vec<i64>> {
        if ideas.is_empty() {
            return Ok(Vec::new());
        }
        let ids = placeholders(ideas.len());
        let mut statement = self.db.prepare(&format!(
            "SELECT id,idea_id,parent_id,stage,ordinal,status,verdict,reason,interpreted,
                    source_blob,params_blob,manifest_blob,evaluator_digest
             FROM experiment WHERE idea_id IN ({ids}) ORDER BY idea_id, id DESC"
        ))?;
        let rows = statement.query_map(rusqlite::params_from_iter(ideas), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, u32>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
            ))
        })?;
        for row in rows {
            let (
                id,
                idea_id,
                parent_id,
                stage,
                ordinal,
                status,
                verdict,
                reason,
                interpreted,
                source,
                params,
                manifest,
                evaluator,
            ) = row?;
            if out.iter().filter(|e| e.idea_id == idea_id).count() == EXPERIMENTS_PER_IDEA {
                continue;
            }
            out.push(ExperimentLineage {
                id,
                idea_id,
                parent_id,
                stage: Stage::parse(&stage).ok_or(rusqlite::Error::InvalidQuery)?,
                ordinal,
                status,
                verdict,
                reason,
                interpreted,
                source_sha256: source,
                params_sha256: params,
                manifest_sha256: manifest,
                evaluator_sha256: evaluator,
                attempts: self.attempts_of(id)?,
            });
        }
        out.sort_by_key(|e| (std::cmp::Reverse(e.idea_id), std::cmp::Reverse(e.id)));
        Ok(out.iter().map(|e| e.id).collect())
    }

    /// The newest attempts of one experiment, oldest first.
    fn attempts_of(&self, experiment_id: i64) -> rusqlite::Result<Vec<AttemptSummary>> {
        let mut statement = self.db.prepare(
            "SELECT attempt_no,state,failure FROM attempt WHERE experiment_id=?1
             ORDER BY attempt_no DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(
            params![experiment_id, ATTEMPTS_PER_EXPERIMENT as i64],
            |row| {
                Ok(AttemptSummary {
                    attempt_no: row.get(0)?,
                    state: row.get(1)?,
                    failure: row.get(2)?,
                })
            },
        )?;
        let mut attempts: Vec<AttemptSummary> = rows.collect::<rusqlite::Result<_>>()?;
        attempts.reverse();
        Ok(attempts)
    }

    /// The registrations the experiments' promotions recorded.
    fn registrations(&self, experiments: &[i64], out: &mut Vec<Registration>) -> Result<()> {
        if experiments.is_empty() {
            return Ok(());
        }
        let ids = placeholders(experiments.len());
        let mut statement = self.db.prepare(&format!(
            "SELECT candidate_experiment_id,library_id,state FROM promotion
             WHERE candidate_experiment_id IN ({ids}) ORDER BY candidate_experiment_id"
        ))?;
        let rows = statement.query_map(rusqlite::params_from_iter(experiments), |row| {
            Ok(Registration {
                experiment_id: row.get(0)?,
                library_id: row.get(1)?,
                state: row.get(2)?,
            })
        })?;
        *out = rows.collect::<rusqlite::Result<_>>()?;
        Ok(())
    }

    /// The shadow windows with their sessions, newest window first.
    fn shadow_lineage(&self, out: &mut Vec<ShadowEntry>) -> Result<()> {
        let mut statement = self.db.prepare(
            "SELECT id,strategy_id,plan,state,reason FROM strategy_shadow_window
             ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([MAX_SHADOW_WINDOWS as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, strategy_id, plan, state, reason) = row?;
            let plan: Value =
                serde_json::from_str(&plan).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let mut sessions = self.db.prepare(
                "SELECT session FROM strategy_shadow_session WHERE window_id=?1
                 ORDER BY session DESC LIMIT ?2",
            )?;
            let dates = sessions.query_map(params![id, SESSIONS_PER_WINDOW as i64], |row| {
                row.get::<_, String>(0)
            })?;
            let mut covered: Vec<NaiveDate> = Vec::new();
            for date in dates {
                covered.push(date?.parse().map_err(|_| rusqlite::Error::InvalidQuery)?);
            }
            covered.reverse();
            out.push(ShadowEntry {
                strategy_id,
                state,
                reason,
                end_ms: plan["end_ms"].as_i64().unwrap_or_default(),
                sessions: covered,
            });
        }
        Ok(())
    }

    /// The incumbent cells of the campaigns the read returned.
    fn incumbents(&self, campaigns: &[CampaignLineage], out: &mut Vec<Incumbent>) -> Result<()> {
        let ids: Vec<i64> = campaigns.iter().map(|c| c.id).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let list = placeholders(ids.len());
        let mut statement = self.db.prepare(&format!(
            "SELECT campaign_id,segment,family,regime,incumbent_experiment_id
             FROM cell WHERE campaign_id IN ({list}) ORDER BY campaign_id,family,regime"
        ))?;
        let rows = statement.query_map(rusqlite::params_from_iter(ids), |row| {
            let regime: String = row.get(3)?;
            Ok(Incumbent {
                campaign_id: row.get(0)?,
                segment: row.get(1)?,
                family: row.get(2)?,
                regime: Regime::parse(&regime).ok_or(rusqlite::Error::InvalidQuery)?,
                incumbent_experiment_id: row.get(4)?,
            })
        })?;
        *out = rows.collect::<rusqlite::Result<_>>()?;
        Ok(())
    }
}
