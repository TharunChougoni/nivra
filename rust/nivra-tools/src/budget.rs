//! Hard ceiling on the number of Rust test functions.
//!
//! A fixed test count is not a quality gate, but unbounded growth makes the
//! local parallel gate slow and encourages duplicate micro-tests. Merge or
//! remove tests before raising this limit; do not raise it to land a test.
//!
//! 583 includes ten tests for diagnostic comparisons and receipt bounds (#77),
//! two for shared cash receipt revalidation (`nivra-core::decision` unit test
//! and three-adapter replay/shadow/controller parity test), two for option
//! protection and NSE_FO fee restoration across no-catalog restarts and
//! carry-over, two for durable cash strategy commits and depth recovery, and
//! two for option eligibility and exit coverage across expiries, plus one
//! each for dated cash terms, option entry bindings, and the futures ledger,
//! five for the bounded full-session option tape reader, deterministic rule
//! replay, and offline `archive option-replay` CLI, six for the per-sleeve
//! selection policy and its records, and one for the reviewer session's
//! reserved-holdout boundary (#98). Three more cover sleeve writer ownership
//! and entry refusal in the cash and option commit paths (#94). Two cover the
//! funded sizing policy at the replay boundary (#95), and one checks archive
//! replay parity after restarting the options shadow (#93). One covers the
//! dashboard selection history, paging and session scope (#87).
//! Four verify the funded sleeve rows against writer assignments and risk (#88).
//! Seven verify derived strategy metadata, eligibility and library upgrades (#91).
//! Three verify the frozen selection policy, walk-forward comparison, and
//! session-boundary/cooldown enforcement across restarts (#92).
//! Two verify futures contract authority, admission gate, controller risk
//! policy, shared-wallet collateral isolation, and continuous series (#96).
//! Two verify canonical three-role mapping, persisted handoffs, brief
//! reconstruction, and expired/stale-generation refusal (#98).
//! One drives the research loop through a model outage and its backoff.
//! Removing the fno and gate lanes lowered the limit by three.
//! Three cover the nearest weekly expiry of a multi-expiry option chain, and the
//! desk lane's options choice in a turn and in the options executor.
//! Nine cover the quant prelude for embedded strategy scripts: exact tick prices,
//! IST time, statistics, option pricing and rolling windows.
//! Eleven cover the embedded Luau VM: limits, the frozen environment, strict
//! input tables, the `nivra` helpers, determinism and the compile check.
//! Six cover Luau bar strategies: the script contract, refused targets, the worker's
//! frames, the hardened worker process, translation probes and exact parity with a
//! recorded Python run.
//! Five more cover Luau action strategies: the script contract, refused actions,
//! limits, the worker's frames, rounding to paise and the `strategy-check` command,
//! after the pickle parity test went with the Python worker.
//! Three more cover Luau rankers (`ranker_luau_v1`): the frozen snapshot contract,
//! output/input/resource enforcement, and the hardened worker frames.
//! Removing the legacy Python/bwrap sandbox launcher and `research_env` lowered
//! the limit by six.
//! Two cover `research_history` (#99): release references and stated share
//! actions failing closed, and an ignored read of loaded releases.
//! Two cover daily price-scale breaks and the NSE corporate-action import (#108).
//! Two cover configurable campaigns (#100): the window, folds and source
//! following the settings, and an ignored ten-year `nse_daily` campaign run.
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const LIMIT: usize = 630;

pub fn check(root: &Path) -> Result<(usize, usize), String> {
    let rust = root.join("rust");
    if !rust.is_dir() {
        return Err("test_budget_rust_directory_missing".into());
    }
    let mut files = Vec::new();
    collect(&rust, &mut files)?;
    files.sort();
    let mut total = 0;
    let mut ignored = 0;
    for file in files {
        let text = fs::read_to_string(&file)
            .map_err(|_| format!("test_budget_unreadable {}", file.display()))?;
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if !(trimmed.starts_with("#[test]") || trimmed.starts_with("#[tokio::test]")) {
                continue;
            }
            total += 1;
            let window = &lines[index.saturating_sub(2)..(index + 3).min(lines.len())];
            if window
                .iter()
                .any(|line| line.trim_start().starts_with("#[ignore"))
            {
                ignored += 1;
            }
        }
    }
    if total > LIMIT {
        return Err(format!(
            "test_budget_exceeded count={total} limit={LIMIT}; merge or remove tests"
        ));
    }
    Ok((total, ignored))
}

fn collect(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|_| format!("test_budget_unreadable {}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|_| "test_budget_entry_unreadable".to_string())?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if ["target", "node_modules", ".git"].contains(&name.as_ref()) {
                continue;
            }
            collect(&path, files)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
    Ok(())
}
