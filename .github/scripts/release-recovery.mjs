import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const RELEASE_SIGNATURE_NAMESPACE = 'nivra-release';
export const RELEASE_ASSETS = [
  'nivra-x86_64-unknown-linux-musl',
  'nivra-x86_64-unknown-linux-musl.sha256',
  'release.json',
  'release.json.sig',
  'default-prompts.json',
  'default-prompts.sha256',
  'nivra-analysis-x86_64-unknown-linux-musl',
  'nivra-analysis-x86_64-unknown-linux-musl.sha256',
];
const LEGACY_RELEASE_ASSETS = RELEASE_ASSETS.filter(name => !name.startsWith('default-prompts.'));

const MAIN_BINARY = 'nivra-x86_64-unknown-linux-musl';
const ANALYSIS_BINARY = 'nivra-analysis-x86_64-unknown-linux-musl';
const MANIFEST_ASSET_KEYS = [
  MAIN_BINARY,
  `${MAIN_BINARY}.sha256`,
  ANALYSIS_BINARY,
  `${ANALYSIS_BINARY}.sha256`,
];
const MAX_TRUST_FILE_BYTES = 64 * 1024;
const MAX_SIGNATURE_BYTES = 16 * 1024;
const SIGN_VERIFY_TIMEOUT_MS = 30_000;

function sha256(bytes) {
  return crypto.createHash('sha256').update(bytes).digest('hex');
}

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

function checksum(bytes, name) {
  return `${sha256(bytes)}  ${name}\n`;
}

function assertChecksum(files, assetName, checksumName, errorCode) {
  const asset = files.get(assetName);
  const actual = files.get(checksumName);
  assert(Buffer.isBuffer(asset) && Buffer.isBuffer(actual), errorCode);
  assert(actual.toString('utf8') === checksum(asset, assetName), errorCode);
}

function assertExactNames(actual, expected, message) {
  assert(Array.isArray(actual), message);
  assert(actual.length === expected.length, message);
  assert(new Set(actual).size === actual.length, message);
  const sortedExpected = [...expected].sort();
  assert([...actual].sort().every((name, i) => name === sortedExpected[i]), message);
}

function readTrustedSigners(allowedSigners) {
  if (allowedSigners === undefined || allowedSigners === null || allowedSigners === '') {
    throw new Error('release_trust_missing');
  }
  let bytes;
  if (typeof allowedSigners === 'string') {
    const stat = fs.lstatSync(allowedSigners, { throwIfNoEntry: false });
    assert(stat, 'release_trust_missing');
    assert(stat.isFile(), 'release_trust_invalid');
    bytes = fs.readFileSync(allowedSigners);
  } else if (Buffer.isBuffer(allowedSigners)) {
    bytes = allowedSigners;
  } else {
    throw new Error('release_trust_invalid');
  }
  assert(bytes.length <= MAX_TRUST_FILE_BYTES, 'release_trust_invalid');
  let text;
  try {
    text = new TextDecoder('utf-8', { fatal: true }).decode(bytes);
  } catch {
    throw new Error('release_trust_invalid');
  }
  const hasEntry = text
    .split(/\r?\n/)
    .map(line => line.trim())
    .some(line => line.length > 0 && !line.startsWith('#'));
  assert(hasEntry, 'release_trust_missing');
  return bytes;
}

function runSshKeygen(args, input) {
  const res = spawnSync('ssh-keygen', args, {
    input,
    encoding: 'utf8',
    env: { ...process.env, LC_ALL: 'C' },
    timeout: SIGN_VERIFY_TIMEOUT_MS,
  });
  if (res.error) {
    throw new Error(
      res.error.code === 'ETIMEDOUT'
        ? 'release_signature_verifier_timeout'
        : 'release_signature_verifier_unavailable',
    );
  }
  return res;
}

function verifyManifestSignature({ allowedSigners, manifestBytes, signatureBytes }) {
  const trustBytes = readTrustedSigners(allowedSigners);
  assert(Buffer.isBuffer(manifestBytes), 'release_manifest_invalid');
  assert(
    Buffer.isBuffer(signatureBytes) && signatureBytes.length > 0 && signatureBytes.length <= MAX_SIGNATURE_BYTES,
    'release_signature_invalid',
  );
  let sigText;
  try {
    sigText = new TextDecoder('utf-8', { fatal: true }).decode(signatureBytes);
  } catch {
    throw new Error('release_signature_invalid');
  }
  assert(
    sigText.includes('-----BEGIN SSH SIGNATURE-----') && sigText.includes('-----END SSH SIGNATURE-----'),
    'release_signature_invalid',
  );

  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'nivra-sig-'));
  try {
    fs.chmodSync(work, 0o700);
    const allowedPath = path.join(work, 'allowed_signers');
    const sigPath = path.join(work, 'release.json.sig');
    fs.writeFileSync(allowedPath, trustBytes, { mode: 0o600 });
    fs.writeFileSync(sigPath, signatureBytes, { mode: 0o600 });

    const findRes = runSshKeygen(['-Y', 'find-principals', '-f', allowedPath, '-s', sigPath]);
    assert(findRes.status === 0, 'release_signature_invalid');
    const principals = findRes.stdout
      .split(/\r?\n/)
      .map(line => line.trim())
      .filter(line => line.length > 0 && !/[\x00-\x1f\x7f]/.test(line));
    assert(principals.length > 0, 'release_signature_invalid');

    for (const principal of principals) {
      const verifyRes = runSshKeygen(
        ['-Y', 'verify', '-f', allowedPath, '-I', principal, '-n', RELEASE_SIGNATURE_NAMESPACE, '-s', sigPath],
        manifestBytes,
      );
      if (verifyRes.status === 0) return;
    }
    throw new Error('release_signature_invalid');
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
}

export function verifyAssetFiles({ tag, sourceCommit, files, allowedSigners }) {
  assert(/^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(tag), 'release_tag_invalid');
  assert(/^[0-9a-f]{40}$/.test(sourceCommit), 'release_source_commit_invalid');
  assert(files instanceof Map, 'release_asset_files_invalid');
  assert(files.has('release.json'), 'release_asset_file_set_invalid');
  assert(files.has('release.json.sig'), 'release_signature_missing');
  const hasPrompts = files.has('default-prompts.json') || files.has('default-prompts.sha256');
  const expectedAssets = hasPrompts ? RELEASE_ASSETS : LEGACY_RELEASE_ASSETS;
  assertExactNames([...files.keys()], expectedAssets, 'release_asset_file_set_invalid');

  const manifestBytes = files.get('release.json');
  assert(Buffer.isBuffer(manifestBytes), 'release_manifest_invalid');
  const sigBytes = files.get('release.json.sig');
  verifyManifestSignature({ allowedSigners, manifestBytes, signatureBytes: sigBytes });

  let manifest;
  try {
    manifest = JSON.parse(manifestBytes.toString('utf8'));
  } catch {
    throw new Error('release_manifest_invalid');
  }
  assert(manifest && typeof manifest === 'object' && !Array.isArray(manifest), 'release_manifest_invalid');
  assertExactNames(Object.keys(manifest), ['tag', 'source_commit', 'target', 'sha256', 'assets'], 'release_manifest_fields_invalid');
  assert(manifest.tag === tag, 'release_tag_mismatch');
  assert(manifest.source_commit === sourceCommit, 'release_source_commit_mismatch');
  assert(manifest.target === 'x86_64-unknown-linux-musl', 'release_target_mismatch');
  assert(/^[0-9a-f]{64}$/.test(manifest.sha256), 'release_binary_sha_invalid');
  assert(manifest.assets && typeof manifest.assets === 'object' && !Array.isArray(manifest.assets), 'release_manifest_assets_invalid');
  assertExactNames(Object.keys(manifest.assets), MANIFEST_ASSET_KEYS, 'release_manifest_assets_invalid');
  assert(manifest.assets[MAIN_BINARY] === manifest.sha256, 'release_binary_hash_mismatch');
  for (const [assetName, expectedHash] of Object.entries(manifest.assets)) {
    assert(/^[0-9a-f]{64}$/.test(expectedHash), 'release_asset_sha_invalid');
    const assetBytes = files.get(assetName);
    assert(Buffer.isBuffer(assetBytes), 'release_asset_missing');
    assert(sha256(assetBytes) === expectedHash, 'release_asset_hash_mismatch');
  }
  if (hasPrompts) {
    assertChecksum(files, 'default-prompts.json', 'default-prompts.sha256', 'release_prompts_checksum_invalid');
  }

  const mainBinary = files.get(MAIN_BINARY);
  const analysisBinary = files.get(ANALYSIS_BINARY);
  assert(Buffer.isBuffer(mainBinary) && mainBinary.length > 0, 'release_binary_missing');
  assert(Buffer.isBuffer(analysisBinary) && analysisBinary.length > 0, 'release_analysis_missing');
  assert(sha256(mainBinary) === manifest.sha256, 'release_binary_hash_mismatch');
  assertChecksum(files, MAIN_BINARY, `${MAIN_BINARY}.sha256`, 'release_binary_checksum_invalid');
  assertChecksum(files, ANALYSIS_BINARY, `${ANALYSIS_BINARY}.sha256`, 'release_analysis_checksum_invalid');
  return manifest;
}

export function planMissingAttachments({ tag, sourceCommit, files, release, existingFiles, allowedSigners }) {
  verifyAssetFiles({ tag, sourceCommit, files, allowedSigners });
  assert(release && release.tagName === tag, 'github_release_tag_mismatch');
  assert(release.isDraft === false && release.isPrerelease === false, 'github_release_state_invalid');
  assert(Array.isArray(release.assets), 'github_release_assets_invalid');
  assertExactNames(release.assets, [...new Set(release.assets)], 'github_release_asset_duplicate');
  const assetNames = [...files.keys()];
  assert(release.assets.every(name => assetNames.includes(name)), 'github_release_unexpected_asset');
  assert(existingFiles instanceof Map, 'github_release_downloads_invalid');

  for (const name of release.assets) {
    const expected = files.get(name);
    const actual = existingFiles.get(name);
    assert(Buffer.isBuffer(actual), 'github_release_asset_download_missing');
    assert(actual.equals(expected), 'github_release_asset_mismatch');
  }
  assertExactNames([...existingFiles.keys()], release.assets, 'github_release_download_set_invalid');
  return assetNames.filter(name => !release.assets.includes(name));
}

function readDirectory(directory) {
  const names = fs.readdirSync(directory);
  assert(names.includes('release.json'), 'release_asset_file_set_invalid');
  const files = new Map();
  for (const name of names) {
    const filePath = path.join(directory, name);
    assert(fs.lstatSync(filePath).isFile(), 'release_asset_not_regular_file');
    files.set(name, fs.readFileSync(filePath));
  }
  return files;
}

function parseArgs(argv) {
  const values = new Map();
  for (let i = 0; i < argv.length; i += 2) {
    const key = argv[i];
    const value = argv[i + 1];
    assert(key?.startsWith('--') && value !== undefined, 'release_recovery_arguments_invalid');
    values.set(key.slice(2), value);
  }
  return values;
}

function runCli() {
  const [command, ...argv] = process.argv.slice(2);
  const args = parseArgs(argv);
  const tag = args.get('tag');
  const sourceCommit = args.get('source-commit');
  const directory = args.get('directory');
  const allowedSigners = args.get('allowed-signers');
  if (allowedSigners && directory) {
    const resolvedDir = path.resolve(directory);
    const resolvedTrust = path.resolve(allowedSigners);
    assert(
      resolvedTrust !== resolvedDir && !resolvedTrust.startsWith(`${resolvedDir}${path.sep}`),
      'release_trust_invalid',
    );
  }
  const files = readDirectory(directory);
  verifyAssetFiles({ tag, sourceCommit, files, allowedSigners });

  if (command === 'verify') {
    console.log('immutable_release_assets_verified');
    return;
  }
  if (command !== 'plan') throw new Error('release_recovery_command_invalid');
  const release = JSON.parse(fs.readFileSync(args.get('release-json'), 'utf8'));
  assert(release && Array.isArray(release.assets), 'github_release_assets_invalid');
  const existingDirectory = args.get('existing-directory');
  const existingFiles = new Map();
  for (const name of release.assets) {
    assert(files.has(name), 'github_release_unexpected_asset');
    const filePath = path.join(existingDirectory, name);
    assert(fs.lstatSync(filePath, { throwIfNoEntry: false })?.isFile(), 'github_release_asset_download_missing');
    existingFiles.set(name, fs.readFileSync(filePath));
  }
  const missing = planMissingAttachments({ tag, sourceCommit, files, release, existingFiles, allowedSigners });
  // Keep an empty plan empty: a blank line would become a bogus upload entry.
  if (missing.length > 0) console.log(missing.join('\n'));
}

if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url))) {
  try {
    runCli();
  } catch (error) {
    console.error(error instanceof Error ? error.message : 'release_recovery_failed');
    process.exitCode = 1;
  }
}
