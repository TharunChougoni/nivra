#!/usr/bin/env bash
# Sync a sanitized production-like QA snapshot into git-ignored `.qa/` and
# populate the local TimescaleDB Docker container (`nivra-history-db`).
#
# Never hardcodes host inventory or secrets: pass --ssh-target / --ssh-key /
# --remote-config or place them in git-ignored `.qa/source.env`.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
qa_dir="$repo_root/.qa"
mkdir -p "$qa_dir/snapshot" "$qa_dir/runs" "$qa_dir/option-backtest-cache"

# Optional git-ignored host source config (never committed)
if [[ -f "$qa_dir/source.env" ]]; then
  # shellcheck disable=SC1090
  source "$qa_dir/source.env"
fi

QA_CONTAINER="${QA_CONTAINER:-nivra-history-db}"
QA_DB_PORT="${QA_DB_PORT:-55441}"
QA_DB_NAME="${QA_DB_NAME:-nivra_history}"
QA_DB_USER="${QA_DB_USER:-postgres}"
QA_SSH_TARGET="${QA_SSH_TARGET:-}"
QA_SSH_KEY="${QA_SSH_KEY:-}"
QA_REMOTE_PAPER_CONFIG="${QA_REMOTE_PAPER_CONFIG:-~/.config/nivra/paper/paper.json}"
SYNC_PUBLIC_DB=1
SYNC_SNAPSHOT=1

usage() {
  cat <<'EOF'
Usage: scripts/qa-sync.sh [options]
  --ssh-target USER@HOST       SSH target for the paper host (or QA_SSH_TARGET in .qa/source.env)
  --ssh-key PATH               SSH private key path (or QA_SSH_KEY in .qa/source.env)
  --remote-config PATH         Remote paper.json path (default: ~/.config/nivra/paper/paper.json)
  --skip-db                    Skip syncing public.* market tables into local TimescaleDB
  --skip-snapshot              Skip syncing SQLite/library/paper.qa.json snapshot
EOF
}

while (($#)); do
  case "$1" in
    --ssh-target) QA_SSH_TARGET="$2"; shift 2 ;;
    --ssh-key) QA_SSH_KEY="$2"; shift 2 ;;
    --remote-config) QA_REMOTE_PAPER_CONFIG="$2"; shift 2 ;;
    --skip-db) SYNC_PUBLIC_DB=0; shift ;;
    --skip-snapshot) SYNC_SNAPSHOT=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown option: $1" >&2; usage; exit 1 ;;
  esac
done

# 1. Ensure local TimescaleDB container is running and capture its password cleanly.
if ! docker inspect "$QA_CONTAINER" >/dev/null 2>&1; then
  pw="$(openssl rand -hex 16)"
  docker run -d \
    --name "$QA_CONTAINER" \
    --restart unless-stopped \
    -e "POSTGRES_PASSWORD=$pw" \
    -e "POSTGRES_DB=$QA_DB_NAME" \
    -p "127.0.0.1:${QA_DB_PORT}:5432" \
    -v nivra-history-pg:/var/lib/postgresql \
    timescale/timescaledb:2.32.1-pg18 >/dev/null
else
  docker start "$QA_CONTAINER" >/dev/null
  pw="$(docker inspect "$QA_CONTAINER" --format '{{range .Config.Env}}{{println .}}{{end}}' | sed -n 's/^POSTGRES_PASSWORD=//p' | head -n1)"
fi

if [[ -z "${pw:-}" ]]; then
  echo "could not determine POSTGRES_PASSWORD for $QA_CONTAINER" >&2
  exit 1
fi

# Wait for Postgres readiness
for _ in $(seq 1 30); do
  if docker exec "$QA_CONTAINER" pg_isready -U "$QA_DB_USER" -d "$QA_DB_NAME" >/dev/null 2>&1; then
    break
  fi
  sleep 1
done

umask 077
printf '%s\n' "$pw" > "$qa_dir/archive.password"
chmod 600 "$qa_dir/archive.password"
archive_url="postgresql://${QA_DB_USER}@127.0.0.1:${QA_DB_PORT}/${QA_DB_NAME}"
printf '%s\n' "$archive_url" > "$qa_dir/archive.url"
cat > "$qa_dir/env.sh" <<EOF
export NIVRA_QA_DIR="$qa_dir"
export NIVRA_QA_ARCHIVE_URL="$archive_url"
export NIVRA_QA_ARCHIVE_PASSWORD_FILE="$qa_dir/archive.password"
export NIVRA_RESEARCH_HISTORY_TEST_URL="postgresql://${QA_DB_USER}:${pw}@127.0.0.1:${QA_DB_PORT}/${QA_DB_NAME}"
export NIVRA_OPTION_BACKTEST_CACHE_DIR="$qa_dir/option-backtest-cache"
EOF
chmod 600 "$qa_dir/env.sh"
echo "[qa-sync] local TimescaleDB ready: $archive_url"

if [[ -z "$QA_SSH_TARGET" ]]; then
  echo "[qa-sync] QA_SSH_TARGET unset; local DB env written, skipping remote sync."
  exit 0
fi

ssh_opts=(-o BatchMode=yes -o ConnectTimeout=10)
if [[ -n "$QA_SSH_KEY" ]]; then
  ssh_opts+=(-i "$QA_SSH_KEY")
fi

# 2. Sync public.* market tables needed for all 5 arenas (research_history is immutable and already loaded).
if ((SYNC_PUBLIC_DB)); then
  echo "[qa-sync] syncing public market tables (instruments, corporate_actions, daily_bars, minute_bars, session_universes, option_evidence)..."
  remote_copy() {
    local sql="$1"
    local sql_b64
    sql_b64="$(printf '%s' "$sql" | base64 -w0)"
    ssh "${ssh_opts[@]}" "$QA_SSH_TARGET" "python3 - $(printf '%q' "$QA_REMOTE_PAPER_CONFIG") $(printf '%q' "$sql_b64") | zstd -1 -T0" <<'PY' | zstd -d
import base64, json, pathlib, subprocess, sys
cfg = json.loads(pathlib.Path(sys.argv[1]).expanduser().read_text())
ma = cfg["market_archive"]
pw = pathlib.Path(ma["password_file"]).read_text().strip()
sql = base64.b64decode(sys.argv[2]).decode("utf-8")
env = {"PGPASSWORD": pw, "PATH": "/usr/bin:/bin"}
sys.exit(subprocess.call(["psql", ma["url"], "-c", sql], env=env))
PY
  }

  # Clear dependent tables before reloading cleanly
  docker exec "$QA_CONTAINER" psql -U "$QA_DB_USER" -d "$QA_DB_NAME" -v ON_ERROR_STOP=1 -c "
    TRUNCATE TABLE public.corporate_actions, public.daily_bars, public.minute_bars, public.session_universes, public.option_evidence CASCADE;
  " >/dev/null

  # Upsert instruments (preserving existing ids referenced by quote_obs/receipts)
  echo "[qa-sync]   -> public.instruments"
  remote_copy "COPY (SELECT id, key FROM public.instruments ORDER BY id) TO STDOUT BINARY" \
    | docker exec -i "$QA_CONTAINER" psql -U "$QA_DB_USER" -d "$QA_DB_NAME" -v ON_ERROR_STOP=1 -c "
      CREATE TEMP TABLE _inst (LIKE public.instruments);
      COPY _inst (id, key) FROM STDIN BINARY;
      INSERT INTO public.instruments (id, key)
      SELECT id, key FROM _inst
      ON CONFLICT (id) DO NOTHING;
      SELECT setval(pg_get_serial_sequence('public.instruments', 'id'), COALESCE((SELECT max(id) FROM public.instruments), 1));
    " >/dev/null

  # Upsert lightweight receipt headers referenced by daily_bars / minute_bars (skipping multi-GB raw JSON bodies)
  echo "[qa-sync]   -> public.receipts (candle headers only)"
  remote_copy "COPY (
       SELECT r.id, r.kind, r.requested_ms, r.received_ms, r.sha256, ''::bytea AS body
       FROM public.receipts r
       WHERE r.id IN (
         SELECT DISTINCT receipt_id FROM public.daily_bars
         UNION
         SELECT DISTINCT receipt_id FROM public.minute_bars
       )
     ) TO STDOUT BINARY" \
    | docker exec -i "$QA_CONTAINER" psql -U "$QA_DB_USER" -d "$QA_DB_NAME" -v ON_ERROR_STOP=1 -c "
      CREATE TEMP TABLE _rcpt (LIKE public.receipts);
      COPY _rcpt (id, kind, requested_ms, received_ms, sha256, body) FROM STDIN BINARY;
      INSERT INTO public.receipts (id, kind, requested_ms, received_ms, sha256, body)
      SELECT id, kind, requested_ms, received_ms, sha256, body FROM _rcpt
      ON CONFLICT DO NOTHING;
    " >/dev/null

  for spec in \
    "public.corporate_actions|instrument_id, ex_date, kind, ratio_before, ratio_after, amount_paise, source, payload_sha256, recorded_ms" \
    "public.daily_bars|instrument_id, day, o, h, l, c, volume, oi, receipt_id" \
    "public.minute_bars|instrument_id, day, o, h, l, c, volume, oi, receipt_id, bar_ms" \
    "public.session_universes|session, instruments" \
    "public.option_evidence|id, session, at_ms, kind, quotes, missing_quotes, has_spot, body"
  do
    tbl="${spec%%|*}"
    cols="${spec#*|}"
    echo "[qa-sync]   streaming $tbl ..."
    remote_copy "COPY (SELECT $cols FROM $tbl) TO STDOUT BINARY" \
      | docker exec -i "$QA_CONTAINER" psql -U "$QA_DB_USER" -d "$QA_DB_NAME" -v ON_ERROR_STOP=1 \
        -c "COPY $tbl ($cols) FROM STDIN BINARY" >/dev/null
  done
  echo "[qa-sync] public tables synced."
fi

# 3. Sync sanitized SQLite / strategy-library / wide-universe / paper.qa.json snapshot
if ((SYNC_SNAPSHOT)); then
  echo "[qa-sync] snapshotting sanitized paper.qa.json, research.sqlite, strategy-library, wide-universe.json..."
  snap="$qa_dir/snapshot"
  rm -rf "$snap/strategy-library" "$snap/research.sqlite" "$snap/wide-universe.json" "$snap/universe"
  mkdir -p "$snap/strategy-library" "$snap/universe"

  # Dump sanitized paper.qa.json + export remote paths
  meta_json="$(ssh "${ssh_opts[@]}" "$QA_SSH_TARGET" python3 - "$QA_REMOTE_PAPER_CONFIG" <<'PY'
import json, pathlib, sys
cfg = json.loads(pathlib.Path(sys.argv[1]).expanduser().read_text())
print(json.dumps({
    "session": cfg["session"],
    "directory": cfg["directory"],
    "sessions_root": cfg["sessions_root"],
    "cfg": cfg,
}))
PY
)"
  remote_session="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["session"])' "$meta_json")"
  remote_dir="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["directory"])' "$meta_json")"
  remote_sessions_root="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["sessions_root"])' "$meta_json")"

  # Safe online SQLite backup on remote host -> stream locally
  ssh "${ssh_opts[@]}" "$QA_SSH_TARGET" python3 - "$remote_sessions_root/research/research.sqlite" <<'PY' > "$snap/research.sqlite"
import sqlite3, sys, tempfile, pathlib
src = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
with tempfile.NamedTemporaryFile(suffix=".sqlite") as tmp:
    dst = sqlite3.connect(tmp.name)
    src.backup(dst)
    dst.close()
    src.close()
    sys.stdout.buffer.write(pathlib.Path(tmp.name).read_bytes())
PY

  # Copy wide-universe.json + its hash-verified public instrument master files & strategy-library (no secrets)
  ssh "${ssh_opts[@]}" "$QA_SSH_TARGET" "cd $(printf '%q' "$remote_dir") && tar -cf - wide-universe.json NSE_CM_security_*.csv.gz upstox-NSE.json.gz upstox-suspended.json.gz" \
    | tar -C "$snap/universe" -xf -
  ssh "${ssh_opts[@]}" "$QA_SSH_TARGET" tar -C "$remote_sessions_root/strategy-library" -cf - . \
    | tar -C "$snap/strategy-library" -xf -

  # Write sanitized paper.qa.json (strips all broker/webhook/dashboard secrets, points at local Docker DB)
  python3 - "$meta_json" "$qa_dir" "$archive_url" <<'PY'
import json, pathlib, sys
meta = json.loads(sys.argv[1])
qa_dir = pathlib.Path(sys.argv[2])
snap = qa_dir / "snapshot"
cfg = meta["cfg"]
session = meta["session"]

# Sanitize every secret/host path; keep sleeves, costs, planner, autoresearch identical to prod
cfg["directory"] = str(snap / "sessions" / session)
cfg["sessions_root"] = str(snap / "sessions")
cfg["token_file"] = str(snap / "dummy.token")
cfg["dashboard_token_file"] = str(snap / "dummy.dashboard.token")
cfg["read_journal"] = str(snap / "dummy-reads.db")
cfg["read_journal_device"] = 0
cfg["read_journal_inode"] = 0
cfg.pop("alert_webhook_file", None)
cfg.pop("dashboard_public_host", None)
cfg["market_archive"] = {
    "url": sys.argv[3],
    "password_file": str(qa_dir / "archive.password"),
}
planner = cfg.get("planner") or {}
planner.pop("agent", None)
planner.pop("web_tools", None)
rt = planner.get("research_tools") or {}
rt["queue"] = str(snap / "candidate-jobs.sqlite")
rt["stage_root"] = str(snap / "stage")
planner["research_tools"] = rt
cfg["planner"] = planner

(snap / "dummy.token").write_text("qa-dummy-token\n")
(snap / "dummy.dashboard.token").write_text("qa-dummy-dashboard-token\n")
(snap / "paper.qa.json").write_text(json.dumps(cfg, indent=2) + "\n")
print(f"[qa-sync] wrote sanitized {snap / 'paper.qa.json'} (session={session})")
PY
fi

docker exec "$QA_CONTAINER" psql -U "$QA_DB_USER" -d "$QA_DB_NAME" -c "
SELECT 'research_history.releases' AS item, count(*) FROM research_history.releases
UNION ALL SELECT 'public.daily_bars', count(*) FROM public.daily_bars
UNION ALL SELECT 'public.minute_bars', count(*) FROM public.minute_bars
UNION ALL SELECT 'public.quote_obs', count(*) FROM public.quote_obs
UNION ALL SELECT 'public.option_evidence', count(*) FROM public.option_evidence
UNION ALL SELECT 'public.session_universes', count(*) FROM public.session_universes;
"
