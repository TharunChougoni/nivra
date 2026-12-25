"""CLI: factor IC screening -> purged triple-barrier meta-labeling -> export.

Usage:
    python -m ml.run_lab --sleeve swing|options|intraday|all --out-dir .qa/ml-runs
"""
from __future__ import annotations

import argparse
import json
import math
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

import numpy as np
import pandas as pd

from . import data as data_mod
from . import export_luau as export_mod
from . import factors as factors_mod
from . import meta_label as meta_mod

REPO_ROOT = Path(__file__).resolve().parents[1]

SWING_PRIMARY_FEATURES = [
    "residual_momentum",
    "vol_managed_momentum",
    "high_52w_proximity",
    "low_volatility",
    "pullback_uptrend",
]


def _sanitize(value: Any) -> Any:
    return meta_mod._sanitize_json(value)


def _write_json(path: Path, value: Any) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(_sanitize(value), indent=2, sort_keys=True, allow_nan=False) + "\n",
        encoding="utf-8",
    )
    return path


def _save_screen_reports(out: Path, sleeve: str, result: factors_mod.ScreenResult) -> None:
    out.mkdir(parents=True, exist_ok=True)
    _write_json(
        out / "factors.json",
        {
            "sleeve": sleeve,
            "summary": result.summary.to_dict(orient="records"),
            "correlation": result.correlation.to_dict(),
            "panel_rows": int(len(result.panel)),
        },
    )
    if not result.correlation.empty:
        result.correlation.to_csv(out / "factor_correlation.csv")


def _resolve_nivra_bin(explicit: str | None = None) -> Path:
    candidate = explicit or os.environ.get("NIVRA_BIN")
    if candidate:
        path = Path(candidate)
        if path.is_file():
            return path
        raise RuntimeError(f"ml_nivra_binary_missing:{path}")
    path = REPO_ROOT / "target" / "debug" / "nivra"
    if path.is_file():
        return path
    raise RuntimeError(f"ml_nivra_binary_missing:{path}")


def validate_luau(
    source_path: str | Path,
    params_path: str | Path,
    kind: str,
    nivra_bin: str | Path | None = None,
) -> dict[str, Any]:
    """Run ``nivra strategy-check`` and return its JSON report or raise."""
    binary = _resolve_nivra_bin(str(nivra_bin) if nivra_bin else None)
    cmd = [
        str(binary),
        "strategy-check",
        "--source",
        str(source_path),
        "--params",
        str(params_path),
        "--kind",
        kind,
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=180)
    stdout = proc.stdout.strip()
    report: dict[str, Any] | None = None
    if stdout:
        try:
            report = json.loads(stdout)
        except json.JSONDecodeError:
            start = stdout.find("{")
            if start >= 0:
                try:
                    report = json.loads(stdout[start:])
                except json.JSONDecodeError:
                    report = None
    if proc.returncode != 0 or report is None or report.get("status") != "ok":
        code = report.get("code") if isinstance(report, dict) else None
        msg = report.get("message") if isinstance(report, dict) else (proc.stderr or stdout)
        raise RuntimeError(f"ml_strategy_check_failed:{code or proc.returncode}:{msg}")
    return report


def _session_index_mapping(days) -> dict[Any, int]:
    unique = sorted(set(pd.Series(days).dropna().tolist()))
    return {day: idx for idx, day in enumerate(unique)}


def run_swing(
    conn,
    out_dir: Path,
    from_date: str,
    to_date: str,
    *,
    event_stride: int = 5,
    n_splits: int = 5,
    embargo: int = 5,
    nivra_bin: str | Path | None = None,
) -> dict[str, Any]:
    out_dir.mkdir(parents=True, exist_ok=True)
    daily = data_mod.load_swing_daily(conn, from_date, to_date, explore_only=True)
    if daily.empty:
        raise RuntimeError("ml_swing_no_data")
    screening = factors_mod.screen_swing_factors(daily, forward_horizon=5)
    _save_screen_reports(out_dir, "swing", screening)
    extras = screening.extras
    wide_factors = extras["wide_factors"]
    close_wide = extras["close_wide"]
    high_wide = extras["high_wide"]
    low_wide = extras["low_wide"]
    forward_wide = extras["forward_wide"]

    # Causal primary composite: cross-sectional percentile ranks of economic factors.
    rank_parts = []
    for name in SWING_PRIMARY_FEATURES:
        if name in wide_factors:
            rank_parts.append(wide_factors[name].rank(axis=1, pct=True))
    if not rank_parts:
        raise RuntimeError("ml_swing_no_primary_features")
    stack = np.nanmean(
        np.stack([part.to_numpy(dtype=float) for part in rank_parts], axis=0),
        axis=0,
    )
    primary_score = pd.DataFrame(
        stack, index=rank_parts[0].index, columns=rank_parts[0].columns
    )
    primary_rank = primary_score.rank(axis=1, pct=True)
    selected_dates = primary_rank.index[:: max(1, int(event_stride))]
    mask = primary_rank.loc[selected_dates] >= 0.90
    pairs = mask.stack()
    pairs = pairs[pairs].index
    if len(pairs) == 0:
        raise RuntimeError("ml_swing_no_events")
    events = pd.DataFrame(
        {
            "event_time": pairs.get_level_values(0),
            "instrument_key": pairs.get_level_values(1).astype(str),
            "side": 1,
        }
    )
    export_features = [
        f for f in factors_mod.SWING_EXPORT_FEATURES if f in wide_factors
    ]
    for feat in export_features:
        sliced = wide_factors[feat].loc[selected_dates].stack()
        events[feat] = sliced.reindex(pairs).to_numpy()
    events = events.reset_index(drop=True)
    if len(events) > 160_000:
        step = max(1, len(events) // 160_000)
        events = events.iloc[::step].reset_index(drop=True)

    # Triple-barrier labels on daily high/low/close.
    returns_wide = close_wide.pct_change(fill_method=None)
    vol_wide = returns_wide.rolling(20, min_periods=10).std()
    labeled = meta_mod.label_panel_events(
        close_wide,
        high_wide,
        low_wide,
        events,
        target_mult=2.0,
        stop_mult=1.0,
        max_hold=10,
        vol_window=20,
        vertical_label="sign",
        volatility_wide=vol_wide,
    )
    if labeled.empty:
        raise RuntimeError("ml_swing_no_labels")
    day_to_idx = _session_index_mapping(close_wide.index)
    labeled["event_time"] = pd.to_datetime(labeled["event_time"]).map(day_to_idx)
    labeled["label_end_time"] = pd.to_datetime(labeled["label_end_time"]).map(day_to_idx)
    labeled = labeled.dropna(subset=["event_time", "label_end_time", "return", "label_binary"])
    labeled["primary_signal"] = 1.0
    if len(labeled) < int(n_splits) * 4:
        raise RuntimeError("ml_swing_too_few_labeled_events")

    fit = meta_mod.fit_meta_labeler(
        labeled,
        export_features,
        sleeve="swing",
        label_col="label_binary",
        primary_col="primary_signal",
        return_col="return",
        time_col="event_time",
        label_end_col="label_end_time",
        n_splits=n_splits,
        embargo=embargo,
        max_features=6,
        logistic_c=0.25,
        periods_per_year=252.0,
    )
    model_path = fit.save(out_dir, "model")
    fit.oof.to_csv(out_dir / "oof.csv", index=False)
    strategy = export_mod.write_strategy(
        "swing",
        fit.artifact,
        out_dir,
        name="ml_swing_alpha",
        params={"min_probability": fit.artifact["threshold"]},
    )
    check = validate_luau(
        strategy["luau_path"], strategy["params_path"], "bar", nivra_bin=nivra_bin
    )
    strategy["strategy_check"] = check
    _write_json(out_dir / "strategy_report.json", strategy)
    return {
        "sleeve": "swing",
        "events": int(len(labeled)),
        "model_path": str(model_path),
        "strategy": strategy,
        "metrics": fit.metrics,
        "lgbm": fit.lgbm_metrics,
    }


def _options_label_events(options_data: dict[str, Any], panel: pd.DataFrame, horizon_minutes: int):
    sessions = options_data["sessions"]
    option_df = options_data["option_minute"]
    if option_df.empty or panel.empty:
        return pd.DataFrame()
    opt_by_session = {
        session: group
        for session, group in option_df.groupby("session", sort=False)
    }
    decision_minute = int(panel["decision_minute"].iloc[0]) if "decision_minute" in panel else 590
    rows = []
    for rec in panel.itertuples(index=False):
        session = rec.session
        group = opt_by_session.get(session)
        if group is None or group.empty:
            continue
        side = rec.side
        side_group = group[group["option_type"] == side]
        if side_group.empty:
            continue
        strikes = side_group["strike"].unique().tolist()
        atm = min(strikes, key=lambda s: abs(float(s) - float(rec.atm_strike)))
        chain = side_group[np.isclose(side_group["strike"], atm)]
        if chain.empty:
            continue
        # Use the contract with the most minute bars in the session.
        counts = chain.groupby("contract_id").size()
        contract_id = int(counts.idxmax())
        bars = chain[chain["contract_id"] == contract_id].sort_values("minute")
        if bars.empty or len(bars) <= 5:
            continue
        minute_series = bars.set_index("minute")
        event_minute_candidates = minute_series.index[
            minute_series.index <= decision_minute
        ]
        if len(event_minute_candidates) == 0:
            continue
        event_key = int(event_minute_candidates[-1])
        labels = meta_mod.triple_barrier_labels(
            minute_series["close"].astype(float),
            events=[event_key],
            highs=minute_series["high"].astype(float),
            lows=minute_series["low"].astype(float),
            side=1,
            target_mult=1.6,
            stop_mult=1.0,
            max_hold=horizon_minutes,
            vol_window=15,
            vertical_label="sign",
        )
        if labels.empty:
            continue
        label = labels.iloc[0]
        row = {col: getattr(rec, col) for col in panel.columns}
        row["event_time"] = session
        row["label_end_time"] = session
        row["return"] = float(label["return"])
        row["label_binary"] = int(label["label_binary"])
        row["primary_signal"] = 1.0
        rows.append(row)
    return pd.DataFrame(rows)


def run_options(
    conn,
    out_dir: Path,
    from_date: str,
    to_date: str,
    *,
    max_sessions: int | None = None,
    decision_minute: int = 590,
    horizon_minutes: int = 60,
    n_splits: int = 5,
    embargo: int = 2,
    nivra_bin: str | Path | None = None,
) -> dict[str, Any]:
    out_dir.mkdir(parents=True, exist_ok=True)
    options_data = data_mod.load_options_minute(
        conn,
        "nifty_options_minute",
        from_date,
        to_date,
        max_sessions=max_sessions,
    )
    if options_data["option_minute"].empty:
        raise RuntimeError("ml_options_no_data")
    screening = factors_mod.screen_options_factors(
        options_data,
        decision_minute=decision_minute,
        horizon_minutes=horizon_minutes,
    )
    _save_screen_reports(out_dir, "options", screening)
    panel = screening.panel
    if panel.empty:
        raise RuntimeError("ml_options_no_factor_panel")
    # Raw primary trigger: opening-range breakout or a 10 bps impulse.
    momentum = pd.to_numeric(panel["momentum_bps"], errors="coerce").fillna(0.0)
    trigger = (
        (momentum.abs() >= 10.0)
        | (pd.to_numeric(panel["orb_breakout_up"], errors="coerce").fillna(0) > 0)
        | (pd.to_numeric(panel["orb_breakout_down"], errors="coerce").fillna(0) > 0)
    )
    raw_panel = panel[trigger].copy()
    if len(raw_panel) < 60:
        raw_panel = panel.copy()
    labeled = _options_label_events(options_data, raw_panel, horizon_minutes)
    if labeled.empty or len(labeled) < int(n_splits) * 4:
        raise RuntimeError("ml_options_too_few_labeled_events")
    session_to_idx = _session_index_mapping(labeled["event_time"])
    labeled["event_time"] = labeled["event_time"].map(session_to_idx)
    labeled["label_end_time"] = labeled["label_end_time"].map(session_to_idx)
    labeled = labeled.dropna(subset=["event_time", "label_end_time", "return", "label_binary"])

    fit = meta_mod.fit_meta_labeler(
        labeled,
        factors_mod.OPTIONS_FEATURES,
        sleeve="options",
        label_col="label_binary",
        primary_col="primary_signal",
        return_col="return",
        time_col="event_time",
        label_end_col="label_end_time",
        n_splits=n_splits,
        embargo=embargo,
        max_features=6,
        logistic_c=0.25,
        periods_per_year=252.0,
    )
    model_path = fit.save(out_dir, "model")
    fit.oof.to_csv(out_dir / "oof.csv", index=False)
    strategy = export_mod.write_strategy(
        "options",
        fit.artifact,
        out_dir,
        name="ml_options_alpha",
        params={"min_probability": fit.artifact["threshold"]},
    )
    check = validate_luau(
        strategy["luau_path"], strategy["params_path"], "action", nivra_bin=nivra_bin
    )
    strategy["strategy_check"] = check
    _write_json(out_dir / "strategy_report.json", strategy)
    return {
        "sleeve": "options",
        "events": int(len(labeled)),
        "model_path": str(model_path),
        "strategy": strategy,
        "metrics": fit.metrics,
        "lgbm": fit.lgbm_metrics,
    }


def _intraday_label_events(
    intraday_data: dict[str, Any],
    panel: pd.DataFrame,
    horizon_minutes: int,
    lookback_minutes: int,
):
    minute_df = intraday_data["minute_bars"]
    if minute_df.empty or panel.empty:
        return pd.DataFrame()
    minute_lookup = {
        (session, key): group.sort_values("minute")
        for (session, key), group in minute_df.groupby(
            ["session", "instrument_key"], sort=False
        )
    }
    rows = []
    for (session, key), group in panel.groupby(["session", "instrument_key"], sort=False):
        bars = minute_lookup.get((session, key))
        if bars is None or bars.empty:
            continue
        minute_series = bars.drop_duplicates(subset=["minute"], keep="last").set_index("minute")
        events = sorted(
            group["decision_minute"].astype(int).unique().tolist()
        )
        labels = meta_mod.triple_barrier_labels(
            minute_series["close"].astype(float),
            events=events,
            highs=minute_series["high"].astype(float),
            lows=minute_series["low"].astype(float),
            side=1,
            target_mult=2.0,
            stop_mult=1.0,
            max_hold=horizon_minutes,
            vol_window=lookback_minutes,
            vertical_label="sign",
        )
        if labels.empty:
            continue
        for label_rec in labels.reset_index().to_dict("records"):
            event_minute = int(label_rec["event_time"])
            match = group[group["decision_minute"].astype(int) == event_minute]
            if match.empty:
                continue
            for src in match.to_dict("records"):
                row = {col: src.get(col) for col in panel.columns}
                row["event_time"] = session
                row["label_end_time"] = session
                row["return"] = float(label_rec["return"])
                row["label_binary"] = int(label_rec["label_binary"])
                row["primary_signal"] = 1.0
                rows.append(row)
    return pd.DataFrame(rows)


def run_intraday(
    conn,
    out_dir: Path,
    from_date: str,
    to_date: str,
    *,
    max_sessions: int | None = None,
    horizon_minutes: int = 30,
    lookback_minutes: int = 20,
    n_splits: int = 5,
    embargo: int = 2,
    nivra_bin: str | Path | None = None,
) -> dict[str, Any]:
    out_dir.mkdir(parents=True, exist_ok=True)
    intraday_data = data_mod.load_intraday_minute(
        conn,
        from_date,
        to_date,
        explore_only=True,
        top_n=50,
        max_sessions=max_sessions,
    )
    if intraday_data["minute_bars"].empty:
        raise RuntimeError("ml_intraday_no_data")
    screening = factors_mod.screen_intraday_factors(
        intraday_data,
        horizon_minutes=horizon_minutes,
        lookback_minutes=lookback_minutes,
    )
    _save_screen_reports(out_dir, "intraday", screening)
    panel = screening.panel
    if panel.empty:
        raise RuntimeError("ml_intraday_no_factor_panel")

    rank_cols = ["move_bps", "market_relative_bps", "above_vwap_bps", "rel_volume_tod"]
    parts = []
    for col in rank_cols:
        if col in panel.columns:
            parts.append(panel.groupby("event_time")[col].rank(pct=True).fillna(0.5))
    if parts:
        panel["_primary_rank"] = pd.concat(parts, axis=1).mean(axis=1)
    else:
        panel["_primary_rank"] = 0.5
    candidates = panel[
        (panel["_primary_rank"] >= 0.75)
        & (pd.to_numeric(panel["above_vwap_bps"], errors="coerce") > 0)
    ].copy()
    if len(candidates) < 200:
        candidates = panel[panel["_primary_rank"] >= 0.5].copy()
    if candidates.empty:
        candidates = panel.copy()
    labeled = _intraday_label_events(
        intraday_data, candidates, horizon_minutes, lookback_minutes
    )
    if labeled.empty or len(labeled) < int(n_splits) * 4:
        raise RuntimeError("ml_intraday_too_few_labeled_events")
    session_to_idx = _session_index_mapping(labeled["event_time"])
    labeled["event_time"] = labeled["event_time"].map(session_to_idx)
    labeled["label_end_time"] = labeled["label_end_time"].map(session_to_idx)
    labeled = labeled.dropna(subset=["event_time", "label_end_time", "return", "label_binary"])

    fit = meta_mod.fit_meta_labeler(
        labeled,
        factors_mod.INTRADAY_FEATURES,
        sleeve="intraday",
        label_col="label_binary",
        primary_col="primary_signal",
        return_col="return",
        time_col="event_time",
        label_end_col="label_end_time",
        n_splits=n_splits,
        embargo=embargo,
        max_features=6,
        logistic_c=0.25,
        periods_per_year=252.0,
    )
    model_path = fit.save(out_dir, "model")
    fit.oof.to_csv(out_dir / "oof.csv", index=False)
    strategy = export_mod.write_strategy(
        "intraday",
        fit.artifact,
        out_dir,
        name="ml_intraday_alpha",
        params={"min_probability": fit.artifact["threshold"]},
    )
    check = validate_luau(
        strategy["luau_path"], strategy["params_path"], "action", nivra_bin=nivra_bin
    )
    strategy["strategy_check"] = check
    _write_json(out_dir / "strategy_report.json", strategy)
    return {
        "sleeve": "intraday",
        "events": int(len(labeled)),
        "model_path": str(model_path),
        "strategy": strategy,
        "metrics": fit.metrics,
        "lgbm": fit.lgbm_metrics,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Nivra Local PC ML Alpha Studio")
    parser.add_argument(
        "--sleeve",
        choices=["swing", "options", "intraday", "all"],
        default="all",
    )
    parser.add_argument("--out-dir", default=str(REPO_ROOT / ".qa" / "ml-runs"))
    parser.add_argument("--from", dest="from_date", default=None)
    parser.add_argument("--to", dest="to_date", default=None)
    parser.add_argument("--max-sessions", type=int, default=None)
    parser.add_argument("--no-validate", action="store_true")
    parser.add_argument("--nivra-bin", default=None)
    args = parser.parse_args(argv)

    out_root = Path(args.out_dir)
    nivra_bin = args.nivra_bin
    if args.no_validate:
        nivra_bin = None

    if args.no_validate:
        global validate_luau
        validate_luau = lambda *a, **k: {"status": "skipped"}  # type: ignore

    conn = data_mod.connect()
    reports = {}
    try:
        if args.sleeve in ("swing", "all"):
            reports["swing"] = run_swing(
                conn,
                out_root / "swing",
                args.from_date or data_mod.DEFAULT_SWING_FROM,
                args.to_date or data_mod.DEFAULT_SWING_TO,
                nivra_bin=nivra_bin,
            )
        if args.sleeve in ("options", "all"):
            reports["options"] = run_options(
                conn,
                out_root / "options",
                args.from_date or data_mod.DEFAULT_OPTIONS_FROM,
                args.to_date or data_mod.DEFAULT_OPTIONS_TO,
                max_sessions=args.max_sessions,
                nivra_bin=nivra_bin,
            )
        if args.sleeve in ("intraday", "all"):
            reports["intraday"] = run_intraday(
                conn,
                out_root / "intraday",
                args.from_date or data_mod.DEFAULT_INTRADAY_FROM,
                args.to_date or data_mod.DEFAULT_INTRADAY_TO,
                max_sessions=args.max_sessions,
                nivra_bin=nivra_bin,
            )
    finally:
        conn.close()
    summary_path = _write_json(out_root / "lab_summary.json", reports)
    print(json.dumps(_sanitize({"summary_path": str(summary_path), "sleeves": list(reports)}), indent=2))
    for sleeve, info in reports.items():
        metrics = info["metrics"]
        print(
            f"[ml-lab] {sleeve}: events={info['events']} "
            f"auc={metrics.get('auc')} precision={metrics.get('precision')} "
            f"sharpe_improvement={metrics.get('sharpe_improvement')} "
            f"trades_per_year={metrics.get('trades_per_year')} "
            f"params={info['strategy']['param_count']} "
            f"strategy_check={info['strategy']['strategy_check'].get('status')}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
