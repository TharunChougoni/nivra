use super::records::date;
use super::*;
use chrono::NaiveDate;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holdout {
    pub finalist: i64,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub state: String,
    pub verdict: Option<String>,
    pub evidence: Option<String>,
}

/// One other scored bar experiment on a campaign's manifest, for the
/// deflated Sharpe. `sharpe` is `None` until its report was read once, then
/// the Sharpe that report gave, itself `None` when the report had none.
#[derive(Clone, Debug, PartialEq)]
pub struct BarSharpe {
    pub experiment_id: i64,
    pub report_blob: Option<String>,
    pub sharpe: Option<Option<f64>>,
}

impl Store {
    /// The scored bar experiments of `campaign` on `manifest`, other than
    /// `except`, with the Sharpe each score has cached.
    pub fn bar_sharpes(
        &self,
        campaign: i64,
        manifest: &str,
        except: i64,
    ) -> Result<Vec<BarSharpe>> {
        let mut statement = self.db.prepare(
            "SELECT id, report_blob, json_type(score,'$.sharpe'), json_extract(score,'$.sharpe')
             FROM experiment WHERE campaign_id=?1 AND stage='bars' AND status='scored'
               AND manifest_blob=?2 AND id<>?3 ORDER BY id",
        )?;
        Ok(statement
            .query_map(params![campaign, manifest, except], |r| {
                let cached: Option<String> = r.get(2)?;
                Ok(BarSharpe {
                    experiment_id: r.get(0)?,
                    report_blob: r.get(1)?,
                    sharpe: cached.map(|_| r.get(3)).transpose()?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Cache the Sharpe a scored experiment's report gave, so the next
    /// deflated Sharpe reads it without the report. A non-finite value is
    /// never cached.
    pub fn cache_sharpe(&mut self, experiment: i64, sharpe: Option<f64>) -> Result<()> {
        if sharpe.is_some_and(|sharpe| !sharpe.is_finite()) {
            return Ok(());
        }
        self.db.execute(
            "UPDATE experiment SET score=json_set(score,'$.sharpe',?2)
             WHERE id=?1 AND status='scored' AND score IS NOT NULL",
            params![experiment, sharpe],
        )?;
        Ok(())
    }

    pub fn holdout(&self, campaign: i64) -> Result<Option<Holdout>> {
        Ok(self.db.query_row(
            "SELECT c.finalist_experiment_id,c.holdout_from,c.holdout_to,c.holdout_state,h.verdict,h.report_blob
             FROM campaign c LEFT JOIN holdout_report h ON h.campaign_id=c.id
             WHERE c.id=?1 AND c.finalist_experiment_id IS NOT NULL",
            [campaign],
            |r| Ok(Holdout { finalist: r.get(0)?, from: date(r.get(1)?)?,
                to: date(r.get(2)?)?, state: r.get(3)?, verdict: r.get(4)?, evidence: r.get(5)? }),
        ).optional()?)
    }

    pub fn freeze_finalist(
        &mut self,
        campaign: i64,
        finalist: i64,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<bool> {
        if from > to {
            return Err(Error("research_holdout_window_invalid"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE campaign SET finalist_experiment_id=?2,holdout_from=?3,holdout_to=?4,holdout_state='reserved'
             WHERE id=?1 AND holdout_state='unopened' AND EXISTS (
                 SELECT 1 FROM experiment e WHERE e.id=?2 AND e.campaign_id=?1
                   AND e.stage='bars' AND e.status='scored' AND e.verdict='keep'
             ) AND NOT EXISTS (
                 SELECT 1 FROM campaign other WHERE other.segment=campaign.segment
                   AND other.holdout_from IS NOT NULL
                   AND other.holdout_from > other.development_to
                   AND other.holdout_from<=?4 AND other.holdout_to>=?3
             )",
            params![campaign, finalist, from.to_string(), to.to_string()],
        )? == 1;
        tx.commit()?;
        Ok(changed)
    }

    /// Commit the one-shot read before accessing any underlying bars. If a
    /// process dies after this point, a new process cannot open it again.
    pub fn open_holdout_once(&mut self, campaign: i64) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE campaign SET holdout_state='opened' WHERE id=?1 AND holdout_state='reserved'",
            [campaign],
        )? == 1)
    }

    pub fn finish_holdout(
        &mut self,
        campaign: i64,
        verdict: &str,
        report: Option<&str>,
    ) -> Result<bool> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE campaign SET holdout_state='retired' WHERE id=?1 AND holdout_state='opened'",
            [campaign],
        )? != 1
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO holdout_report(campaign_id,verdict,report_blob) VALUES(?1,?2,?3)",
            params![campaign, verdict, report],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn accepted_quote_child(
        &self,
        source: &str,
        params_sha: &str,
    ) -> Result<Option<Experiment>> {
        Ok(self.db.query_row(&format!(
            "{EXPERIMENT} WHERE stage='quote_replay' AND status='scored' AND verdict='keep'
             AND parent_id IN (SELECT id FROM experiment WHERE stage='bars' AND source_blob=?1 AND params_blob=?2)
             ORDER BY id DESC LIMIT 1"),
            params![source, params_sha], experiment_row).optional()?)
    }

    pub fn freeze_quote_draft(
        &mut self,
        idea: i64,
        source: &str,
        params_sha: &str,
        now: i64,
    ) -> Result<Option<i64>> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO quote_draft(idea_id,source_blob,params_blob,frozen_at_ms) VALUES(?1,?2,?3,?4)",
            params![idea, source, params_sha, now],
        )?;
        let frozen = tx.query_row(
            "SELECT frozen_at_ms FROM quote_draft WHERE idea_id=?1 AND source_blob=?2 AND params_blob=?3",
            params![idea, source, params_sha],
            |r| r.get(0),
        ).optional()?;
        tx.commit()?;
        Ok(frozen)
    }

    pub fn replay_exposed(&self, from: NaiveDate, to: NaiveDate) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM replay_exposure WHERE from_day<=?2 AND to_day>=?1)",
            params![from.to_string(), to.to_string()],
            |r| r.get(0),
        )?)
    }

    pub fn record_replay_exposure(&mut self, from: NaiveDate, to: NaiveDate) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO replay_exposure(from_day,to_day) VALUES(?1,?2)",
            params![from.to_string(), to.to_string()],
        )?;
        Ok(())
    }

    /// Every reserved future confirmation window, whichever campaign segment
    /// owns it. `selection_window` confirmations (`holdout_from <= development_to`)
    /// re-check already-seen dates and never seal them as unseen holdouts.
    /// A diagnostic reads sealed dates as closed: it checks dates, not
    /// strategies, so a second caller cannot reach one either.
    pub fn holdout_windows(&self) -> Result<Vec<(NaiveDate, NaiveDate)>> {
        self.db
            .prepare(
                "SELECT holdout_from, holdout_to FROM campaign
                 WHERE holdout_from IS NOT NULL AND holdout_from > development_to",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .map(|row| {
                let (from, to) = row?;
                let (from, to) = (date(from)?, date(to)?);
                if from > to {
                    return Err(Error("research_holdout_window_invalid"));
                }
                Ok((from, to))
            })
            .collect()
    }

    /// Ordinary research can read older dates and already-seen selection
    /// windows, but reserved future confirmation inputs (`holdout_from >
    /// development_to`) remain sealed (including across campaign aliases).
    pub fn holdout_overlaps(&self, from: NaiveDate, to: NaiveDate) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM campaign
                 WHERE holdout_from IS NOT NULL
                   AND holdout_from > development_to
                   AND holdout_from<=?2 AND holdout_to>=?1
             )",
            params![from.to_string(), to.to_string()],
            |r| r.get(0),
        )?)
    }
}
