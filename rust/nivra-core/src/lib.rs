//! Offline deterministic contracts. No network, credentials or trading authority.

pub mod feature_store;
pub mod finance;
pub mod futures;
pub mod historical;
pub mod instruments;
pub mod intraday;
pub mod market;
pub mod native;
pub mod prefilter;
pub mod quant;
pub mod regime;
pub mod release;
pub mod time;

pub mod book_phase;

pub mod corporate;

pub mod decision;

pub mod execution;

pub mod discovery;

pub mod redecision;
pub mod replay;
pub mod rules;

pub mod risk;

pub mod daily_research;

pub mod selection;
pub mod sleeve;
pub mod strategy;
pub mod strategy_metadata;

pub mod autoresearch;
