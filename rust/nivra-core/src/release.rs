use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const MUSL_TARGET: &str = "x86_64-unknown-linux-musl";
pub const MUSL_BINARY_ASSET: &str = "nivra-x86_64-unknown-linux-musl";
pub const MUSL_BINARY_SHA256_ASSET: &str = "nivra-x86_64-unknown-linux-musl.sha256";
pub const MUSL_ANALYSIS_ASSET: &str = "nivra-analysis-x86_64-unknown-linux-musl";
pub const MUSL_ANALYSIS_SHA256_ASSET: &str = "nivra-analysis-x86_64-unknown-linux-musl.sha256";
pub const RELEASE_MANIFEST_ASSET: &str = "release.json";
pub const RELEASE_SIGNATURE_ASSET: &str = "release.json.sig";
pub const RELEASE_SIGNATURE_NAMESPACE: &str = "nivra-release";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub sha256: String,
    pub source_commit: String,
    pub tag: String,
    pub target: String,
    pub assets: BTreeMap<String, String>,
}

/// Installed `release.json` schema supporting pre-signature releases already on disk.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledReleaseManifest {
    pub sha256: String,
    pub source_commit: String,
    pub tag: String,
    pub target: String,
    #[serde(default)]
    pub assets: Option<BTreeMap<String, String>>,
}

pub fn expected_asset_paths() -> [&'static str; 4] {
    [
        MUSL_BINARY_ASSET,
        MUSL_BINARY_SHA256_ASSET,
        MUSL_ANALYSIS_ASSET,
        MUSL_ANALYSIS_SHA256_ASSET,
    ]
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn is_hex_hash(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_safe_asset_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 128
        && !path.starts_with('/')
        && !path.contains('\\')
        && path.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Validate a signed candidate manifest against the expected tag, commit, target, and asset paths.
pub fn validate_release_manifest(
    manifest: &ReleaseManifest,
    expected_tag: &str,
    expected_commit: &str,
) -> Result<(), &'static str> {
    if manifest.tag != expected_tag
        || !is_hex_hash(&manifest.source_commit, 40)
        || manifest.source_commit != expected_commit
        || manifest.target != MUSL_TARGET
        || !is_hex_hash(&manifest.sha256, 64)
    {
        return Err("release_identity_mismatch");
    }
    let expected = expected_asset_paths();
    if manifest.assets.len() != expected.len()
        || !expected
            .iter()
            .all(|path| manifest.assets.contains_key(*path))
        || manifest
            .assets
            .iter()
            .any(|(path, digest)| !is_safe_asset_path(path) || !is_hex_hash(digest, 64))
        || manifest.assets.get(MUSL_BINARY_ASSET) != Some(&manifest.sha256)
    {
        return Err("release_identity_mismatch");
    }
    Ok(())
}
