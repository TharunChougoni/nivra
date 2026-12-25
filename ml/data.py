"""TimescaleDB readers and Nivra's exact Explore/Validate instrument split.

Credentials are resolved from the environment or the git-ignored ``.qa/``
directory.  Nothing in this module prints, logs or embeds a URL password.
Heavy dependencies (pandas, psycopg) are imported lazily so the pure
``InstrumentSplit`` test can run with the Python standard library alone.
"""
from __future__ import annotations

import hashlib
import io
import os
import re
import urllib.parse
from dataclasses import dataclass
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Iterable, Iterator, Sequence

REPO_ROOT = Path(__file__).resolve().parents[1]
IST = timezone(timedelta(hours=5, minutes=30))

DEFAULT_SWING_FROM = "2016-01-01"
DEFAULT_SWING_TO = "2026-01-02"
DEFAULT_OPTIONS_FROM = "2021-05-24"
DEFAULT_OPTIONS_TO = "2026-01-02"
DEFAULT_INTRADAY_FROM = "2026-01-02"
DEFAULT_INTRADAY_TO = "2026-10-04"

_RELEASE_NAME_RE = re.compile(r"^[a-z0-9_]{1,64}$")


@dataclass(frozen=True)
class InstrumentSplit:
    """Bit-for-bit Python copy of ``nivra_core::research::InstrumentSplit``.

    Rust folds the SHA-256 digest bytes with ``(r * 256 + byte) % 10`` and
    admits Explore keys whose bucket is below ``explore_mod``.  The default is
    salt ``"nivra"`` and 70/30 Explore/Validate (``explore_mod = 7``).
    """

    salt: str = "nivra"
    explore_mod: int = 7

    def __post_init__(self) -> None:
        if not (1 <= int(self.explore_mod) < 10):
            raise ValueError("instrument_split_invalid")

    def bucket(self, instrument_key: str) -> int:
        digest = hashlib.sha256(
            f"{self.salt}:{instrument_key}".encode("utf-8")
        ).digest()
        bucket = 0
        for byte in digest:
            bucket = (bucket * 256 + byte) % 10
        return bucket

    def is_explore(self, instrument_key: str) -> bool:
        return self.bucket(instrument_key) < self.explore_mod

    def admits(self, tier: str, instrument_key: str) -> bool:
        tier_norm = tier.lower()
        if tier_norm not in {"explore", "validate"}:
            raise ValueError("instrument_split_tier_invalid")
        return self.is_explore(instrument_key) == (tier_norm == "explore")

    def iter_explore(self, keys: Iterable[str]) -> Iterator[str]:
        return (key for key in keys if self.is_explore(key))


DEFAULT_SPLIT = InstrumentSplit()


def parse_date(value: str | date | datetime) -> date:
    if isinstance(value, datetime):
        return value.date()
    if isinstance(value, date):
        return value
    return datetime.strptime(str(value), "%Y-%m-%d").date()


def ist_midnight_ms(day: date) -> int:
    return int(
        datetime(day.year, day.month, day.day, tzinfo=IST).timestamp() * 1000
    )


def ist_date_from_ms(bar_ms: int) -> date:
    return datetime.fromtimestamp(bar_ms / 1000.0, tz=IST).date()


def ist_minute_from_ms(bar_ms: int) -> int:
    local = datetime.fromtimestamp(bar_ms / 1000.0, tz=IST)
    return local.hour * 60 + local.minute


# ---------------------------------------------------------------------------
# Connection helpers (never reveal credentials in errors or logs)
# ---------------------------------------------------------------------------


def _parse_env_file(path: Path) -> dict[str, str]:
    values: dict[str, str] = {}
    if not path.is_file():
        return values
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        match = re.match(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$", line)
        if not match:
            continue
        key, value = match.group(1), match.group(2).strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in {"'", '"'}:
            value = value[1:-1]
        values[key] = value
    return values


def _with_password(url: str, password: str) -> str:
    parts = urllib.parse.urlsplit(url)
    if not parts.scheme or not parts.hostname:
        raise RuntimeError("ml_database_url_missing")
    userinfo = parts.username or "postgres"
    userinfo = f"{urllib.parse.quote(userinfo, safe='')}:{urllib.parse.quote(password, safe='')}"
    host = parts.hostname
    netloc = f"{userinfo}@{host}"
    if parts.port is not None:
        netloc += f":{parts.port}"
    return urllib.parse.urlunsplit(
        (parts.scheme, netloc, parts.path, parts.query, parts.fragment)
    )


def resolve_database_url(qa_dir: str | Path | None = None) -> str:
    """Resolve the local TimescaleDB URL without printing any credential."""
    env_url = os.environ.get("NIVRA_RESEARCH_HISTORY_TEST_URL")
    if env_url:
        return env_url

    qa = Path(qa_dir) if qa_dir is not None else Path(
        os.environ.get("NIVRA_QA_DIR", str(REPO_ROOT / ".qa"))
    )
    env_values = _parse_env_file(qa / "env.sh")
    url = env_values.get("NIVRA_RESEARCH_HISTORY_TEST_URL")
    if url:
        return url

    base_url = env_values.get("NIVRA_QA_ARCHIVE_URL") or os.environ.get(
        "NIVRA_QA_ARCHIVE_URL"
    )
    if not base_url:
        url_file = qa / "archive.url"
        if url_file.is_file():
            base_url = url_file.read_text(encoding="utf-8").strip()
    if not base_url:
        raise RuntimeError("ml_database_url_missing")

    password = os.environ.get("NIVRA_QA_ARCHIVE_PASSWORD")
    password_file = env_values.get("NIVRA_QA_ARCHIVE_PASSWORD_FILE")
    if not password and password_file:
        candidate = Path(password_file)
        if candidate.is_file():
            password = candidate.read_text(encoding="utf-8").strip()
    if not password:
        candidate = qa / "archive.password"
        if candidate.is_file():
            password = candidate.read_text(encoding="utf-8").strip()
    if not password:
        raise RuntimeError("ml_database_password_missing")
    return _with_password(base_url, password)


def connect(
    url: str | None = None,
    qa_dir: str | Path | None = None,
    read_only: bool = True,
    statement_timeout_ms: int = 600_000,
):
    """Open a psycopg connection.  Read-only by default."""
    try:
        import psycopg
    except ImportError as exc:  # pragma: no cover - environment specific
        raise RuntimeError("ml_psycopg_missing") from exc
    target = url or resolve_database_url(qa_dir)
    conn = psycopg.connect(target, connect_timeout=10)
    conn.autocommit = True
    if read_only:
        with conn.cursor() as cur:
            cur.execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
    with conn.cursor() as cur:
        cur.execute(f"SET statement_timeout = {int(statement_timeout_ms)}")
    return conn


def _sql_str(value: str) -> str:
    if "\x00" in value:
        raise ValueError("ml_sql_literal_invalid")
    return "'" + value.replace("'", "''") + "'"


def _sql_ints(values: Sequence[int]) -> str:
    return "ARRAY[" + ",".join(str(int(v)) for v in values) + "]::integer[]"


def _query_rows(conn, sql: str, params: Sequence[Any] | None = None):
    with conn.cursor() as cur:
        cur.execute(sql, params or ())
        if cur.description is None:
            return [], []
        columns = [desc.name for desc in cur.description]
        rows = cur.fetchall()
    return rows, columns


def _fetch_df(conn, sql: str, params: Sequence[Any] | None = None):
    import pandas as pd

    rows, columns = _query_rows(conn, sql, params)
    return pd.DataFrame.from_records(rows, columns=columns)


def _copy_to_df(conn, select_sql: str):
    """Stream a complete SELECT via COPY CSV into pandas without Python rows."""
    import pandas as pd

    buf = io.BytesIO()
    with conn.cursor() as cur:
        with cur.copy(f"COPY ({select_sql}) TO STDOUT WITH CSV HEADER") as cp:
            for chunk in cp:
                buf.write(bytes(chunk))
    buf.seek(0)
    if buf.getbuffer().nbytes <= 2:
        return pd.DataFrame()
    return pd.read_csv(buf, na_values=[""], keep_default_na=True)


def resolve_release_id(conn, release_name: str, unit: str | None = None) -> int:
    if not _RELEASE_NAME_RE.match(release_name):
        raise ValueError("research_history_release_invalid")
    rows, _ = _query_rows(
        conn,
        "SELECT r.release_id, r.complete, r.manifest->>'unit' "
        "FROM research_history.releases r "
        "JOIN research_history.active_releases a ON a.release_id = r.release_id "
        "WHERE a.name = %s",
        (release_name,),
    )
    if not rows:
        raise RuntimeError("research_history_release_missing")
    release_id, complete, release_unit = rows[0]
    if not complete:
        raise RuntimeError("research_history_release_incomplete")
    if unit is not None and release_unit != unit:
        raise RuntimeError("research_history_release_unit_mismatch")
    return int(release_id)


# ---------------------------------------------------------------------------
# Swing daily bars
# ---------------------------------------------------------------------------


def load_swing_daily(
    conn,
    from_date: str | date,
    to_date: str | date,
    explore_only: bool = True,
    release_name: str = "nse_daily",
    split: InstrumentSplit | None = None,
    adjust_actions: bool = True,
):
    """Load ``research_history.daily_bars`` as a long rupees OHLCV frame.

    Columns: ``instrument_key, day, open, high, low, close, volume``.  Prices
    are restated onto the window's last session using recorded splits/bonuses
    inside the window, matching Nivra's daily-bar reader.  When
    ``explore_only`` is true only the 70% Explore instrument split is kept.
    """
    import numpy as np
    import pandas as pd

    frm = parse_date(from_date)
    to = parse_date(to_date)
    if frm > to:
        raise ValueError("ml_date_range_invalid")
    split = split or DEFAULT_SPLIT
    release_id = resolve_release_id(conn, release_name, unit="day")

    select = f"""
        SELECT i.key AS instrument_key, b.day,
               b.o AS open, b.h AS high, b.l AS low, b.c AS close, b.volume
        FROM research_history.daily_bars b
        JOIN research_history.instruments i
          ON i.release_id = b.release_id AND i.instrument_id = b.instrument_id
        WHERE b.release_id = {release_id}
          AND b.day BETWEEN DATE {_sql_str(frm.isoformat())} AND DATE {_sql_str(to.isoformat())}
        ORDER BY b.day, i.key COLLATE "C"
    """
    df = _copy_to_df(conn, select)
    if df.empty:
        return pd.DataFrame(
            columns=["instrument_key", "day", "open", "high", "low", "close", "volume"]
        )
    df["day"] = pd.to_datetime(df["day"]).dt.normalize()
    for col in ("open", "high", "low", "close", "volume"):
        df[col] = pd.to_numeric(df[col], errors="coerce")
    df = df.dropna(subset=["open", "high", "low", "close"])
    df = df[(df["open"] > 0) & (df["high"] > 0) & (df["low"] > 0) & (df["close"] > 0)]

    if explore_only:
        keys = df["instrument_key"].drop_duplicates().tolist()
        keep = {key for key in split.iter_explore(keys)}
        df = df[df["instrument_key"].isin(keep)]

    if adjust_actions and not df.empty:
        actions = _fetch_df(
            conn,
            "SELECT i.key AS instrument_key, a.ex_date, a.kind, "
            "       a.shares_before, a.shares_after "
            "FROM research_history.corporate_actions a "
            "JOIN research_history.instruments i "
            "  ON i.release_id = a.release_id AND i.instrument_id = a.instrument_id "
            "WHERE a.release_id = %s AND a.ex_date BETWEEN %s AND %s "
            "ORDER BY a.ex_date, i.key",
            (release_id, frm, to),
        )
        if not actions.empty:
            actions["ex_date"] = pd.to_datetime(actions["ex_date"]).dt.normalize()
            price_cols = ["open", "high", "low", "close"]
            for _, action in actions.iterrows():
                before = int(action["shares_before"])
                after = int(action["shares_after"])
                if before <= 0 or after <= 0 or before == after:
                    continue
                mask = (df["instrument_key"] == action["instrument_key"]) & (
                    df["day"] < action["ex_date"]
                )
                if not mask.any():
                    continue
                for col in price_cols:
                    vals = df.loc[mask, col].to_numpy(dtype=np.int64)
                    df.loc[mask, col] = (vals * before + after // 2) // after

    for col in ("open", "high", "low", "close"):
        df[col] = df[col].astype("float64") / 100.0
    df["volume"] = df["volume"].astype("int64")
    df["instrument_key"] = df["instrument_key"].astype(str)
    df = df.sort_values(["instrument_key", "day"]).reset_index(drop=True)
    return df[["instrument_key", "day", "open", "high", "low", "close", "volume"]]


# ---------------------------------------------------------------------------
# Options minute bars
# ---------------------------------------------------------------------------


def load_options_minute(
    conn,
    release_name: str,
    from_date: str | date,
    to_date: str | date,
    underlying: str = "NIFTY",
    max_strikes: int = 3,
    max_sessions: int | None = None,
    warmup_days: int = 60,
):
    """Load Nifty index and option minute bars for nearest usable expiries.

    Returns a dict with:
      ``sessions``       (session, expiry, lot_size)
      ``index_minute``   (session, bar_ms, minute, open, high, low, close)
      ``contracts``      (contract_id, expiry, strike, option_type)
      ``option_minute``  (session, expiry, contract_id, option_type, strike,
                          bar_ms, minute, open, high, low, close, volume, oi)
    Prices and strikes are rupees.  Only usable sessions and the nearest usable
    expiry per session are loaded, and contracts are restricted to
    ``max_strikes`` strikes either side of the session's ATM strike.
    """
    import numpy as np
    import pandas as pd

    frm = parse_date(from_date)
    to = parse_date(to_date)
    if frm > to:
        raise ValueError("ml_date_range_invalid")
    release_id = resolve_release_id(conn, release_name, unit="minute")
    if underlying != "NIFTY" and not re.match(r"^[A-Z0-9]{1,32}$", underlying):
        raise ValueError("research_history_underlying_invalid")

    sessions_raw = _fetch_df(
        conn,
        "SELECT s.session, s.expiry, l.lot_size "
        "FROM research_history.option_sessions s "
        "LEFT JOIN research_history.option_lots l "
        "  ON l.release_id = s.release_id AND l.underlying = s.underlying "
        " AND l.session = s.session AND l.expiry = s.expiry "
        "WHERE s.release_id = %s AND s.underlying = %s AND s.usable "
        "  AND s.session BETWEEN %s AND %s "
        "ORDER BY s.session, s.expiry",
        (release_id, underlying, frm, to),
    )
    if sessions_raw.empty:
        return {
            "sessions": pd.DataFrame(),
            "index_minute": pd.DataFrame(),
            "contracts": pd.DataFrame(),
            "option_minute": pd.DataFrame(),
            "underlying": underlying,
            "release_id": release_id,
        }
    sessions_raw["session"] = pd.to_datetime(sessions_raw["session"]).dt.date
    sessions_raw["expiry"] = pd.to_datetime(sessions_raw["expiry"]).dt.date
    # Nearest usable expiry per session, matching option_backtest.
    sessions = (
        sessions_raw.sort_values(["session", "expiry"])
        .drop_duplicates(subset=["session"], keep="first")
        .reset_index(drop=True)
    )
    sessions = sessions[sessions["lot_size"].notna()].copy()
    sessions["lot_size"] = sessions["lot_size"].astype("int64")
    if max_sessions is not None and max_sessions > 0:
        sessions = sessions.tail(int(max_sessions)).reset_index(drop=True)
    if sessions.empty:
        return {
            "sessions": sessions,
            "index_minute": pd.DataFrame(),
            "contracts": pd.DataFrame(),
            "option_minute": pd.DataFrame(),
            "underlying": underlying,
            "release_id": release_id,
        }

    requested_sessions = sorted(sessions["session"].unique())
    index_start = min(requested_sessions) - timedelta(days=int(warmup_days))
    index_start_ms = ist_midnight_ms(index_start)
    index_end_ms = ist_midnight_ms(max(requested_sessions) + timedelta(days=1))
    index_df = _copy_to_df(
        conn,
        f"""
        SELECT bar_ms, o AS open, h AS high, l AS low, c AS close
        FROM research_history.index_minute_bars
        WHERE release_id = {release_id}
          AND underlying = {_sql_str(underlying)}
          AND bar_ms >= {index_start_ms} AND bar_ms < {index_end_ms}
        ORDER BY bar_ms
        """,
    )
    if index_df.empty:
        return {
            "sessions": sessions,
            "index_minute": pd.DataFrame(),
            "contracts": pd.DataFrame(),
            "option_minute": pd.DataFrame(),
            "underlying": underlying,
            "release_id": release_id,
        }
    index_df["bar_ms"] = index_df["bar_ms"].astype("int64")
    index_df["minute"] = index_df["bar_ms"].map(ist_minute_from_ms).astype("int32")
    index_df["session"] = index_df["bar_ms"].map(ist_date_from_ms)
    for col in ("open", "high", "low", "close"):
        index_df[col] = pd.to_numeric(index_df[col], errors="coerce") / 100.0

    # First observed close of each session is the ATM reference.
    first_bar = (
        index_df.sort_values(["session", "bar_ms"])
        .drop_duplicates(subset=["session"], keep="first")
        .set_index("session")["close"]
    )
    session_spot = {}
    for row in sessions.itertuples(index=False):
        spot = first_bar.get(row.session)
        if spot is not None and np.isfinite(spot) and spot > 0:
            session_spot[row.session] = float(spot)
    sessions = sessions[sessions["session"].isin(session_spot)].reset_index(drop=True)
    if sessions.empty:
        return {
            "sessions": sessions,
            "index_minute": index_df,
            "contracts": pd.DataFrame(),
            "option_minute": pd.DataFrame(),
            "underlying": underlying,
            "release_id": release_id,
        }

    expiries = sorted({exp for exp in sessions["expiry"]})
    expiry_sql = "ARRAY[" + ",".join(
        "DATE " + _sql_str(exp.isoformat()) for exp in expiries
    ) + "]::date[]"
    contracts_all = _copy_to_df(
        conn,
        f"""
        SELECT contract_id, expiry, strike_paise, option_type
        FROM research_history.option_contracts
        WHERE release_id = {release_id}
          AND underlying = {_sql_str(underlying)}
          AND expiry = ANY({expiry_sql})
        ORDER BY expiry, strike_paise, option_type
        """,
    )
    if contracts_all.empty:
        return {
            "sessions": sessions,
            "index_minute": index_df,
            "contracts": pd.DataFrame(),
            "option_minute": pd.DataFrame(),
            "underlying": underlying,
            "release_id": release_id,
        }
    contracts_all["contract_id"] = contracts_all["contract_id"].astype("int64")
    contracts_all["expiry"] = pd.to_datetime(contracts_all["expiry"]).dt.date
    contracts_all["strike"] = (
        pd.to_numeric(contracts_all["strike_paise"], errors="coerce") / 100.0
    )
    contracts_all["option_type"] = contracts_all["option_type"].astype(str)

    by_expiry: dict[date, pd.DataFrame] = {
        exp: group.sort_values(["strike", "option_type"]).reset_index(drop=True)
        for exp, group in contracts_all.groupby("expiry", sort=False)
    }
    selected_pairs: list[tuple[date, date, int]] = []
    for row in sessions.itertuples(index=False):
        chain = by_expiry.get(row.expiry)
        if chain is None or chain.empty:
            continue
        strikes = sorted(chain["strike"].unique().tolist())
        spot = session_spot[row.session]
        atm_idx = int(np.argmin([abs(s - spot) for s in strikes]))
        lo = max(0, atm_idx - int(max_strikes))
        hi = min(len(strikes), atm_idx + int(max_strikes) + 1)
        allowed = set(strikes[lo:hi])
        chosen = chain[chain["strike"].isin(allowed)]
        for contract_id in chosen["contract_id"].tolist():
            selected_pairs.append((row.session, row.expiry, int(contract_id)))
    if not selected_pairs:
        return {
            "sessions": sessions,
            "index_minute": index_df,
            "contracts": contracts_all,
            "option_minute": pd.DataFrame(),
            "underlying": underlying,
            "release_id": release_id,
        }

    pair_df = pd.DataFrame(
        selected_pairs, columns=["session", "expiry", "contract_id"]
    ).drop_duplicates()
    contract_ids = sorted(pair_df["contract_id"].unique().tolist())
    option_start_ms = ist_midnight_ms(min(requested_sessions))
    option_end_ms = ist_midnight_ms(max(requested_sessions) + timedelta(days=1))
    chunks = []
    chunk_size = 2000
    for start in range(0, len(contract_ids), chunk_size):
        ids = contract_ids[start : start + chunk_size]
        part = _copy_to_df(
            conn,
            f"""
            SELECT contract_id, bar_ms, o AS open, h AS high, l AS low,
                   c AS close, volume, oi
            FROM research_history.option_minute_bars
            WHERE release_id = {release_id}
              AND contract_id = ANY({_sql_ints(ids)})
              AND bar_ms >= {option_start_ms} AND bar_ms < {option_end_ms}
            ORDER BY bar_ms, contract_id
            """,
        )
        if not part.empty:
            chunks.append(part)
    if not chunks:
        option_minute = pd.DataFrame()
    else:
        option_minute = pd.concat(chunks, ignore_index=True)
        option_minute["contract_id"] = option_minute["contract_id"].astype("int64")
        option_minute["bar_ms"] = option_minute["bar_ms"].astype("int64")
        option_minute["minute"] = option_minute["bar_ms"].map(ist_minute_from_ms).astype(
            "int32"
        )
        option_minute["session"] = option_minute["bar_ms"].map(ist_date_from_ms)
        meta = contracts_all[
            ["contract_id", "expiry", "strike", "option_type"]
        ].drop_duplicates(subset=["contract_id"])
        option_minute = option_minute.merge(meta, on="contract_id", how="inner")
        option_minute = option_minute.merge(
            pair_df, on=["session", "expiry", "contract_id"], how="inner"
        )
        option_minute = option_minute.merge(
            sessions[["session", "expiry", "lot_size"]],
            on=["session", "expiry"],
            how="inner",
        )
        for col in ("open", "high", "low", "close"):
            option_minute[col] = (
                pd.to_numeric(option_minute[col], errors="coerce") / 100.0
            )
        option_minute["volume"] = pd.to_numeric(
            option_minute["volume"], errors="coerce"
        ).fillna(0).astype("int64")
        option_minute["oi"] = pd.to_numeric(option_minute["oi"], errors="coerce")
        option_minute = option_minute[
            [
                "session",
                "expiry",
                "contract_id",
                "option_type",
                "strike",
                "lot_size",
                "bar_ms",
                "minute",
                "open",
                "high",
                "low",
                "close",
                "volume",
                "oi",
            ]
        ].sort_values(["session", "expiry", "bar_ms", "contract_id"]).reset_index(drop=True)

    kept_contract_ids = set(
        option_minute["contract_id"].unique().tolist()
    ) if not option_minute.empty else set()
    contracts = contracts_all[
        contracts_all["contract_id"].isin(kept_contract_ids)
    ].reset_index(drop=True)
    return {
        "sessions": sessions.sort_values(["session", "expiry"]).reset_index(drop=True),
        "index_minute": index_df.sort_values(["session", "bar_ms"]).reset_index(drop=True),
        "contracts": contracts[
            ["contract_id", "expiry", "strike", "option_type"]
        ].reset_index(drop=True),
        "option_minute": option_minute,
        "underlying": underlying,
        "release_id": release_id,
        "from_date": frm,
        "to_date": to,
    }


# ---------------------------------------------------------------------------
# Intraday cash minute bars
# ---------------------------------------------------------------------------


def load_intraday_minute(
    conn,
    from_date: str | date,
    to_date: str | date,
    explore_only: bool = True,
    top_n: int = 50,
    split: InstrumentSplit | None = None,
    warmup_days: int = 120,
    max_sessions: int | None = None,
):
    """Load prior-day top-N liquid NSE cash minute bars plus daily context.

    The top-N universe for each session is ranked from the previous trading
    day's ``close * volume`` turnover (ties by key ascending), and filtered by
    the Explore instrument split before taking the top N, matching
    ``minute_replay``.  Prices are rupees.

    Returns a dict with ``minute_bars`` (instrument_key, session, bar_ms,
    minute, open, high, low, close, volume), ``daily_bars`` (previous context
    including warm-up) and ``selected`` (session, instrument_key, rank,
    turnover).
    """
    import numpy as np
    import pandas as pd

    frm = parse_date(from_date)
    to = parse_date(to_date)
    if frm > to:
        raise ValueError("ml_date_range_invalid")
    split = split or DEFAULT_SPLIT
    start_ms = ist_midnight_ms(frm)
    end_ms = ist_midnight_ms(to + timedelta(days=1))

    sessions_df = _fetch_df(
        conn,
        "SELECT DISTINCT "
        "  (to_timestamp(bar_ms / 1000.0) AT TIME ZONE 'Asia/Kolkata')::date AS session "
        "FROM public.minute_bars "
        "WHERE bar_ms >= %s AND bar_ms < %s ORDER BY session",
        (start_ms, end_ms),
    )
    if sessions_df.empty:
        return {
            "minute_bars": pd.DataFrame(),
            "daily_bars": pd.DataFrame(),
            "selected": pd.DataFrame(),
            "sessions": [],
        }
    sessions_df["session"] = pd.to_datetime(sessions_df["session"]).dt.date
    sessions = sessions_df["session"].tolist()
    if max_sessions is not None and max_sessions > 0:
        sessions = sessions[-int(max_sessions) :]
        sessions_df = sessions_df[sessions_df["session"].isin(sessions)].reset_index(drop=True)
    if not sessions:
        return {
            "minute_bars": pd.DataFrame(),
            "daily_bars": pd.DataFrame(),
            "selected": pd.DataFrame(),
            "sessions": [],
        }

    daily_from = min(sessions) - timedelta(days=int(warmup_days))
    daily_df = _copy_to_df(
        conn,
        f"""
        SELECT i.key AS instrument_key, b.day,
               b.o AS open, b.h AS high, b.l AS low, b.c AS close, b.volume
        FROM public.daily_bars b
        JOIN public.instruments i ON i.id = b.instrument_id
        WHERE i.key LIKE 'NSE_EQ|%'
          AND b.day BETWEEN DATE {_sql_str(daily_from.isoformat())}
                        AND DATE {_sql_str(max(sessions).isoformat())}
        ORDER BY b.day, i.key COLLATE "C"
        """,
    )
    if daily_df.empty:
        return {
            "minute_bars": pd.DataFrame(),
            "daily_bars": pd.DataFrame(),
            "selected": pd.DataFrame(),
            "sessions": sessions,
        }
    daily_df["day"] = pd.to_datetime(daily_df["day"]).dt.normalize()
    for col in ("open", "high", "low", "close", "volume"):
        daily_df[col] = pd.to_numeric(daily_df[col], errors="coerce")
    daily_df = daily_df.dropna(subset=["open", "high", "low", "close", "volume"])
    daily_df = daily_df[daily_df["close"] > 0]
    if explore_only:
        keys = daily_df["instrument_key"].drop_duplicates().tolist()
        keep = {key for key in split.iter_explore(keys)}
        daily_df = daily_df[daily_df["instrument_key"].isin(keep)]
    if daily_df.empty:
        return {
            "minute_bars": pd.DataFrame(),
            "daily_bars": pd.DataFrame(),
            "selected": pd.DataFrame(),
            "sessions": sessions,
        }

    # Map sessions to prior trading day present in daily bars.
    available_days = sorted(daily_df["day"].dt.date.unique().tolist())
    day_groups = {
        day: group for day, group in daily_df.groupby(daily_df["day"].dt.date, sort=False)
    }
    selected_rows = []
    selected_pairs: set[tuple[date, str]] = set()
    for session in sessions:
        prior = [day for day in available_days if day < session]
        if not prior:
            continue
        prior_day = prior[-1]
        group = day_groups[prior_day]
        ranked = group.assign(
            turnover=group["close"] * group["volume"]
        ).sort_values(
            ["turnover", "instrument_key"], ascending=[False, True]
        )
        chosen = ranked.head(int(top_n))
        for rank, row in enumerate(chosen.itertuples(index=False), start=1):
            selected_rows.append(
                {
                    "session": session,
                    "instrument_key": row.instrument_key,
                    "rank": rank,
                    "turnover": float(row.turnover),
                }
            )
            selected_pairs.add((session, row.instrument_key))
    selected = pd.DataFrame(
        selected_rows,
        columns=["session", "instrument_key", "rank", "turnover"],
    )
    if selected.empty:
        return {
            "minute_bars": pd.DataFrame(),
            "daily_bars": daily_df,
            "selected": selected,
            "sessions": sessions,
        }

    selected_keys = sorted(selected["instrument_key"].unique().tolist())
    key_array = "ARRAY[" + ",".join(_sql_str(k) for k in selected_keys) + "]::text[]"
    minute_start_ms = ist_midnight_ms(min(sessions))
    minute_end_ms = ist_midnight_ms(max(sessions) + timedelta(days=1))
    minute_df = _copy_to_df(
        conn,
        f"""
        SELECT i.key AS instrument_key, m.bar_ms, m.o AS open, m.h AS high,
               m.l AS low, m.c AS close, m.volume
        FROM public.minute_bars m
        JOIN public.instruments i ON i.id = m.instrument_id
        WHERE i.key = ANY({key_array})
          AND m.bar_ms >= {minute_start_ms} AND m.bar_ms < {minute_end_ms}
        ORDER BY m.bar_ms, i.key COLLATE "C"
        """,
    )
    if minute_df.empty:
        return {
            "minute_bars": pd.DataFrame(),
            "daily_bars": daily_df[daily_df["instrument_key"].isin(selected_keys)].reset_index(drop=True),
            "selected": selected,
            "sessions": sessions,
        }
    minute_df["bar_ms"] = minute_df["bar_ms"].astype("int64")
    minute_df["minute"] = minute_df["bar_ms"].map(ist_minute_from_ms).astype("int32")
    minute_df["session"] = minute_df["bar_ms"].map(ist_date_from_ms)
    for col in ("open", "high", "low", "close"):
        minute_df[col] = pd.to_numeric(minute_df[col], errors="coerce") / 100.0
    minute_df["volume"] = pd.to_numeric(minute_df["volume"], errors="coerce").astype("int64")
    keep_index = pd.MultiIndex.from_arrays(
        [minute_df["session"], minute_df["instrument_key"]]
    )
    pair_index = pd.MultiIndex.from_tuples(list(selected_pairs))
    minute_df = minute_df[keep_index.isin(pair_index)].reset_index(drop=True)
    minute_df = minute_df[
        [
            "instrument_key",
            "session",
            "bar_ms",
            "minute",
            "open",
            "high",
            "low",
            "close",
            "volume",
        ]
    ].sort_values(["session", "instrument_key", "bar_ms"]).reset_index(drop=True)

    daily_out = daily_df[
        daily_df["instrument_key"].isin(selected_keys)
    ].copy()
    for col in ("open", "high", "low", "close"):
        daily_out[col] = daily_out[col] / 100.0
    daily_out = daily_out.sort_values(["instrument_key", "day"]).reset_index(drop=True)
    return {
        "minute_bars": minute_df,
        "daily_bars": daily_out,
        "selected": selected,
        "sessions": sessions,
    }
