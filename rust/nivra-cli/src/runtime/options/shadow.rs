use super::super::{Config, Result, market_archive, millis};
use chrono::NaiveDate;
use nivra_research::option_replay::session::{
    SessionPolicy, ShadowHistory, ShadowSession, read_and_shadow,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const ABI: &str = "option_forward_shadow_v1";
const MAX_STATE_BYTES: u64 = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    abi: String,
    policy: SessionPolicy,
    history: ShadowHistory,
}

pub(in crate::runtime) fn run(
    config: &Config,
    state: &Path,
    date: NaiveDate,
    watermark: Option<i64>,
) -> Result<()> {
    let parent = state
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(state.with_added_extension("lock"))
        .map_err(|_| "option_shadow_lock_failed")?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| "option_shadow_lock_failed")?;

    let checkpoint = load(state)?;
    let (policy, history) = match checkpoint {
        Some(checkpoint) => (checkpoint.policy, Some(checkpoint.history)),
        None => (market_archive::option_session_policy(config)?, None),
    };
    let report = read_and_shadow(
        market_archive::open(config)?,
        &policy,
        history.as_ref(),
        ShadowSession { date, watermark },
        millis(),
    )?;
    let output = serde_json::to_string(&report)?;
    if history.is_none_or(|prior| prior.watermarks != report.watermarks) {
        let checkpoint = Checkpoint {
            abi: ABI.into(),
            policy,
            history: ShadowHistory {
                watermarks: report.watermarks,
                tape_sha256: report.tape_sha256,
                rule_sha256: report.rule_sha256,
            },
        };
        save(parent, state, &checkpoint).map_err(|_| "option_shadow_checkpoint_write_failed")?;
    }
    println!("{output}");
    Ok(())
}

fn load(path: &Path) -> Result<Option<Checkpoint>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("option_shadow_checkpoint_read_failed".into()),
    };
    let mut body = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| "option_shadow_checkpoint_read_failed")?;
    if body.len() as u64 > MAX_STATE_BYTES {
        return Err("option_shadow_checkpoint_limit".into());
    }
    let checkpoint: Checkpoint =
        serde_json::from_slice(&body).map_err(|_| "option_shadow_checkpoint_invalid")?;
    if checkpoint.abi != ABI {
        return Err("option_shadow_checkpoint_abi_invalid".into());
    }
    Ok(Some(checkpoint))
}

fn save(parent: &Path, state: &Path, checkpoint: &Checkpoint) -> Result<()> {
    let mut serialized = serde_json::to_vec(&checkpoint)?;
    serialized.push(b'\n');
    if serialized.len() as u64 > MAX_STATE_BYTES {
        return Err("option_shadow_checkpoint_limit".into());
    }
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serialized)?;
    file.as_file().sync_all()?;
    file.persist(state)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}
