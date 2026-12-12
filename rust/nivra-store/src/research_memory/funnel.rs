//! The research night's funnel: what the loop's turns did between the night
//! opening and the morning, from goal turns to runnable library versions, and
//! the first thing that blocked it.
use super::{Result, Store};
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

/// One counted step of the night. Each maps to its own column, so a new kind
/// is one row here, not a new branch in the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FunnelCount {
    GoalTurn,
    /// A frozen daily or minute bar experiment ran (`backtest`, stage `bars`).
    BarBacktest,
    /// A frozen quote replay experiment ran (`backtest`, stage `quote_replay`).
    QuoteReplayBacktest,
    MinuteBacktest,
    OptionBacktest,
    /// An experiment or an option backtest was graded keep or reject.
    Verdict,
    PassedHoldout,
    /// A new strategy version entered the library.
    Registration,
}

impl FunnelCount {
    fn column(self) -> &'static str {
        match self {
            Self::GoalTurn => "goal_turns",
            Self::BarBacktest => "bar_backtests",
            Self::QuoteReplayBacktest => "quote_replay_backtests",
            Self::MinuteBacktest => "minute_backtests",
            Self::OptionBacktest => "option_backtests",
            Self::PassedHoldout => "passed_holdout",
            Self::Verdict => "verdicts",
            Self::Registration => "registrations",
        }
    }
}

/// Where the research lane stands with one of the planner's idea files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanIdeaStatus {
    Open,
    Promising,
    Exhausted,
    Blocked,
}

impl PlanIdeaStatus {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "open" => Self::Open,
            "promising" => Self::Promising,
            "exhausted" => Self::Exhausted,
            "blocked" => Self::Blocked,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Promising => "promising",
            Self::Exhausted => "exhausted",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NightIdea {
    pub night: NaiveDate,
    /// Workspace-relative, `ideas/<night>/<file>.md`.
    pub path: String,
    pub status: PlanIdeaStatus,
    pub note: String,
    pub experiments: Vec<i64>,
    pub updated_at_ms: i64,
}

/// Runnable library versions per sleeve when the night was last written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Runnable {
    pub cash_intraday: u32,
    pub options: u32,
    pub cash_swing: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FunnelNight {
    pub night: NaiveDate,
    /// The plan step's outcome: `written`, or the code it ended with. `None`
    /// until the night's plan step ran, or when no plan step is configured.
    pub plan_state: Option<String>,
    pub goal_turns: u32,
    pub bar_backtests: u32,
    pub quote_replay_backtests: u32,
    pub minute_backtests: u32,
    pub option_backtests: u32,
    pub passed_holdout: Option<u32>,
    pub verdicts: u32,
    pub registrations: u32,
    pub runnable: Option<Runnable>,
    pub blocking_reason: Option<String>,
    pub blocking_at_ms: Option<i64>,
    pub alerted_at_ms: Option<i64>,
    pub updated_at_ms: i64,
    /// Goal turns in a row, ending with the latest, that ran no backtest.
    pub idle_goal_turns: u32,
}

impl FunnelNight {
    pub fn backtests(&self) -> u32 {
        self.bar_backtests
            + self.quote_replay_backtests
            + self.minute_backtests
            + self.option_backtests
    }

    /// Progress is work that can reach the library: a backtest of any kind or
    /// a registration. Ideas and findings alone are not progress.
    pub fn progressed(&self) -> bool {
        self.backtests() + self.registrations > 0
    }
}

const FUNNEL: &str = "SELECT night,plan_state,goal_turns,bar_backtests,quote_replay_backtests,minute_backtests,option_backtests,verdicts,registrations,runnable_cash_intraday,runnable_options,runnable_cash_swing,blocking_reason,blocking_at_ms,alerted_at_ms,updated_at_ms,passed_holdout,idle_goal_turns FROM research_funnel";

fn funnel_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FunnelNight> {
    let night: String = row.get(0)?;
    let runnable = match (
        row.get::<_, Option<u32>>(9)?,
        row.get::<_, Option<u32>>(10)?,
        row.get::<_, Option<u32>>(11)?,
    ) {
        (Some(cash_intraday), Some(options), Some(cash_swing)) => Some(Runnable {
            cash_intraday,
            options,
            cash_swing,
        }),
        _ => None,
    };
    Ok(FunnelNight {
        night: NaiveDate::parse_from_str(&night, "%Y-%m-%d").map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
        })?,
        plan_state: row.get(1)?,
        goal_turns: row.get(2)?,
        bar_backtests: row.get(3)?,
        quote_replay_backtests: row.get(4)?,
        minute_backtests: row.get(5)?,
        option_backtests: row.get(6)?,
        verdicts: row.get(7)?,
        registrations: row.get(8)?,
        runnable,
        blocking_reason: row.get(12)?,
        blocking_at_ms: row.get(13)?,
        alerted_at_ms: row.get(14)?,
        updated_at_ms: row.get(15)?,
        passed_holdout: row.get(16)?,
        idle_goal_turns: row.get(17)?,
    })
}

impl Store {
    fn touch_night(&self, night: NaiveDate, now: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO research_funnel(night,updated_at_ms,passed_holdout) VALUES(?1,?2,0)
             ON CONFLICT(night) DO UPDATE SET updated_at_ms=excluded.updated_at_ms",
            params![night.to_string(), now],
        )?;
        Ok(())
    }

    /// Count one step of `night`.
    pub fn funnel_count(&self, night: NaiveDate, count: FunnelCount, now: i64) -> Result<()> {
        self.touch_night(night, now)?;
        self.db.execute(
            &format!(
                "UPDATE research_funnel SET {column}=coalesce({column},0)+1 WHERE night=?1",
                column = count.column()
            ),
            [night.to_string()],
        )?;
        Ok(())
    }

    /// Keep the night's first blocking reason; a later one is ignored.
    pub fn funnel_block(&self, night: NaiveDate, reason: &str, now: i64) -> Result<()> {
        self.touch_night(night, now)?;
        self.db.execute(
            "UPDATE research_funnel SET blocking_reason=?2,blocking_at_ms=?3
             WHERE night=?1 AND blocking_reason IS NULL",
            params![night.to_string(), reason, now],
        )?;
        Ok(())
    }

    /// Record how the night's one plan step ended.
    pub fn funnel_plan(&self, night: NaiveDate, state: &str, now: i64) -> Result<()> {
        self.touch_night(night, now)?;
        self.db.execute(
            "UPDATE research_funnel SET plan_state=?2 WHERE night=?1",
            params![night.to_string(), state],
        )?;
        Ok(())
    }

    pub fn funnel_runnable(&self, night: NaiveDate, runnable: Runnable, now: i64) -> Result<()> {
        self.touch_night(night, now)?;
        self.db.execute(
            "UPDATE research_funnel SET runnable_cash_intraday=?2,runnable_options=?3,runnable_cash_swing=?4
             WHERE night=?1",
            params![
                night.to_string(),
                runnable.cash_intraday,
                runnable.options,
                runnable.cash_swing
            ],
        )?;
        Ok(())
    }

    /// Mark the night's no-progress alert queued; `false` when it already was.
    pub fn funnel_alerted(&self, night: NaiveDate, now: i64) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE research_funnel SET alerted_at_ms=?2 WHERE night=?1 AND alerted_at_ms IS NULL",
            params![night.to_string(), now],
        )? == 1)
    }

    /// Record how a goal turn ended: one that ran a backtest resets the idle
    /// count, one that ran none extends it.
    pub fn funnel_goal_turn_idle(&self, night: NaiveDate, idle: bool, now: i64) -> Result<()> {
        self.touch_night(night, now)?;
        self.db.execute(
            if idle {
                "UPDATE research_funnel SET idle_goal_turns=idle_goal_turns+1 WHERE night=?1"
            } else {
                "UPDATE research_funnel SET idle_goal_turns=0 WHERE night=?1"
            },
            [night.to_string()],
        )?;
        Ok(())
    }

    /// Set the research lane's status for one of the night's idea files.
    pub fn set_night_idea(&self, idea: &NightIdea) -> Result<()> {
        let experiments = serde_json::to_string(&idea.experiments)
            .map_err(|_| super::Error("research_idea_invalid"))?;
        self.db.execute(
            "INSERT INTO night_idea(night,path,status,note,experiments,updated_at_ms) VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(night,path) DO UPDATE SET status=excluded.status,note=excluded.note,
               experiments=excluded.experiments,updated_at_ms=excluded.updated_at_ms",
            params![
                idea.night.to_string(),
                idea.path,
                idea.status.as_str(),
                idea.note,
                experiments,
                idea.updated_at_ms
            ],
        )?;
        Ok(())
    }

    /// The night's reported idea files, by path.
    pub fn night_ideas(&self, night: NaiveDate) -> Result<Vec<NightIdea>> {
        let mut statement = self.db.prepare(
            "SELECT path,status,note,experiments,updated_at_ms FROM night_idea WHERE night=?1 ORDER BY path",
        )?;
        let rows = statement
            .query_map([night.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(path, status, note, experiments, updated_at_ms)| {
                Ok(NightIdea {
                    night,
                    path,
                    status: PlanIdeaStatus::parse(&status)
                        .ok_or(super::Error("research_idea_invalid"))?,
                    note,
                    experiments: serde_json::from_str(&experiments)
                        .map_err(|_| super::Error("research_idea_invalid"))?,
                    updated_at_ms,
                })
            })
            .collect()
    }

    pub fn funnel(&self, night: NaiveDate) -> Result<Option<FunnelNight>> {
        Ok(self
            .db
            .query_row(
                &format!("{FUNNEL} WHERE night=?1"),
                [night.to_string()],
                funnel_row,
            )
            .optional()?)
    }

    /// The latest nights before `night`, newest first.
    pub fn funnel_before(&self, night: NaiveDate, limit: usize) -> Result<Vec<FunnelNight>> {
        let mut statement = self.db.prepare(&format!(
            "{FUNNEL} WHERE night<?1 ORDER BY night DESC LIMIT ?2"
        ))?;
        Ok(statement
            .query_map(params![night.to_string(), limit as i64], funnel_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
}
