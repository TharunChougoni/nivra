use super::{
    PinnedRuleConfig, SessionPolicy, SessionReplayEngine, SessionReplayReport, feed_archive_session,
};
use crate::option_replay::Result;
use chrono::NaiveDate;
use nivra_core::time::ist_midnight_ms;
use nivra_store::market_archive::{
    ArchiveClient,
    options::{OptionTapeBounds, OptionTapeReader, option_watermark},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowHistory {
    pub watermarks: BTreeMap<NaiveDate, i64>,
    pub tape_sha256: String,
    pub rule_sha256: String,
}

pub struct ShadowSession {
    pub date: NaiveDate,
    pub watermark: Option<i64>,
}

/// Recover the virtual books from committed archive references before adding a
/// later session. A retry of the latest date reads its original watermark.
pub fn read_and_shadow(
    mut db: ArchiveClient,
    policy: &SessionPolicy,
    history: Option<&ShadowHistory>,
    next: ShadowSession,
    now: i64,
) -> Result<SessionReplayReport> {
    let rule = PinnedRuleConfig::nifty_weekly_atm_call_v1();
    let mut engine = SessionReplayEngine::new(policy.clone(), rule)?;
    let already_sealed = if let Some(history) = history {
        if engine.rule_sha256 != history.rule_sha256 {
            return Err("option_shadow_policy_changed".into());
        }
        let (&latest, &sealed_watermark) = history
            .watermarks
            .last_key_value()
            .ok_or("option_shadow_history_invalid")?;
        if next.date < latest {
            return Err("option_shadow_sessions_unordered".into());
        }
        if next.date == latest && next.watermark.is_some_and(|id| id != sealed_watermark) {
            return Err("option_shadow_watermark_conflict".into());
        }
        for (&date, &watermark) in &history.watermarks {
            db = read_sealed(&mut engine, db, policy, date, watermark, now)?;
        }
        if engine.tape_sha256() != history.tape_sha256 {
            return Err("option_shadow_tape_changed".into());
        }
        next.date == latest
    } else {
        false
    };
    if !already_sealed {
        let watermark = match next.watermark {
            Some(id) => id,
            None => option_watermark(&mut db, next.date)?,
        };
        read_sealed(&mut engine, db, policy, next.date, watermark, now)?;
    }
    engine.finish()
}

fn read_sealed(
    engine: &mut SessionReplayEngine,
    db: ArchiveClient,
    policy: &SessionPolicy,
    date: NaiveDate,
    watermark: i64,
    now: i64,
) -> Result<ArchiveClient> {
    let close = ist_midnight_ms(date) + i64::from(policy.replay.session_end_minute) * 60_000;
    if now < close {
        return Err("option_shadow_session_open".into());
    }
    if watermark <= 0 {
        return Err("option_shadow_watermark_missing".into());
    }
    let reader = OptionTapeReader::open(db, date, watermark, OptionTapeBounds::default())?;
    if reader.summary().last_at_ms.is_some_and(|last| last > now) {
        return Err("option_shadow_event_time_invalid".into());
    }
    feed_archive_session(engine, reader, true, &|| false)
}
