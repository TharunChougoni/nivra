#!/usr/bin/env bash
# Run structured local staging QA against the git-ignored `.qa/` clone and
# local TimescaleDB container (`nivra-history-db`).
#
# Standard checks (default):
#   1. `nivra-tools qa-smoke --qa-dir .qa` (real-DB 5-arena partition clamping,
#      Validate + Library registration for cash_swing, cash_intraday, options:open)
#   2. Bit-for-bit `option_backtest` cache parity (cache=off vs cache=warm on
#      real `nifty_options_minute` with `strategies/nifty_open_trend_drive.luau`)
#
# Optional flags:
#   --full   Also run the `#[ignore]`d `shipped_option_strategies_backtest_loaded_releases`
#            test across all shipped options strategies and both releases.
#   --tla    Also run TLC on `.agents/skills/*/model/*.tla` when `TLA2TOOLS` is set.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
qa_dir="$repo_root/.qa"

RUN_FULL=0
RUN_TLA=0
for arg in "$@"; do
  case "$arg" in
    --full) RUN_FULL=1 ;;
    --tla) RUN_TLA=1 ;;
    -h|--help)
      sed -n '2,16p' "$0"
      exit 0
      ;;
    *) echo "unknown option: $arg" >&2; exit 1 ;;
  esac
done

if [[ ! -f "$qa_dir/env.sh" || ! -f "$qa_dir/snapshot/paper.qa.json" ]]; then
  echo "[qa-run] .qa/ snapshot missing; run scripts/qa-sync.sh first." >&2
  exit 1
fi

# shellcheck disable=SC1090
source "$qa_dir/env.sh"

# Ensure local TimescaleDB container is running
docker start "${QA_CONTAINER:-nivra-history-db}" >/dev/null 2>&1 || true

# Build debug binaries if missing or stale
cargo build --workspace --bins --locked

echo "=== [QA 1/2] Real-DB 5-arena Validate + Library Registration Smoke ==="
"$repo_root/target/debug/nivra-tools" qa-smoke --qa-dir "$qa_dir"

echo "=== [QA 2/2] Real-DB option_backtest Uncached vs Warm-Cache Parity ==="
tmp_parity="$(mktemp -d)"
trap 'rm -rf "$tmp_parity"' EXIT

NIVRA_OPTION_BACKTEST_CACHE_DIR=off "$repo_root/target/debug/nivra" option-backtest \
  --config "$qa_dir/snapshot/paper.qa.json" \
  --release nifty_options_minute \
  --from 2025-01-01 --to 2025-12-31 \
  --slot open \
  --strategy "$repo_root/strategies/nifty_open_trend_drive.luau" \
  --params "$repo_root/strategies/nifty_open_trend_drive.params.json" \
  --output "$tmp_parity/uncached.json" >/dev/null

# First pass populates cache (if absent), second pass exercises warm cache
NIVRA_OPTION_BACKTEST_CACHE_DIR="$qa_dir/option-backtest-cache" "$repo_root/target/debug/nivra" option-backtest \
  --config "$qa_dir/snapshot/paper.qa.json" \
  --release nifty_options_minute \
  --from 2025-01-01 --to 2025-12-31 \
  --slot open \
  --strategy "$repo_root/strategies/nifty_open_trend_drive.luau" \
  --params "$repo_root/strategies/nifty_open_trend_drive.params.json" \
  --output "$tmp_parity/cached_cold.json" >/dev/null

NIVRA_OPTION_BACKTEST_CACHE_DIR="$qa_dir/option-backtest-cache" "$repo_root/target/debug/nivra" option-backtest \
  --config "$qa_dir/snapshot/paper.qa.json" \
  --release nifty_options_minute \
  --from 2025-01-01 --to 2025-12-31 \
  --slot open \
  --strategy "$repo_root/strategies/nifty_open_trend_drive.luau" \
  --params "$repo_root/strategies/nifty_open_trend_drive.params.json" \
  --output "$tmp_parity/cached_warm.json" >/dev/null

python3 - "$tmp_parity/uncached.json" "$tmp_parity/cached_cold.json" "$tmp_parity/cached_warm.json" <<'PY'
import json, sys

def load(path):
    d = json.loads(open(path).read())
    rt = d.pop("runtime_ms", None)
    return d, rt

base, rt_off = load(sys.argv[1])
cold, rt_cold = load(sys.argv[2])
warm, rt_warm = load(sys.argv[3])

assert base == cold, "option_backtest uncached vs cold-cache output mismatch!"
assert base == warm, "option_backtest uncached vs warm-cache output mismatch!"
n = base["normal_spread"]
dbl = base["double_spread"]
print(
    f"[qa-run] option_backtest parity EXACT MATCH: "
    f"sessions={base['sessions']['run']} trades={n['trades']} "
    f"normal_pnl={n['net_pnl']} double_pnl={dbl['net_pnl']} "
    f"(uncached={rt_off}ms, cold={rt_cold}ms, warm={rt_warm}ms)"
)
PY

if ((RUN_FULL)); then
  echo "=== [QA FULL] Shipped Option Strategies Loaded-Releases Test ==="
  TMPDIR=/tmp cargo test --locked -p nivra-research shipped_option_strategies_backtest_loaded_releases -- --ignored --nocapture
fi

if ((RUN_TLA)); then
  if [[ -z "${TLA2TOOLS:-}" || ! -f "${TLA2TOOLS:-}" ]]; then
    echo "[qa-run] --tla requested but TLA2TOOLS is not set to a valid tla2tools.jar" >&2
    exit 1
  fi
  echo "=== [QA TLA+] Running TLC models ==="
  proof="$(mktemp -d)"
  trap 'rm -rf "$tmp_parity" "$proof"' EXIT
  "$repo_root/verification/research/check.sh"
  shopt -s nullglob
  for model in "$repo_root"/.agents/skills/*/model/*.tla; do
    [[ -f "$repo_root/verification/research/${model##*/}" ]] && continue
    cp "$model" "${model%.tla}.cfg" "$proof/"
  done
  for cfg in "$proof"/*.cfg; do
    base="$(basename "$cfg" .cfg)"
    echo "[qa-run] TLC $base"
    (cd "$proof" && java -Xmx2g -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC -workers 2 -config "$base.cfg" "$base.tla" >/dev/null)
  done
  echo "[qa-run] All TLA+ models passed."
fi

echo "[qa-run] ALL QA CHECKS PASSED."
