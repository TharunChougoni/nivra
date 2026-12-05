//! `nivra-tools live-sim`: launch the local paper live-bot simulation &
//! latency benchmark inside the sibling `nivra` binary via `exec`.
use std::{os::unix::process::CommandExt, path::PathBuf, process::Command};

pub struct Options {
    pub duration_secs: u64,
    pub rate: usize,
    pub names: usize,
    pub full: usize,
    pub json: Option<PathBuf>,
    pub nivra: Option<PathBuf>,
}

fn resolve_nivra(explicit: Option<&PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.clone());
    }
    let exe = std::env::current_exe().map_err(|_| "live_sim_current_exe_unavailable".to_owned())?;
    let sibling = exe.with_file_name("nivra");
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(format!(
        "live_sim_nivra_binary_missing: expected {} (build with `cargo build --release --workspace --bins --locked` or pass --nivra PATH)",
        sibling.display()
    ))
}

pub fn exec(options: &Options) -> Result<(), String> {
    let nivra = resolve_nivra(options.nivra.as_ref())?;
    let mut cmd = Command::new(&nivra);
    cmd.arg("live-sim")
        .arg("--duration-secs")
        .arg(options.duration_secs.to_string())
        .arg("--rate")
        .arg(options.rate.to_string())
        .arg("--names")
        .arg(options.names.to_string())
        .arg("--full")
        .arg(options.full.to_string());
    if let Some(json) = &options.json {
        cmd.arg("--json").arg(json);
    }
    let err = cmd.exec();
    Err(format!("live_sim_exec_failed {}: {err}", nivra.display()))
}
