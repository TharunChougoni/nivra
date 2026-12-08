#!/usr/bin/env bash
# Build, sign, verify and publish a musl release from the development host.
#
# Usage: scripts/release.sh vX.Y.Z
#
# Requires:
# - Clean git tree on annotated tag vX.Y.Z matching Cargo.toml and CHANGELOG.md
# - x86_64-unknown-linux-musl rustup target + zig
# - Offline signing key (~/.ssh/nivra-release-signing, or NIVRA_SIGNING_KEY)
# - Public allowed_signers (~/.config/nivra/release-allowed-signers, or NIVRA_ALLOWED_SIGNERS)
# - Authenticated `gh` CLI
set -euo pipefail

tag="${1:-}"
if [[ ! "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
  echo "usage: $0 vX.Y.Z" >&2
  exit 2
fi

key="${NIVRA_SIGNING_KEY:-$HOME/.ssh/nivra-release-signing}"
trust="${NIVRA_ALLOWED_SIGNERS:-$HOME/.config/nivra/release-allowed-signers}"
test -f "$key" || { echo "missing signing key: $key" >&2; exit 1; }
test -f "$trust" || { echo "missing allowed signers file: $trust" >&2; exit 1; }
test -z "$(git status --porcelain --untracked-files=no)" || { echo "working tree is dirty" >&2; exit 1; }
test "$(git cat-file -t "refs/tags/$tag")" = "tag" || { echo "tag $tag must be an annotated tag" >&2; exit 1; }
test "$(git rev-parse HEAD)" = "$(git rev-parse "refs/tags/$tag^{commit}")" || { echo "HEAD does not match tag $tag" >&2; exit 1; }

asset_ref="refs/release-assets/$tag"
if [ -n "$(git ls-remote origin "$asset_ref")" ]; then
  echo "$asset_ref already exists on origin; never overwrite a published tag" >&2
  exit 1
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
zig_cc="$repo_root/scripts/zig-cc-musl"
zig_cxx="$repo_root/scripts/zig-cxx-musl"
command -v zig >/dev/null 2>&1 || { echo "missing zig compiler on PATH" >&2; exit 1; }
command -v gh >/dev/null 2>&1 || { echo "missing gh CLI on PATH" >&2; exit 1; }
gh auth status >/dev/null 2>&1 || { echo "gh CLI is not authenticated (run: gh auth login)" >&2; exit 1; }

target/debug/nivra-tools check-release
CARGO_INCREMENTAL=0 \
CC_x86_64_unknown_linux_musl="$zig_cc" \
CXX_x86_64_unknown_linux_musl="$zig_cxx" \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$zig_cc" \
RUSTFLAGS="-C link-self-contained=no" \
cargo build --release --locked --target x86_64-unknown-linux-musl \
  -p nivra-cli --bin nivra --bin nivra-analysis
target/x86_64-unknown-linux-musl/release/nivra self-check --expected-version "$tag"

stage=$(mktemp -d "/tmp/nivra-release-${tag}.XXXXXX")
trap 'rm -rf "$stage"' EXIT
rmdir "$stage"

target/debug/nivra-tools release-artifact \
  --tag "$tag" \
  --binary target/x86_64-unknown-linux-musl/release/nivra \
  --analysis target/x86_64-unknown-linux-musl/release/nivra-analysis \
  --output "$stage"
target/debug/nivra-tools release-sign --directory "$stage" --key "$key"
target/debug/nivra-tools release-verify --directory "$stage" --allowed-signers "$trust"

idx=$(mktemp "/tmp/nivra-asset-idx.XXXXXX")
rm -f "$idx"
trap 'rm -rf "$stage" "$idx"' EXIT
GIT_INDEX_FILE="$idx" git read-tree --empty
for f in nivra-x86_64-unknown-linux-musl nivra-x86_64-unknown-linux-musl.sha256 \
         nivra-analysis-x86_64-unknown-linux-musl nivra-analysis-x86_64-unknown-linux-musl.sha256 \
         release.json release.json.sig; do
  mode=100644
  if [ "$f" = "nivra-x86_64-unknown-linux-musl" ] || [ "$f" = "nivra-analysis-x86_64-unknown-linux-musl" ]; then
    mode=100755
  fi
  blob=$(git hash-object -w "$stage/$f")
  GIT_INDEX_FILE="$idx" git update-index --add --cacheinfo "$mode,$blob,$f"
done
tree=$(GIT_INDEX_FILE="$idx" git write-tree)
commit=$(git commit-tree "$tree" -m "Release assets for $tag")
git push origin "$commit:$asset_ref"

notes_file=$(mktemp "/tmp/nivra-release-notes-${tag}.XXXXXX")
trap 'rm -rf "$stage" "$idx" "$notes_file"' EXIT
ver="${tag#v}"
awk -v ver="$ver" '
  $1 == "##" && $2 == ver { in_sec = 1; next }
  in_sec && /^## / { exit }
  in_sec { print }
' "$repo_root/CHANGELOG.md" > "$notes_file"
if [ ! -s "$notes_file" ]; then
  printf 'Signed musl release %s.\n' "$tag" > "$notes_file"
fi

gh release create "$tag" \
  --verify-tag \
  --title "$tag" \
  --notes-file "$notes_file" \
  "$stage/nivra-x86_64-unknown-linux-musl" \
  "$stage/nivra-x86_64-unknown-linux-musl.sha256" \
  "$stage/nivra-analysis-x86_64-unknown-linux-musl" \
  "$stage/nivra-analysis-x86_64-unknown-linux-musl.sha256" \
  "$stage/release.json" \
  "$stage/release.json.sig"

echo "published $tag ($asset_ref)"
