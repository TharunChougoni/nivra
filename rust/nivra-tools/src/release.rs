//! Off-host artifact assembly, offline signing, and signature verification.
use crate::{digest, safe_file};
use nivra_cli::release_signature::{sign_manifest_file, verify_manifest_signature};
use nivra_core::{
    hash::sha256_hex,
    release::{
        MUSL_ANALYSIS_ASSET, MUSL_ANALYSIS_SHA256_ASSET, MUSL_BINARY_ASSET,
        MUSL_BINARY_SHA256_ASSET, MUSL_TARGET, RELEASE_MANIFEST_ASSET, RELEASE_SIGNATURE_ASSET,
        ReleaseManifest, validate_release_manifest,
    },
};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn git(root: &Path, args: &[&str]) -> Result<String, &'static str> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|_| "release_git_unavailable")?;
    if !out.status.success() {
        return Err("release_git_invalid");
    }
    Ok(String::from_utf8(out.stdout)
        .map_err(|_| "release_git_invalid")?
        .trim()
        .into())
}

fn verify_local_assets(directory: &Path, manifest: &ReleaseManifest) -> Result<(), &'static str> {
    for (asset_path, expected_hash) in &manifest.assets {
        let path = directory.join(asset_path);
        let bytes = fs::read(&path).map_err(|_| "release_asset_missing")?;
        if sha256_hex(&bytes) != *expected_hash {
            return Err("release_checksum_mismatch");
        }
    }
    let bin_sum =
        fs::read(directory.join(MUSL_BINARY_SHA256_ASSET)).map_err(|_| "release_asset_missing")?;
    if bin_sum != format!("{}  {MUSL_BINARY_ASSET}\n", manifest.sha256).as_bytes() {
        return Err("release_checksum_mismatch");
    }
    let analysis_sha = manifest
        .assets
        .get(MUSL_ANALYSIS_ASSET)
        .ok_or("release_identity_mismatch")?;
    let ana_sum = fs::read(directory.join(MUSL_ANALYSIS_SHA256_ASSET))
        .map_err(|_| "release_asset_missing")?;
    if ana_sum != format!("{analysis_sha}  {MUSL_ANALYSIS_ASSET}\n").as_bytes() {
        return Err("release_checksum_mismatch");
    }
    Ok(())
}

pub fn assemble(
    root: &Path,
    tag: &str,
    binary: &Path,
    analysis: &Path,
    output: &Path,
) -> Result<(), &'static str> {
    if tag != format!("v{}", env!("CARGO_PKG_VERSION")) {
        return Err("release_version_mismatch");
    }
    if git(root, &["cat-file", "-t", &format!("refs/tags/{tag}")])? != "tag" {
        return Err("annotated_tag_required");
    }
    let revision = git(root, &["rev-parse", "HEAD"])?;
    if git(root, &["rev-parse", &format!("refs/tags/{tag}^{{}}")])? != revision {
        return Err("release_commit_mismatch");
    }
    if !git(root, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        return Err("release_source_dirty");
    }
    let changelog = safe_file(root, "CHANGELOG.md")?;
    if !String::from_utf8_lossy(&changelog).lines().any(|s| {
        s.split_whitespace().take(2).collect::<Vec<_>>() == vec!["##", env!("CARGO_PKG_VERSION")]
    }) {
        return Err("release_changelog_mismatch");
    }
    let binary_bytes = fs::read(binary).map_err(|_| "release_binary_unreadable")?;
    if binary_bytes.len() > 64 * 1024 * 1024 || !static_elf(&binary_bytes) {
        return Err("static_musl_artifact_required");
    }
    let analysis_bytes = fs::read(analysis).map_err(|_| "release_binary_unreadable")?;
    if analysis_bytes.len() > 64 * 1024 * 1024 || !static_elf(&analysis_bytes) {
        return Err("static_musl_artifact_required");
    }

    fs::create_dir(output).map_err(|_| "immutable_release_output_required")?;
    let bin_sha = digest(&binary_bytes);
    let bin_sha_file = format!("{bin_sha}  {MUSL_BINARY_ASSET}\n");
    let analysis_sha = digest(&analysis_bytes);
    let analysis_sha_file = format!("{analysis_sha}  {MUSL_ANALYSIS_ASSET}\n");

    for (name, bytes, exec) in [
        (MUSL_BINARY_ASSET, binary_bytes.as_slice(), true),
        (MUSL_BINARY_SHA256_ASSET, bin_sha_file.as_bytes(), false),
        (MUSL_ANALYSIS_ASSET, analysis_bytes.as_slice(), true),
        (
            MUSL_ANALYSIS_SHA256_ASSET,
            analysis_sha_file.as_bytes(),
            false,
        ),
    ] {
        let dest = output.join(name);
        fs::write(&dest, bytes).map_err(|_| "release_write_failed")?;
        if exec {
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))
                .map_err(|_| "release_write_failed")?;
        }
    }

    let mut assets = BTreeMap::new();
    assets.insert(MUSL_BINARY_ASSET.to_owned(), bin_sha.clone());
    assets.insert(
        MUSL_BINARY_SHA256_ASSET.to_owned(),
        digest(bin_sha_file.as_bytes()),
    );
    assets.insert(MUSL_ANALYSIS_ASSET.to_owned(), analysis_sha);
    assets.insert(
        MUSL_ANALYSIS_SHA256_ASSET.to_owned(),
        digest(analysis_sha_file.as_bytes()),
    );

    let manifest = ReleaseManifest {
        sha256: bin_sha,
        source_commit: revision,
        tag: tag.to_owned(),
        target: MUSL_TARGET.to_owned(),
        assets,
    };
    let manifest = serde_json::to_vec_pretty(&manifest).map_err(|_| "release_manifest_failed")?;
    fs::write(output.join(RELEASE_MANIFEST_ASSET), manifest).map_err(|_| "release_write_failed")?;
    Ok(())
}

/// Sign `release.json` in `directory` using an offline key after verifying local assets.
pub fn sign_directory(directory: &Path, key: &Path, interactive: bool) -> Result<(), &'static str> {
    let manifest_path = directory.join(RELEASE_MANIFEST_ASSET);
    let sig_path = directory.join(RELEASE_SIGNATURE_ASSET);
    if sig_path.symlink_metadata().is_ok() {
        return Err("release_signature_exists");
    }
    let manifest_bytes = fs::read(&manifest_path).map_err(|_| "release_manifest_unreadable")?;
    let manifest: ReleaseManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|_| "invalid_release_manifest")?;
    validate_release_manifest(&manifest, &manifest.tag, &manifest.source_commit)?;
    verify_local_assets(directory, &manifest)?;
    sign_manifest_file(key, &manifest_path, interactive)?;
    if !sig_path.is_file() {
        return Err("release_sign_failed");
    }
    Ok(())
}

/// Verify `release.json.sig`, manifest bindings, and asset hashes in `directory`.
pub fn verify_directory(
    directory: &Path,
    allowed_signers: &Path,
    expected_tag: Option<&str>,
    expected_commit: Option<&str>,
) -> Result<ReleaseManifest, &'static str> {
    let manifest_bytes = fs::read(directory.join(RELEASE_MANIFEST_ASSET))
        .map_err(|_| "release_manifest_unreadable")?;
    let signature_bytes = match fs::read(directory.join(RELEASE_SIGNATURE_ASSET)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("release_signature_missing");
        }
        Err(_) => return Err("release_signature_invalid"),
    };
    verify_manifest_signature(Some(allowed_signers), &manifest_bytes, &signature_bytes)?;
    let manifest: ReleaseManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|_| "invalid_release_manifest")?;
    validate_release_manifest(
        &manifest,
        expected_tag.unwrap_or(&manifest.tag),
        expected_commit.unwrap_or(&manifest.source_commit),
    )?;
    verify_local_assets(directory, &manifest)?;
    Ok(manifest)
}

fn static_elf(bytes: &[u8]) -> bool {
    fn number(bytes: &[u8], offset: usize, size: usize) -> Option<u64> {
        let slice = bytes.get(offset..offset.checked_add(size)?)?;
        Some(
            slice
                .iter()
                .enumerate()
                .fold(0, |v, (i, b)| v | (u64::from(*b) << (i * 8))),
        )
    }
    let inspect = || -> Option<bool> {
        if bytes.get(..6)? != b"\x7fELF\x02\x01" || number(bytes, 18, 2)? != 62 {
            return Some(false);
        }
        let offset = usize::try_from(number(bytes, 32, 8)?).ok()?;
        let size = usize::try_from(number(bytes, 54, 2)?).ok()?;
        let count = usize::try_from(number(bytes, 56, 2)?).ok()?;
        if size < 56 || count == 0 || count > 1024 {
            return Some(false);
        }
        for index in 0..count {
            let at = offset.checked_add(index.checked_mul(size)?)?;
            bytes.get(at..at.checked_add(56)?)?;
            let kind = number(bytes, at, 4)?;
            if kind == 3 {
                return Some(false);
            }
            if kind == 2 {
                let start = usize::try_from(number(bytes, at.checked_add(8)?, 8)?).ok()?;
                let length = usize::try_from(number(bytes, at.checked_add(32)?, 8)?).ok()?;
                let data = bytes.get(start..start.checked_add(length)?)?;
                if data.len() % 16 != 0 {
                    return Some(false);
                }
                for entry in data.chunks_exact(16) {
                    match number(entry, 0, 8)? {
                        0 => break,
                        1 => return Some(false),
                        _ => {}
                    }
                }
            }
        }
        Some(true)
    };
    inspect().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_sign_and_verify_directory_enforces_trust_and_manifest_integrity() {
        let dir = tempfile::tempdir().unwrap();
        let dist = dir.path().join("dist");
        fs::create_dir(&dist).unwrap();

        let bin = b"synthetic-nivra-binary";
        let ana = b"synthetic-nivra-analysis";
        let bin_sha = digest(bin);
        let ana_sha = digest(ana);
        let bin_sum = format!("{bin_sha}  {MUSL_BINARY_ASSET}\n");
        let ana_sum = format!("{ana_sha}  {MUSL_ANALYSIS_ASSET}\n");

        fs::write(dist.join(MUSL_BINARY_ASSET), bin).unwrap();
        fs::write(dist.join(MUSL_BINARY_SHA256_ASSET), &bin_sum).unwrap();
        fs::write(dist.join(MUSL_ANALYSIS_ASSET), ana).unwrap();
        fs::write(dist.join(MUSL_ANALYSIS_SHA256_ASSET), &ana_sum).unwrap();

        let mut assets = BTreeMap::new();
        assets.insert(MUSL_BINARY_ASSET.to_owned(), bin_sha.clone());
        assets.insert(
            MUSL_BINARY_SHA256_ASSET.to_owned(),
            digest(bin_sum.as_bytes()),
        );
        assets.insert(MUSL_ANALYSIS_ASSET.to_owned(), ana_sha);
        assets.insert(
            MUSL_ANALYSIS_SHA256_ASSET.to_owned(),
            digest(ana_sum.as_bytes()),
        );
        let commit = "a".repeat(40);
        let manifest = ReleaseManifest {
            sha256: bin_sha,
            source_commit: commit.clone(),
            tag: "v0.25.0".to_owned(),
            target: MUSL_TARGET.to_owned(),
            assets,
        };
        fs::write(
            dist.join(RELEASE_MANIFEST_ASSET),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let key = dir.path().join("test_key");
        let wrong_key = dir.path().join("wrong_key");
        for (path, comment) in [(&key, "test"), (&wrong_key, "wrong")] {
            assert!(
                Command::new("ssh-keygen")
                    .args([
                        "-q",
                        "-t",
                        "ed25519",
                        "-N",
                        "",
                        "-C",
                        comment,
                        "-f",
                        path.to_str().unwrap(),
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let pub_key = fs::read_to_string(dir.path().join("test_key.pub")).unwrap();
        let wrong_pub = fs::read_to_string(dir.path().join("wrong_key.pub")).unwrap();
        let allowed = dir.path().join("allowed_signers");
        let wrong_allowed = dir.path().join("wrong_allowed_signers");
        fs::write(
            &allowed,
            format!(
                "nivra-release namespaces=\"nivra-release\" {}",
                pub_key.trim()
            ),
        )
        .unwrap();
        fs::write(
            &wrong_allowed,
            format!(
                "nivra-release namespaces=\"nivra-release\" {}",
                wrong_pub.trim()
            ),
        )
        .unwrap();
        fs::set_permissions(&allowed, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&wrong_allowed, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(
            verify_directory(&dist, &allowed, Some("v0.25.0"), Some(&commit)),
            Err("release_signature_missing")
        );

        sign_directory(&dist, &key, false).unwrap();
        assert_eq!(
            sign_directory(&dist, &key, false),
            Err("release_signature_exists")
        );
        assert_eq!(
            verify_directory(&dist, &allowed, Some("v0.25.0"), Some(&commit)).unwrap(),
            manifest
        );
        assert_eq!(
            verify_directory(&dist, &wrong_allowed, Some("v0.25.0"), Some(&commit)),
            Err("release_signature_invalid")
        );

        // Tampering with release.json invalidates the signature before parsing.
        let mut bytes = fs::read(dist.join(RELEASE_MANIFEST_ASSET)).unwrap();
        bytes.push(b'\n');
        fs::write(dist.join(RELEASE_MANIFEST_ASSET), bytes).unwrap();
        assert_eq!(
            verify_directory(&dist, &allowed, Some("v0.25.0"), Some(&commit)),
            Err("release_signature_invalid")
        );
    }
}
