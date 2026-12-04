//! Bounded script execution through the embedded Luau VM.
//! Never starts sessions or selects a runtime strategy.
pub mod hardening;
pub mod library;
pub mod luau;
pub mod selector;
pub mod stream;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScorerSandboxConfig {
    pub cpu_seconds: u64,
    pub memory_mb: u64,
    pub wall_ms: u64,
    pub max_output_bytes: usize,
    pub max_keys: usize,
    pub max_processes: u64,
    pub max_open_files: u64,
    /// Explicit opt-in network flag. Default off and serialized only when
    /// enabled so configuration bytes and policy hashes stay unchanged.
    /// Embedded Luau workers never open sockets or touch the network.
    #[serde(default, skip_serializing_if = "is_false")]
    pub network: bool,
}
/// The containment limits for any payload: rankers and action strategies alike.
pub type SandboxConfig = ScorerSandboxConfig;

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for ScorerSandboxConfig {
    fn default() -> Self {
        Self {
            cpu_seconds: 1,
            memory_mb: 128,
            wall_ms: 2000,
            max_output_bytes: 65536,
            max_keys: 4096,
            max_processes: 64,
            max_open_files: 32,
            network: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Config,
    Input,
    Setup,
    Unavailable,
    Exit,
    WallTimeout,
    OutputLimit,
    OutputInvalid,
}

impl ScorerSandboxConfig {
    pub fn validate(&self) -> Result<(), Failure> {
        if !(1..=30).contains(&self.cpu_seconds)
            || !(32..=2048).contains(&self.memory_mb)
            || !(1..=30000).contains(&self.wall_ms)
            || !(1..=262144).contains(&self.max_output_bytes)
            || !(1..=4096).contains(&self.max_keys)
            || !(8..=256).contains(&self.max_processes)
            || !(16..=128).contains(&self.max_open_files)
        {
            return Err(Failure::Config);
        }
        Ok(())
    }
}

pub type Scores = BTreeMap<String, f64>;
pub type Features = BTreeMap<String, serde_json::Value>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_config_validates_bounds_and_rejects_removed_fields() {
        let default = SandboxConfig::default();
        default.validate().unwrap();
        let serialized = serde_json::to_value(&default).unwrap();
        assert!(serialized.get("network").is_none());
        assert!(serialized.get("python_path").is_none());
        assert!(serialized.get("bwrap_path").is_none());
        assert!(serialized.get("env_dir").is_none());
        assert!(serialized.get("env_sha256").is_none());

        let enabled: SandboxConfig =
            serde_json::from_value(serde_json::json!({"network": true})).unwrap();
        assert!(enabled.network);
        enabled.validate().unwrap();

        for invalid in [
            SandboxConfig {
                cpu_seconds: 0,
                ..default.clone()
            },
            SandboxConfig {
                memory_mb: 0,
                ..default.clone()
            },
            SandboxConfig {
                wall_ms: 0,
                ..default.clone()
            },
            SandboxConfig {
                max_output_bytes: 0,
                ..default.clone()
            },
            SandboxConfig {
                max_keys: 0,
                ..default.clone()
            },
            SandboxConfig {
                max_processes: 0,
                ..default.clone()
            },
            SandboxConfig {
                max_open_files: 0,
                ..default.clone()
            },
        ] {
            assert_eq!(invalid.validate(), Err(Failure::Config));
        }

        for removed in [
            serde_json::json!({"python_path": "/usr/bin/python3"}),
            serde_json::json!({"bwrap_path": "/usr/bin/bwrap"}),
            serde_json::json!({"env_dir": "/opt/nivra/research-env"}),
            serde_json::json!({"env_sha256": "a".repeat(64)}),
        ] {
            assert!(serde_json::from_value::<SandboxConfig>(removed).is_err());
        }
    }
}
