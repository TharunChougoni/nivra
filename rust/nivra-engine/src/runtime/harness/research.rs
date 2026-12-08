//! Trusted registrations only. The model selects aliases, never code or host paths.
use super::*;
use crate::lock::AdvisoryLock;
use nivra_research::{
    bubblewrap,
    worker::{self, Outcome, RegisteredRun, ResourceLimits},
};
use nivra_store::research_jobs as jobs;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;

mod backtest;
mod runtime;
mod settings;
mod tasks;
pub(crate) use backtest::*;
pub(crate) use runtime::*;
pub(crate) use settings::*;
pub use settings::{ResearchSettings, validate_files};
pub(crate) use tasks::*;

#[cfg(test)]
mod tests;
