//! Read-only status projection for the dashboard and CLI.
use super::{FinalistPromotion, brief::experiment_fact, finalist_promotion};
use crate::runtime::autoresearch::{
    AutoresearchSettings, cli, close_delay_wait, enabled, funnel, jobs, open, research_root,
};
use crate::runtime::file_stamp::{Cached, FileStamp};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::autoresearch::Stage;
use nivra_core::time::ist_date;
use nivra_store::research_memory::{Holdout, Store};
use serde_json::{Value, json};

/// Where a campaign's bar incumbents wait on their way to paper: no finalist
/// confirmed yet or its confirmation rejected (`qualification`), a finalist in
/// its holdout (`holdout`), or a confirmed finalist that still needs a
/// quote-replay translation (`quote_replay`). `None` without bar incumbents,
/// once a quote-replay incumbent is kept, or once a confirmed daily swing
/// finalist is registered in `swing-entries/`.
fn promotion_blocker(
    c: &Config,
    store: &Store,
    campaign_id: i64,
    holdout: Option<&Holdout>,
) -> Result<Option<&'static str>> {
    let mut bars = false;
    for cell in store.cells(campaign_id)? {
        match store
            .experiment(cell.incumbent_experiment_id)?
            .map(|e| e.stage)
        {
            Some(Stage::QuoteReplay) => return Ok(None),
            Some(Stage::Bars) => bars = true,
            _ => {}
        }
    }
    if !bars {
        return Ok(None);
    }
    Ok(match holdout {
        Some(h) if h.state != "retired" => Some("holdout"),
        Some(h) if h.verdict.as_deref() == Some("keep") => {
            match finalist_promotion(c, store, campaign_id)? {
                Some(FinalistPromotion::SwingRegistered | FinalistPromotion::QuoteTranslated) => {
                    None
                }
                _ => Some("quote_replay"),
            }
        }
        _ => Some("qualification"),
    })
}

/// [`status`] read again only after `research.sqlite` changes, or the date,
/// the calendar facts or the settings it projects do.
#[derive(Default)]
pub(crate) struct StatusReader(Cached<StatusKey, Value>);

type StatusKey = (
    [Option<FileStamp>; 2],
    NaiveDate,
    (bool, bool, NaiveDate),
    Option<i64>,
    AutoresearchSettings,
);

impl StatusReader {
    pub(crate) fn read(&mut self, c: &Config, cfg: &PlannerConfig, now: i64) -> Value {
        let Some(settings) = enabled(cfg) else {
            return json!({"enabled":false});
        };
        let key = (|| {
            let db = FileStamp::sqlite(&research_root(c).ok()?.join("research.sqlite"))?;
            let calendar = cli::calendar(c, now);
            let opens_at = close_delay_wait(c, cfg, calendar.0, now).ok()?;
            Some((db, ist_date(now), calendar, opens_at, settings.clone()))
        })();
        self.0.get(key, || status(c, cfg, now))
    }
}

/// The loop's state for the dashboard: the last step, today's budget left,
/// the campaign allowance and the latest verdict. Read only.
pub(crate) fn status(c: &Config, cfg: &PlannerConfig, now: i64) -> Value {
    let Some(settings) = enabled(cfg) else {
        return json!({"enabled":false});
    };
    let read = || -> Result<Value> {
        let store = open(c)?;
        let state = store.loop_state()?;
        let campaign = store.campaign(&settings.campaign.name)?;
        let spent = store.day_spend(ist_date(now))?;
        let limits = settings.day_limits();
        let (trials, latest, kept) = match &campaign {
            Some(campaign) => (
                Some(store.trials(campaign.id)?),
                store
                    .recent_experiments(campaign.id, 1)?
                    .first()
                    .map(|e| experiment_fact(&store, e))
                    .transpose()?,
                store.cells(campaign.id)?.len(),
            ),
            None => (None, None, 0),
        };
        let report = state
            .as_ref()
            .map(|s| s["report"].clone())
            .unwrap_or(Value::Null);
        let stall = state
            .as_ref()
            .map(|s| s["stall"].clone())
            .unwrap_or(Value::Null);
        let (trading_today, _, last_sealed) = cli::calendar(c, now);
        // The night the loop is waiting for, derived from the calendar rather
        // than the last report, so the next work time survives a restart.
        let opens_at = close_delay_wait(c, cfg, trading_today, now)?;
        let next_work = match opens_at {
            Some(opens_at) => Value::from(opens_at),
            None => report["next_step_ms"].clone(),
        };
        let previous_tape = campaign
            .as_ref()
            .filter(|campaign| {
                jobs::complete_month_end(last_sealed)
                    .is_some_and(|expected_to| campaign.development_to < expected_to)
            })
            .map(|campaign| campaign.development_to);
        let tape_state = previous_tape
            .map(|_| Value::String("using_previous_tape".into()))
            .unwrap_or_else(|| report["tape_state"].clone());
        let tape_session = previous_tape
            .map(|day| Value::String(day.to_string()))
            .unwrap_or_else(|| report["tape_session"].clone());
        let holdout = campaign
            .as_ref()
            .map(|campaign| store.holdout(campaign.id))
            .transpose()?
            .flatten();
        let promotion_blocker = campaign
            .as_ref()
            .map(|campaign| promotion_blocker(c, &store, campaign.id, holdout.as_ref()))
            .transpose()?
            .flatten();
        Ok(json!({
            "enabled":true,
            "state":report["state"],"reason":report["reason"],
            "reason_detail":report["reason_detail"],
            "stall":stall,
            "tape_state":tape_state,"tape_session":tape_session,
            "next_step_ms":report["next_step_ms"],
            "next_work_ms":next_work,
            "close_delay_minutes":settings.delay_after_close_minutes,
            "last_step_ms":state.as_ref().map(|s| s["at_ms"].clone()),
            "budget":{
                "variants_left":limits.variants.saturating_sub(spent.variants),
                "turns_left":limits.turns.saturating_sub(spent.turns),
                "calls_left":limits.calls.saturating_sub(spent.calls),
                "usd_left":(limits.usd_micros - spent.usd_micros).max(0) as f64 / 1_000_000.0,
                "variants":limits.variants,"turns":limits.turns,"calls":limits.calls,
                "usd":settings.day.usd,
            },
            "campaign":campaign.as_ref().map(|campaign| json!({"name":campaign.name,
                "trials_used":trials,"trial_cap":campaign.trial_cap,
                "development_from":campaign.development_from,"development_to":campaign.development_to})),
            "holdout":holdout.map(|h| json!({"finalist":h.finalist,"state":h.state,
                "from":h.from,"to":h.to,"verdict":h.verdict,"evidence":h.evidence})),
            "latest":latest,
            "incumbents":kept,
            "promotion_blocker":promotion_blocker,
            "plan_model":settings.plan.as_ref().map(|plan| &plan.model),
            "funnel":funnel::view(&store, last_sealed)?,
        }))
    };
    read().unwrap_or_else(|error| {
        json!({"enabled":true,"state":"unavailable",
            "reason":crate::runtime::harness::failure_reason(error.as_ref())})
    })
}
