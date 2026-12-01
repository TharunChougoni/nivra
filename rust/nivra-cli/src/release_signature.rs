//! SSHSIG verification and signing helpers for release manifests.
use nivra_core::release::RELEASE_SIGNATURE_NAMESPACE;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const MAX_TRUST_FILE_BYTES: usize = 64 * 1024;
pub const MAX_SIGNATURE_BYTES: usize = 16 * 1024;
const SIGN_VERIFY_TIMEOUT: Duration = Duration::from_secs(30);

fn run_ssh_keygen(
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<(i32, Vec<u8>), &'static str> {
    let mut cmd = Command::new("ssh-keygen");
    cmd.args(args)
        .env("LC_ALL", "C")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|_| "release_signature_verifier_unavailable")?;
    let mut stdin_handle = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or("release_signature_verifier_unavailable")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("release_signature_verifier_unavailable")?;

    thread::scope(|scope| {
        if let (Some(mut pipe), Some(bytes)) = (stdin_handle.take(), stdin_bytes) {
            scope.spawn(move || {
                let _ = pipe.write_all(bytes);
            });
        }
        let out_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            stdout.take(65536).read_to_end(&mut buf).map(|_| buf)
        });
        let err_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            stderr.take(16384).read_to_end(&mut buf).map(|_| buf)
        });
        let start = Instant::now();
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|_| "release_signature_verifier_unavailable")?
            {
                let out = out_reader
                    .join()
                    .map_err(|_| "release_signature_verifier_unavailable")?
                    .map_err(|_| "release_signature_verifier_unavailable")?;
                let _ = err_reader.join();
                return Ok((status.code().unwrap_or(-1), out));
            }
            if start.elapsed() > SIGN_VERIFY_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                return Err("release_signature_verifier_timeout");
            }
            thread::sleep(Duration::from_millis(10));
        }
    })
}

fn check_private_trust_meta(path: &Path, owner: u32) -> Result<(), &'static str> {
    use std::os::unix::fs::MetadataExt;
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("release_trust_missing"),
        Err(_) => return Err("release_trust_invalid"),
    };
    if !meta.is_file()
        || meta.nlink() != 1
        || (meta.uid() != owner && meta.uid() != 0)
        || meta.mode() & 0o022 != 0
    {
        return Err("release_trust_invalid");
    }
    let parent = path.parent().ok_or("release_trust_invalid")?;
    let parent_meta = parent
        .symlink_metadata()
        .map_err(|_| "release_trust_invalid")?;
    if !parent_meta.is_dir()
        || (parent_meta.uid() != owner && parent_meta.uid() != 0)
        || parent_meta.mode() & 0o022 != 0
    {
        return Err("release_trust_invalid");
    }
    Ok(())
}

/// Read and validate an independently provisioned OpenSSH `allowed_signers` trust file.
pub fn read_trusted_signers(path: &Path) -> Result<Vec<u8>, &'static str> {
    if !path.is_absolute() {
        return Err("release_trust_invalid");
    }
    use std::os::unix::fs::MetadataExt;
    let owner = fs::metadata("/proc/self")
        .map_err(|_| "update_owner_unavailable")?
        .uid();
    check_private_trust_meta(path, owner)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "release_trust_missing"
            } else {
                "release_trust_invalid"
            }
        })?;
    let meta = file.metadata().map_err(|_| "release_trust_invalid")?;
    if !meta.is_file() {
        return Err("release_trust_invalid");
    }
    let mut bytes = Vec::new();
    file.take(MAX_TRUST_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "release_trust_invalid")?;
    if bytes.len() > MAX_TRUST_FILE_BYTES {
        return Err("release_trust_invalid");
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| "release_trust_invalid")?;
    if !text
        .lines()
        .map(str::trim)
        .any(|line| !line.is_empty() && !line.starts_with('#'))
    {
        return Err("release_trust_missing");
    }
    Ok(bytes)
}

fn write_private_temp_file(path: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "release_signature_verifier_unavailable")?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| "release_signature_verifier_unavailable")?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "release_signature_verifier_unavailable")
}

/// Verify an OpenSSH `SSHSIG` detached signature over exact manifest bytes.
pub fn verify_manifest_signature(
    trust_file: Option<&Path>,
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
) -> Result<(), &'static str> {
    let trust_path = trust_file.ok_or("release_trust_missing")?;
    let trust_bytes = read_trusted_signers(trust_path)?;
    if signature_bytes.is_empty() || signature_bytes.len() > MAX_SIGNATURE_BYTES {
        return Err("release_signature_invalid");
    }
    let sig_text = std::str::from_utf8(signature_bytes).map_err(|_| "release_signature_invalid")?;
    if !sig_text.contains("-----BEGIN SSH SIGNATURE-----")
        || !sig_text.contains("-----END SSH SIGNATURE-----")
    {
        return Err("release_signature_invalid");
    }
    let work = tempfile::Builder::new()
        .prefix("nivra-sig-")
        .tempdir()
        .map_err(|_| "release_signature_verifier_unavailable")?;
    let allowed = work.path().join("allowed_signers");
    let sig = work.path().join("release.json.sig");
    write_private_temp_file(&allowed, &trust_bytes)?;
    write_private_temp_file(&sig, signature_bytes)?;

    let allowed_str = allowed
        .to_str()
        .ok_or("release_signature_verifier_unavailable")?;
    let sig_str = sig
        .to_str()
        .ok_or("release_signature_verifier_unavailable")?;
    let (code, principals_out) = run_ssh_keygen(
        &["-Y", "find-principals", "-f", allowed_str, "-s", sig_str],
        None,
    )?;
    if code != 0 {
        return Err("release_signature_invalid");
    }
    let principals_text =
        std::str::from_utf8(&principals_out).map_err(|_| "release_signature_invalid")?;
    let principals: Vec<&str> = principals_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.chars().any(char::is_control))
        .collect();
    if principals.is_empty() {
        return Err("release_signature_invalid");
    }
    for principal in principals {
        let (verify_code, _) = run_ssh_keygen(
            &[
                "-Y",
                "verify",
                "-f",
                allowed_str,
                "-I",
                principal,
                "-n",
                RELEASE_SIGNATURE_NAMESPACE,
                "-s",
                sig_str,
            ],
            Some(manifest_bytes),
        )?;
        if verify_code == 0 {
            return Ok(());
        }
    }
    Err("release_signature_invalid")
}

/// Sign `manifest_path` in place (producing `<manifest_path>.sig`) using `ssh-keygen -Y sign`.
pub fn sign_manifest_file(
    key_path: &Path,
    manifest_path: &Path,
    interactive: bool,
) -> Result<(), &'static str> {
    let key_str = key_path.to_str().ok_or("release_sign_key_invalid")?;
    let manifest_str = manifest_path.to_str().ok_or("release_manifest_invalid")?;
    if interactive {
        let status = Command::new("ssh-keygen")
            .args([
                "-Y",
                "sign",
                "-f",
                key_str,
                "-n",
                RELEASE_SIGNATURE_NAMESPACE,
                manifest_str,
            ])
            .env("LC_ALL", "C")
            .status()
            .map_err(|_| "release_signature_verifier_unavailable")?;
        if !status.success() {
            return Err("release_sign_failed");
        }
        return Ok(());
    }
    let (code, _) = run_ssh_keygen(
        &[
            "-Y",
            "sign",
            "-f",
            key_str,
            "-n",
            RELEASE_SIGNATURE_NAMESPACE,
            manifest_str,
        ],
        None,
    )?;
    if code != 0 {
        return Err("release_sign_failed");
    }
    Ok(())
}
