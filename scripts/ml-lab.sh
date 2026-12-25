#!/usr/bin/env bash
# Run the Local PC ML Alpha Studio:
#   bootstrap .venv-ml via uv, source .qa/env.sh, start the local
#   TimescaleDB container, then run ml.run_lab.
#
# Example:
#   scripts/ml-lab.sh --sleeve swing --out-dir .qa/ml-runs
#   scripts/ml-lab.sh --sleeve all --out-dir .qa/ml-runs
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

# Local staging credentials/config (git-ignored). Never echo their contents.
if [[ -f "$repo_root/.qa/env.sh" ]]; then
  # shellcheck disable=SC1091
  source "$repo_root/.qa/env.sh"
fi

venv_dir="${ML_VENV_DIR:-$repo_root/.venv-ml}"
if [[ ! -x "$venv_dir/bin/python" ]]; then
  echo "[ml-lab] bootstrapping $venv_dir via uv" >&2
  if command -v uv >/dev/null 2>&1; then
    uv venv "$venv_dir"
    uv pip install --python "$venv_dir/bin/python" -e "$repo_root/ml"
  else
    echo "[ml-lab] uv is required to bootstrap .venv-ml" >&2
    exit 1
  fi
fi

container="${QA_CONTAINER:-nivra-history-db}"
if command -v docker >/dev/null 2>&1; then
  if docker inspect "$container" >/dev/null 2>&1; then
    docker start "$container" >/dev/null 2>&1 || true
  else
    echo "[ml-lab] warning: container $container not found; run scripts/qa-sync.sh first" >&2
  fi
fi

# Ensure strategy-check exists for the automatic export validation.
if [[ -z "${NIVRA_BIN:-}" && ! -x "$repo_root/target/debug/nivra" ]]; then
  echo "[ml-lab] building target/debug/nivra for strategy-check validation" >&2
  cargo build --bin nivra --locked
fi

exec "$venv_dir/bin/python" -m ml.run_lab "$@"
