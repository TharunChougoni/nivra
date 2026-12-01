import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  RELEASE_ASSETS,
  RELEASE_SIGNATURE_NAMESPACE,
  planMissingAttachments,
  verifyAssetFiles,
} from './release-recovery.mjs';

const tag = 'v0.9.4';
const sourceCommit = 'a'.repeat(40);
const hash = bytes => crypto.createHash('sha256').update(bytes).digest('hex');
const repoRoot = fileURLToPath(new URL('../..', import.meta.url));
const recoveryScript = fileURLToPath(new URL('./release-recovery.mjs', import.meta.url));

function createSyntheticSigners() {
  const dir = mkdtempSync(join(tmpdir(), 'nivra-synth-keys-'));
  const keyPath = join(dir, 'release_key');
  const wrongKeyPath = join(dir, 'wrong_key');
  for (const [path, comment] of [[keyPath, 'synth-release'], [wrongKeyPath, 'synth-wrong']]) {
    const res = spawnSync(
      'ssh-keygen',
      ['-q', '-t', 'ed25519', '-N', '', '-C', comment, '-f', path],
      { encoding: 'utf8' },
    );
    assert.equal(res.status, 0, res.stderr);
  }
  const pub = readFileSync(`${keyPath}.pub`, 'utf8').trim();
  const wrongPub = readFileSync(`${wrongKeyPath}.pub`, 'utf8').trim();
  const allowedSignersPath = join(dir, 'allowed_signers');
  const wrongAllowedSignersPath = join(dir, 'wrong_allowed_signers');
  const wrongNsAllowedSignersPath = join(dir, 'wrong_ns_allowed_signers');
  writeFileSync(allowedSignersPath, `nivra-release namespaces="${RELEASE_SIGNATURE_NAMESPACE}" ${pub}\n`);
  writeFileSync(wrongAllowedSignersPath, `nivra-release namespaces="${RELEASE_SIGNATURE_NAMESPACE}" ${wrongPub}\n`);
  writeFileSync(wrongNsAllowedSignersPath, `nivra-release namespaces="other-namespace" ${pub}\n`);
  chmodSync(allowedSignersPath, 0o600);
  chmodSync(wrongAllowedSignersPath, 0o600);
  chmodSync(wrongNsAllowedSignersPath, 0o600);
  return {
    dir,
    keyPath,
    wrongKeyPath,
    allowedSignersPath,
    wrongAllowedSignersPath,
    wrongNsAllowedSignersPath,
  };
}

function signManifestBytes(keyPath, manifestBytes) {
  const dir = mkdtempSync(join(tmpdir(), 'nivra-synth-sign-'));
  try {
    const manifestPath = join(dir, 'release.json');
    writeFileSync(manifestPath, manifestBytes);
    const res = spawnSync(
      'ssh-keygen',
      ['-Y', 'sign', '-f', keyPath, '-n', RELEASE_SIGNATURE_NAMESPACE, manifestPath],
      { encoding: 'utf8', env: { ...process.env, LC_ALL: 'C' } },
    );
    assert.equal(res.status, 0, res.stderr);
    return readFileSync(`${manifestPath}.sig`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function makeManifestBytes({ main, mainSum, analysis, analysisSum, override = {} }) {
  return Buffer.from(JSON.stringify({
    tag,
    source_commit: sourceCommit,
    target: 'x86_64-unknown-linux-musl',
    sha256: hash(main),
    assets: {
      [RELEASE_ASSETS[0]]: hash(main),
      [RELEASE_ASSETS[1]]: hash(mainSum),
      [RELEASE_ASSETS[6]]: hash(analysis),
      [RELEASE_ASSETS[7]]: hash(analysisSum),
    },
    ...override,
  }));
}

function makeFiles(signers) {
  const main = Buffer.from('static musl nivra fixture');
  const mainSum = Buffer.from(`${hash(main)}  ${RELEASE_ASSETS[0]}\n`);
  const analysis = Buffer.from('static musl nivra-analysis fixture');
  const analysisSum = Buffer.from(`${hash(analysis)}  ${RELEASE_ASSETS[6]}\n`);
  const prompts = Buffer.from(JSON.stringify({ 'data.md': 'default prompt fixture' }));
  const manifestBytes = makeManifestBytes({ main, mainSum, analysis, analysisSum });
  const signatureBytes = signManifestBytes(signers.keyPath, manifestBytes);
  return new Map([
    [RELEASE_ASSETS[0], main],
    [RELEASE_ASSETS[1], mainSum],
    ['release.json', manifestBytes],
    ['release.json.sig', signatureBytes],
    ['default-prompts.json', prompts],
    ['default-prompts.sha256', Buffer.from(`${hash(prompts)}  default-prompts.json\n`)],
    [RELEASE_ASSETS[6], analysis],
    [RELEASE_ASSETS[7], analysisSum],
  ]);
}

test('accepts exact immutable release assets signed by a trusted key', () => {
  const signers = createSyntheticSigners();
  try {
    assert.equal(
      verifyAssetFiles({
        tag,
        sourceCommit,
        files: makeFiles(signers),
        allowedSigners: signers.allowedSignersPath,
      }).tag,
      tag,
    );
    const legacy = makeFiles(signers);
    legacy.delete('default-prompts.json');
    legacy.delete('default-prompts.sha256');
    assert.equal(
      verifyAssetFiles({
        tag,
        sourceCommit,
        files: legacy,
        allowedSigners: signers.allowedSignersPath,
      }).tag,
      tag,
    );
  } finally {
    rmSync(signers.dir, { recursive: true, force: true });
  }
});

test('refuses missing/invalid trust, untrusted/missing signatures, tampered manifests and asset mismatch', () => {
  const signers = createSyntheticSigners();
  try {
    const files = makeFiles(signers);
    const allowed = signers.allowedSignersPath;

    // Missing or empty trust material fails closed.
    assert.throws(() => verifyAssetFiles({ tag, sourceCommit, files }), /release_trust_missing/);
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files, allowedSigners: join(signers.dir, 'absent') }),
      /release_trust_missing/,
    );
    const commentsOnly = join(signers.dir, 'comments_only');
    writeFileSync(commentsOnly, '# comment only\n\n');
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files, allowedSigners: commentsOnly }),
      /release_trust_missing/,
    );

    // Symlink trust path fails closed.
    const symlinkTrust = join(signers.dir, 'symlink_trust');
    symlinkSync(allowed, symlinkTrust);
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files, allowedSigners: symlinkTrust }),
      /release_trust_invalid/,
    );

    // Wrong key, wrong namespace, missing signature, malformed signature, tampered manifest.
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files, allowedSigners: signers.wrongAllowedSignersPath }),
      /release_signature_invalid/,
    );
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files, allowedSigners: signers.wrongNsAllowedSignersPath }),
      /release_signature_invalid/,
    );
    const missingSig = makeFiles(signers);
    missingSig.delete('release.json.sig');
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: missingSig, allowedSigners: allowed }),
      /release_signature_missing/,
    );
    const badSig = makeFiles(signers);
    badSig.set('release.json.sig', Buffer.from('not a signature'));
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: badSig, allowedSigners: allowed }),
      /release_signature_invalid/,
    );
    const tamperedManifest = makeFiles(signers);
    tamperedManifest.set('release.json', Buffer.concat([tamperedManifest.get('release.json'), Buffer.from('\n')]));
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: tamperedManifest, allowedSigners: allowed }),
      /release_signature_invalid/,
    );

    // Source identity, tree completeness, and asset/checksum mismatches.
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit: 'b'.repeat(40), files, allowedSigners: allowed }),
      /release_source_commit_mismatch/,
    );
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: new Map([...files].slice(1)), allowedSigners: allowed }),
      /release_asset_file_set_invalid/,
    );
    const missingManifest = makeFiles(signers);
    missingManifest.delete('release.json');
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: missingManifest, allowedSigners: allowed }),
      /release_asset_file_set_invalid/,
    );
    const changed = makeFiles(signers);
    changed.set(RELEASE_ASSETS[7], Buffer.from('0'.repeat(64) + `  ${RELEASE_ASSETS[6]}\n`));
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: changed, allowedSigners: allowed }),
      /release_asset_hash_mismatch/,
    );
    const alteredPrompts = makeFiles(signers);
    alteredPrompts.set('default-prompts.json', Buffer.from('changed'));
    assert.throws(
      () => verifyAssetFiles({ tag, sourceCommit, files: alteredPrompts, allowedSigners: allowed }),
      /prompts_checksum_invalid/,
    );
  } finally {
    rmSync(signers.dir, { recursive: true, force: true });
  }
});

test('release retry appends missing names and byte-checks every existing asset', () => {
  const signers = createSyntheticSigners();
  try {
    const files = makeFiles(signers);
    const release = {
      tagName: tag,
      isDraft: false,
      isPrerelease: false,
      assets: [RELEASE_ASSETS[0], RELEASE_ASSETS[2]],
    };
    const existing = new Map(release.assets.map(name => [name, files.get(name)]));
    assert.deepEqual(
      planMissingAttachments({
        tag,
        sourceCommit,
        files,
        release,
        existingFiles: existing,
        allowedSigners: signers.allowedSignersPath,
      }),
      RELEASE_ASSETS.filter(name => !release.assets.includes(name)),
    );
    const altered = new Map(existing);
    altered.set(RELEASE_ASSETS[0], Buffer.from('different published binary'));
    assert.throws(
      () => planMissingAttachments({
        tag,
        sourceCommit,
        files,
        release,
        existingFiles: altered,
        allowedSigners: signers.allowedSignersPath,
      }),
      /github_release_asset_mismatch/,
    );
  } finally {
    rmSync(signers.dir, { recursive: true, force: true });
  }
});

test('verify and plan CLI enforce owner-provisioned allowed signers and refuse trust inside asset dir', () => {
  const signers = createSyntheticSigners();
  const directory = mkdtempSync(join(tmpdir(), 'nivra-release-recovery-'));
  const assetsDir = join(directory, 'assets');
  const existingDir = join(directory, 'existing');
  mkdirSync(assetsDir);
  mkdirSync(existingDir);
  const files = makeFiles(signers);
  for (const [name, bytes] of files) {
    writeFileSync(join(assetsDir, name), bytes);
    writeFileSync(join(existingDir, name), bytes);
  }
  const releaseJson = join(directory, 'release.json');
  writeFileSync(releaseJson, JSON.stringify({
    tagName: tag, isDraft: false, isPrerelease: false, assets: [...RELEASE_ASSETS],
  }));
  try {
    const okVerify = spawnSync(process.execPath, [
      recoveryScript, 'verify',
      '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', signers.allowedSignersPath,
    ], { encoding: 'utf8' });
    assert.equal(okVerify.status, 0, okVerify.stderr);
    assert.match(okVerify.stdout, /immutable_release_assets_verified/);

    const okPlan = spawnSync(process.execPath, [
      recoveryScript, 'plan',
      '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', signers.allowedSignersPath,
      '--release-json', releaseJson, '--existing-directory', existingDir,
    ], { encoding: 'utf8' });
    assert.equal(okPlan.status, 0, okPlan.stderr);
    assert.equal(okPlan.stdout, '');

    // Missing --allowed-signers fails closed before publication.
    const noTrust = spawnSync(process.execPath, [
      recoveryScript, 'verify',
      '--tag', tag, '--source-commit', sourceCommit, '--directory', assetsDir,
    ], { encoding: 'utf8' });
    assert.equal(noTrust.status, 1);
    assert.match(noTrust.stderr, /release_trust_missing/);

    // Untrusted key fails closed before publication.
    const wrongTrust = spawnSync(process.execPath, [
      recoveryScript, 'verify',
      '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', signers.wrongAllowedSignersPath,
    ], { encoding: 'utf8' });
    assert.equal(wrongTrust.status, 1);
    assert.match(wrongTrust.stderr, /release_signature_invalid/);

    // Trust file placed inside the asset-ref directory is refused.
    const colocatedTrust = join(assetsDir, 'allowed_signers');
    writeFileSync(colocatedTrust, readFileSync(signers.allowedSignersPath));
    const sameDir = spawnSync(process.execPath, [
      recoveryScript, 'verify',
      '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', colocatedTrust,
    ], { encoding: 'utf8' });
    assert.equal(sameDir.status, 1);
    assert.match(sameDir.stderr, /release_trust_invalid/);
    rmSync(colocatedTrust);

    // Asset mismatch in assetsDir fails closed before publication.
    const origBin = readFileSync(join(assetsDir, RELEASE_ASSETS[0]));
    writeFileSync(join(assetsDir, RELEASE_ASSETS[0]), Buffer.from('tampered candidate binary'));
    const mismatchVerify = spawnSync(process.execPath, [
      recoveryScript, 'verify',
      '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', signers.allowedSignersPath,
    ], { encoding: 'utf8' });
    assert.equal(mismatchVerify.status, 1);
    assert.match(mismatchVerify.stderr, /release_asset_hash_mismatch/);
    writeFileSync(join(assetsDir, RELEASE_ASSETS[0]), origBin);
  } finally {
    rmSync(directory, { recursive: true, force: true });
    rmSync(signers.dir, { recursive: true, force: true });
  }
});

test('plan CLI reports unexpected release asset and missing download cleanly', () => {
  const signers = createSyntheticSigners();
  const directory = mkdtempSync(join(tmpdir(), 'nivra-release-recovery-cli-'));
  const assetsDir = join(directory, 'assets');
  const existingDir = join(directory, 'existing');
  mkdirSync(assetsDir);
  mkdirSync(existingDir);
  const files = makeFiles(signers);
  files.delete('default-prompts.json');
  files.delete('default-prompts.sha256');
  for (const [name, bytes] of files) writeFileSync(join(assetsDir, name), bytes);
  const releaseJson = join(directory, 'release.json');
  try {
    writeFileSync(releaseJson, JSON.stringify({
      tagName: tag, isDraft: false, isPrerelease: false, assets: ['default-prompts.json'],
    }));
    const unexpected = spawnSync(process.execPath, [
      recoveryScript, 'plan', '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', signers.allowedSignersPath,
      '--release-json', releaseJson, '--existing-directory', existingDir,
    ], { encoding: 'utf8' });
    assert.equal(unexpected.status, 1);
    assert.match(unexpected.stderr, /github_release_unexpected_asset/);

    writeFileSync(releaseJson, JSON.stringify({
      tagName: tag, isDraft: false, isPrerelease: false, assets: [RELEASE_ASSETS[0]],
    }));
    const missing = spawnSync(process.execPath, [
      recoveryScript, 'plan', '--tag', tag, '--source-commit', sourceCommit,
      '--directory', assetsDir, '--allowed-signers', signers.allowedSignersPath,
      '--release-json', releaseJson, '--existing-directory', existingDir,
    ], { encoding: 'utf8' });
    assert.equal(missing.status, 1);
    assert.match(missing.stderr, /github_release_asset_download_missing/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
    rmSync(signers.dir, { recursive: true, force: true });
  }
});

test('release retry refuses unexpected assets, duplicate names and a different tag', () => {
  const signers = createSyntheticSigners();
  try {
    const files = makeFiles(signers);
    const existingFiles = new Map();
    for (const release of [
      { tagName: 'v0.9.5', isDraft: false, isPrerelease: false, assets: [] },
      { tagName: tag, isDraft: false, isPrerelease: false, assets: ['unknown.bin'] },
      { tagName: tag, isDraft: false, isPrerelease: false, assets: [RELEASE_ASSETS[0], RELEASE_ASSETS[0]] },
      { tagName: tag, isDraft: true, isPrerelease: false, assets: [] },
    ]) {
      assert.throws(
        () => planMissingAttachments({
          tag,
          sourceCommit,
          files,
          release,
          existingFiles,
          allowedSigners: signers.allowedSignersPath,
        }),
      );
    }
  } finally {
    rmSync(signers.dir, { recursive: true, force: true });
  }
});

test('rust-release workflow enforces trusted signers and never executes fetched asset-ref binaries', () => {
  const workflow = readFileSync(join(repoRoot, '.github/workflows/rust-release.yml'), 'utf8');
  assert.doesNotMatch(workflow, /check-novalidate/);
  assert.doesNotMatch(workflow, /\$out\/nivra-x86_64-unknown-linux-musl/);
  assert.match(workflow, /RELEASE_ALLOWED_SIGNERS/);
  assert.match(workflow, /--allowed-signers/);
});

test('OPERATIONS bootstrap procedure verifies manifest signature, basename, and executable hash before execution', () => {
  const ops = readFileSync(join(repoRoot, 'docs/OPERATIONS.md'), 'utf8');
  const sectionStart = ops.indexOf('### Transition an existing pre-signature host (0.25.0)');
  assert.notEqual(sectionStart, -1, 'expected transition section in docs/OPERATIONS.md');
  const section = ops.slice(sectionStart);
  const blocks = [...section.matchAll(/^[ \t]*```sh\n([\s\S]*?)\n[ \t]*```/gm)].map(m =>
    m[1].replace(/^   /gm, ''),
  );
  const snippet = blocks.find(block => block.includes('ssh-keygen -Y verify') && block.includes('chmod 0700'));
  assert.ok(snippet, 'expected clean bootstrap verification snippet in docs/OPERATIONS.md');
  assert.doesNotMatch(snippet, /sha256sum|\.sha256["'\s]/);

  const signers = createSyntheticSigners();
  const work = mkdtempSync(join(tmpdir(), 'nivra-bootstrap-test-'));
  try {
    const marker = join(work, 'executed.marker');
    const candidateBytes = Buffer.from(`#!/bin/sh\ntouch "${marker}"\necho ok\n`);
    const candidateSum = Buffer.from(`${hash(candidateBytes)}  ${RELEASE_ASSETS[0]}\n`);
    const analysisBytes = Buffer.from('synthetic-analysis');
    const analysisSum = Buffer.from(`${hash(analysisBytes)}  ${RELEASE_ASSETS[6]}\n`);
    const manifestBytes = makeManifestBytes({
      main: candidateBytes,
      mainSum: candidateSum,
      analysis: analysisBytes,
      analysisSum,
    });
    const sigBytes = signManifestBytes(signers.keyPath, manifestBytes);

    const runBootstrap = ({ stageDir, trustPath, execAssetName = RELEASE_ASSETS[0], runAfter = false }) => {
      const script = [
        snippet
          .replace(/^tag=.*$/m, `tag=${JSON.stringify(tag)}`)
          .replace(/^asset=.*$/m, `asset=${JSON.stringify(execAssetName)}`)
          .replace(/^trust=.*$/m, `trust=${JSON.stringify(trustPath)}`)
          .replace(/^stage=\$\(mktemp -d\)$/m, `stage=${JSON.stringify(stageDir)}`),
        ...(runAfter ? ['"$stage/$asset"'] : []),
      ].join('\n');
      return spawnSync('bash', ['-c', script], {
        encoding: 'utf8',
        env: { ...process.env, PYTHONOPTIMIZE: '1' },
      });
    };

    // Valid synthetic assets verify and execute cleanly.
    const validStage = join(work, 'valid');
    mkdirSync(validStage);
    writeFileSync(join(validStage, RELEASE_ASSETS[0]), candidateBytes);
    writeFileSync(join(validStage, 'release.json'), manifestBytes);
    writeFileSync(join(validStage, 'release.json.sig'), sigBytes);
    const ok = runBootstrap({ stageDir: validStage, trustPath: signers.allowedSignersPath, runAfter: true });
    assert.equal(ok.status, 0, ok.stderr);
    assert.equal(readFileSync(marker, 'utf8'), '');
    rmSync(marker);

    // Tampered candidate binary (even with a forged matching .sha256 file) fails before any execution.
    const badBinStage = join(work, 'bad-bin');
    mkdirSync(badBinStage);
    const evilBytes = Buffer.from(`#!/bin/sh\ntouch "${marker}"\n`);
    writeFileSync(join(badBinStage, RELEASE_ASSETS[0]), evilBytes);
    writeFileSync(join(badBinStage, `${RELEASE_ASSETS[0]}.sha256`), `${hash(evilBytes)}  ${RELEASE_ASSETS[0]}\n`);
    writeFileSync(join(badBinStage, 'release.json'), manifestBytes);
    writeFileSync(join(badBinStage, 'release.json.sig'), sigBytes);
    const badBin = runBootstrap({ stageDir: badBinStage, trustPath: signers.allowedSignersPath, runAfter: true });
    assert.notEqual(badBin.status, 0);
    assert.throws(() => readFileSync(marker));

    // Basename mismatch fails before any execution.
    const wrongNameStage = join(work, 'wrong-name');
    mkdirSync(wrongNameStage);
    writeFileSync(join(wrongNameStage, 'wrong-binary-name'), candidateBytes);
    writeFileSync(join(wrongNameStage, 'release.json'), manifestBytes);
    writeFileSync(join(wrongNameStage, 'release.json.sig'), sigBytes);
    const wrongName = runBootstrap({
      stageDir: wrongNameStage,
      trustPath: signers.allowedSignersPath,
      execAssetName: 'wrong-binary-name',
      runAfter: true,
    });
    assert.notEqual(wrongName.status, 0);
    assert.throws(() => readFileSync(marker));

    // Symlinked candidate binary fails before any execution.
    const symlinkStage = join(work, 'symlink-bin');
    mkdirSync(symlinkStage);
    symlinkSync(join(validStage, RELEASE_ASSETS[0]), join(symlinkStage, RELEASE_ASSETS[0]));
    writeFileSync(join(symlinkStage, 'release.json'), manifestBytes);
    writeFileSync(join(symlinkStage, 'release.json.sig'), sigBytes);
    const symRes = runBootstrap({ stageDir: symlinkStage, trustPath: signers.allowedSignersPath, runAfter: true });
    assert.notEqual(symRes.status, 0);
    assert.throws(() => readFileSync(marker));

    // Untrusted signature fails before any execution.
    const wrongSig = runBootstrap({ stageDir: validStage, trustPath: signers.wrongAllowedSignersPath, runAfter: true });
    assert.notEqual(wrongSig.status, 0);
    assert.throws(() => readFileSync(marker));
  } finally {
    rmSync(work, { recursive: true, force: true });
    rmSync(signers.dir, { recursive: true, force: true });
  }
});
