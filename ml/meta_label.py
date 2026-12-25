"""Triple-barrier labeling, purged/embargoed K-fold CV and meta-label models."""
from __future__ import annotations

import json
import math
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Iterator, Sequence

# Heavy scientific imports stay inside fit_* functions so the pure CV and split
# tests work with the standard library alone.


@dataclass
class PurgedKFold:
    """Time-ordered K-fold with label-overlap purging and post-test embargo.

    ``times`` and ``label_ends`` must be numeric (for example session indices)
    or sortable timestamps.  ``embargo`` is expressed in the same units as
    ``times`` — pass dense session indices to make it ``embargo_sessions``.
    For every test fold, any training sample whose label horizon overlaps the
    test span is purged, and training observations starting inside the embargo
    window after the test span are dropped.
    """

    n_splits: int = 5
    embargo: float = 0.0
    horizon: float = 0.0
    embargo_sessions: float | None = None
    min_train_size: int = 0

    def __post_init__(self) -> None:
        if self.n_splits < 2:
            raise ValueError("purged_kfold_splits_invalid")

    def split_times(
        self,
        times: Sequence[float],
        label_ends: Sequence[float] | None = None,
    ) -> Iterator[tuple[list[int], list[int]]]:
        n = len(times)
        if n == 0:
            return
        ends = list(label_ends) if label_ends is not None else [
            float(t) + float(self.horizon) for t in times
        ]
        if len(ends) != n:
            raise ValueError("purged_kfold_label_end_length_mismatch")
        embargo = (
            float(self.embargo_sessions)
            if self.embargo_sessions is not None
            else float(self.embargo)
        )
        unique_times = sorted(set(times))
        order_by_time: dict[Any, list[int]] = {}
        for i, t in enumerate(times):
            order_by_time.setdefault(t, []).append(i)
        n_groups = len(unique_times)
        for fold in range(self.n_splits):
            start = fold * n_groups // self.n_splits
            end = (fold + 1) * n_groups // self.n_splits
            if start == end:
                continue
            test_idx = []
            for t in unique_times[start:end]:
                test_idx.extend(order_by_time[t])
            test_idx = sorted(test_idx)
            if not test_idx:
                continue
            test_start = min(times[i] for i in test_idx)
            test_end = max(ends[i] for i in test_idx)
            test_set = set(test_idx)
            train_idx: list[int] = []
            for i in range(n):
                if i in test_set:
                    continue
                t0 = times[i]
                t1 = ends[i]
                # Purge any label interval overlapping the test span.
                if t0 <= test_end and t1 >= test_start:
                    continue
                # Embargo: no training event starting shortly after the test.
                if embargo > 0 and test_end < t0 <= test_end + embargo:
                    continue
                train_idx.append(i)
            if len(train_idx) == 0 or len(train_idx) < int(self.min_train_size):
                continue
            yield train_idx, test_idx

    def split(self, X, y=None, groups=None):
        times, ends = _extract_times(X, self.horizon)
        yield from self.split_times(times, ends)

    def get_n_splits(self, X=None, y=None, groups=None) -> int:
        return int(self.n_splits)


def _extract_times(X, horizon: float) -> tuple[list[Any], list[Any]]:
    if isinstance(X, dict):
        times = list(X.get("event_time", X.get("times", range(len(X.get("y", []))))))
        ends = X.get("label_end_time", X.get("label_ends"))
        if ends is None:
            ends = [t + horizon for t in times]
        return times, list(ends)
    columns = getattr(X, "columns", None)
    if columns is not None:
        cols = set(map(str, columns))
        if "event_time" in cols and "label_end_time" in cols:
            return list(X["event_time"]), list(X["label_end_time"])
        if "time" in cols and "label_end" in cols:
            return list(X["time"]), list(X["label_end"])
        if "event_time" in cols:
            times = list(X["event_time"])
            return times, [t + horizon for t in times]
    times = list(range(len(X)))
    return times, [t + horizon for t in times]


# ---------------------------------------------------------------------------
# Triple-barrier labels
# ---------------------------------------------------------------------------


def _barrier_scan(
    close: Sequence[float],
    high: Sequence[float],
    low: Sequence[float],
    entry_pos: int,
    side: int,
    target_price: float,
    stop_price: float,
    max_hold: int,
) -> tuple[str, int, float]:
    """Return (barrier_kind, position, exit_price). Stop wins ambiguous bars."""
    n = len(close)
    last = min(entry_pos + int(max_hold), n - 1)
    for j in range(entry_pos + 1, last + 1):
        if side >= 0:
            if low[j] <= stop_price:
                return "stop", j, stop_price
            if high[j] >= target_price:
                return "target", j, target_price
        else:
            if high[j] >= stop_price:
                return "stop", j, stop_price
            if low[j] <= target_price:
                return "target", j, target_price
    return "vertical", last, float(close[last])


def triple_barrier_labels(
    prices,
    events=None,
    highs=None,
    lows=None,
    side=1,
    target_mult: float = 2.0,
    stop_mult: float = 1.0,
    max_hold: int = 10,
    vol_window: int = 20,
    volatility=None,
    vertical_label: str = "zero",
):
    """Label events with vol-scaled profit/stop/time barriers.

    Works on a pandas Series indexed by ascending event times.  ``highs`` and
    ``lows`` are optional aligned Series (close is used when absent).  ``side``
    may be +1/-1, a scalar or an array/Series indexed like prices.  Returns a
    DataFrame indexed by event time with label (+1 target, -1 stop, 0 or sign
    on vertical), return, barrier_time, label_end_time, duration and volatility.
    """
    import numpy as np
    import pandas as pd

    if not isinstance(prices, pd.Series):
        raise TypeError("prices must be a pandas Series")
    prices = prices.astype(float).sort_index()
    close = prices.to_numpy(dtype=float)
    high_series = highs.reindex(prices.index).astype(float) if highs is not None else prices
    low_series = lows.reindex(prices.index).astype(float) if lows is not None else prices
    high = high_series.to_numpy(dtype=float)
    low = low_series.to_numpy(dtype=float)
    high = np.where(np.isfinite(high), high, close)
    low = np.where(np.isfinite(low), low, close)
    if volatility is not None:
        vol = pd.Series(volatility).reindex(prices.index).to_numpy(dtype=float)
    else:
        rets = prices.pct_change(fill_method=None)
        vol = rets.rolling(int(vol_window), min_periods=max(5, int(vol_window) // 2)).std().to_numpy(dtype=float)

    if events is None:
        event_times = prices.index[int(vol_window) :]
        event_side = None
        event_vol = None
    elif isinstance(events, pd.DataFrame):
        col = "event_time" if "event_time" in events.columns else events.columns[0]
        event_times = list(events[col])
        event_side = list(events["side"]) if "side" in events.columns else None
        event_vol = list(events["volatility"]) if "volatility" in events.columns else None
    else:
        event_times = list(events)
        event_side = None
        event_vol = None

    indexer = {ts: i for i, ts in enumerate(prices.index)}
    rows = []
    for k, event_time in enumerate(event_times):
        pos = indexer.get(event_time)
        if pos is None:
            continue
        entry = float(close[pos])
        vol_i = event_vol[k] if event_vol is not None else float(vol[pos])
        if side is None or np.isscalar(side):
            side_i = int(side)
        elif isinstance(side, pd.Series):
            side_i = int(side.loc[event_time])
        else:
            side_i = int(list(side)[k])
        if event_side is not None:
            side_i = int(event_side[k])
        side_i = 1 if side_i >= 0 else -1
        if not np.isfinite(entry) or entry <= 0 or not np.isfinite(vol_i) or vol_i <= 0:
            continue
        if side_i > 0:
            target_price = entry * (1.0 + float(target_mult) * vol_i)
            stop_price = entry * (1.0 - float(stop_mult) * vol_i)
        else:
            target_price = entry * (1.0 - float(target_mult) * vol_i)
            stop_price = entry * (1.0 + float(stop_mult) * vol_i)
        if side_i > 0 and (stop_price <= 0 or target_price <= entry):
            continue
        if side_i < 0 and (target_price <= 0 or stop_price <= entry):
            continue
        kind, exit_pos, exit_price = _barrier_scan(
            close, high, low, pos, side_i, target_price, stop_price, int(max_hold)
        )
        if kind == "target":
            label = 1
            ret = (exit_price / entry - 1.0) * side_i
        elif kind == "stop":
            label = -1
            ret = (exit_price / entry - 1.0) * side_i
        else:
            ret = (exit_price / entry - 1.0) * side_i
            label = 0 if vertical_label == "zero" else (1 if ret > 0 else (-1 if ret < 0 else 0))
        rows.append(
            {
                "event_time": event_time,
                "entry_price": entry,
                "side": side_i,
                "volatility": vol_i,
                "target_price": target_price,
                "stop_price": stop_price,
                "barrier_kind": kind,
                "label": int(label),
                "label_binary": 1 if label > 0 else 0,
                "return": float(ret),
                "barrier_time": prices.index[exit_pos],
                "label_end_time": prices.index[exit_pos],
                "duration": int(exit_pos - pos),
            }
        )
    if not rows:
        return pd.DataFrame(
            columns=[
                "event_time",
                "entry_price",
                "side",
                "volatility",
                "target_price",
                "stop_price",
                "barrier_kind",
                "label",
                "label_binary",
                "return",
                "barrier_time",
                "label_end_time",
                "duration",
            ]
        )
    out = pd.DataFrame(rows).set_index("event_time")
    return out


def label_panel_events(
    close_wide,
    high_wide,
    low_wide,
    events,
    target_mult: float = 2.0,
    stop_mult: float = 1.0,
    max_hold: int = 10,
    vol_window: int = 20,
    vertical_label: str = "zero",
    volatility_wide=None,
) -> "Any":
    """Apply triple-barrier labels to a cross-sectional event table.

    ``events`` needs ``instrument_key``, ``event_time`` and ``side`` columns.
    Returns the events extended with label columns, dropping untradeable rows.
    """
    import pandas as pd

    if events.empty:
        return events.copy()
    parts = []
    for key, group in events.groupby("instrument_key", sort=False):
        if key not in close_wide.columns:
            continue
        prices = close_wide[key].dropna().sort_index()
        if len(prices) <= int(vol_window):
            continue
        highs = high_wide[key].reindex(prices.index) if key in high_wide.columns else None
        lows = low_wide[key].reindex(prices.index) if key in low_wide.columns else None
        vol = (
            volatility_wide[key].reindex(prices.index)
            if volatility_wide is not None and key in volatility_wide.columns
            else None
        )
        labels = triple_barrier_labels(
            prices,
            events=group[["event_time", "side"]],
            highs=highs,
            lows=lows,
            side=1,
            target_mult=target_mult,
            stop_mult=stop_mult,
            max_hold=max_hold,
            vol_window=vol_window,
            volatility=vol,
            vertical_label=vertical_label,
        )
        if labels.empty:
            continue
        merged = group.merge(
            labels.reset_index(),
            on="event_time",
            how="inner",
            suffixes=("", "_label"),
        )
        parts.append(merged)
    if not parts:
        return events.iloc[0:0].copy()
    out = pd.concat(parts, ignore_index=True)
    # Keep the event's requested side in the return sign for short events.
    if "side_label" in out.columns:
        pass
    out["label_end_time"] = out["label_end_time"].fillna(out["event_time"])
    return out


# ---------------------------------------------------------------------------
# Feature pruning and meta-label fitting
# ---------------------------------------------------------------------------


def _safe_spearman(a, b) -> float:
    import numpy as np
    import pandas as pd

    df = pd.DataFrame({"a": a, "b": b}).replace([np.inf, -np.inf], np.nan).dropna()
    if len(df) < 5 or df["a"].nunique() < 2 or df["b"].nunique() < 2:
        return float("nan")
    return float(df["a"].rank().corr(df["b"].rank()))


def prune_orthogonal_features(
    X,
    y,
    features: Sequence[str],
    max_features: int = 6,
    corr_threshold: float = 0.75,
) -> list[str]:
    """Greedily keep the strongest features with low pairwise correlation."""
    import numpy as np
    import pandas as pd

    if not features:
        return []
    y_series = pd.Series(np.asarray(y)).reset_index(drop=True)
    scores = {}
    for name in features:
        if name not in X.columns:
            continue
        s = _safe_spearman(X[name].reset_index(drop=True), y_series)
        scores[name] = abs(s) if np.isfinite(s) else -1.0
    ordered = sorted(scores, key=lambda n: (-scores[n], n))
    selected: list[str] = []
    for name in ordered:
        if len(selected) >= int(max_features):
            break
        if not X[name].replace([np.inf, -np.inf], np.nan).notna().any():
            continue
        keep = True
        for existing in selected:
            corr = _safe_spearman(
                X[name].replace([np.inf, -np.inf], np.nan),
                X[existing].replace([np.inf, -np.inf], np.nan),
            )
            if np.isfinite(corr) and abs(corr) > corr_threshold:
                keep = False
                break
        if keep:
            selected.append(name)
    return selected


def _to_dense_index(times, ends):
    import numpy as np
    import pandas as pd

    t = pd.Series(list(times))
    e = pd.Series(list(ends))
    combined = pd.concat([t, e]).dropna()
    if combined.empty:
        return np.arange(len(t)), np.arange(len(e))
    if pd.api.types.is_datetime64_any_dtype(combined) or pd.api.types.is_object_dtype(combined) or pd.api.types.is_string_dtype(combined):
        try:
            combined = pd.to_datetime(combined)
            unique = pd.Index(sorted(combined.unique()))
            t_idx = pd.to_datetime(t).map(lambda x: unique.get_loc(x)).to_numpy(dtype=float)
            e_idx = pd.to_datetime(e).map(lambda x: unique.get_loc(x)).to_numpy(dtype=float)
            return t_idx, e_idx
        except (ValueError, TypeError):
            pass
    if pd.api.types.is_numeric_dtype(combined):
        return t.astype(float).to_numpy(), e.astype(float).to_numpy()
    # Fallback: dense integer rank of sortable values.
    all_vals = list(combined)
    dense = {value: idx for idx, value in enumerate(sorted(set(all_vals)))}
    return (
        np.asarray([dense.get(v, np.nan) for v in t], dtype=float),
        np.asarray([dense.get(v, np.nan) for v in e], dtype=float),
    )


def _sharpe_and_trade_stats(
    returns,
    taken_mask,
    *,
    periods_per_year: float = 252.0,
    event_times=None,
    label: str = "",
):
    import numpy as np
    import pandas as pd

    returns = pd.Series(np.asarray(returns, dtype=float)).replace([np.inf, -np.inf], np.nan)
    mask = pd.Series(np.asarray(taken_mask, dtype=bool)).fillna(False).to_numpy()
    valid = mask & returns.notna().to_numpy()
    trade_rets = returns.to_numpy()[valid]
    n_trades = int(len(trade_rets))
    times = pd.Series(list(event_times)) if event_times is not None else pd.Series(np.arange(len(returns)))
    unique_times = sorted(pd.Series(times).dropna().unique().tolist())
    n_periods = max(len(unique_times), 1)
    years = max(n_periods / float(periods_per_year), 1e-9)
    trades_per_year = float(n_trades / years)
    if n_trades >= 2:
        std = float(np.std(trade_rets, ddof=1))
        mean = float(np.mean(trade_rets))
        sharpe = mean / std * math.sqrt(max(trades_per_year, 1.0)) if std > 1e-12 else float("nan")
    else:
        mean = float(np.mean(trade_rets)) if n_trades == 1 else float("nan")
        sharpe = float("nan")
    # Max zero-trade drought in unique event periods.
    taken_times = set(
        times.iloc[np.flatnonzero(valid)].tolist()
    )
    longest = 0
    current = 0
    for t in unique_times:
        if t in taken_times:
            current = 0
        else:
            current += 1
            longest = max(longest, current)
    return {
        "trades": n_trades,
        "trade_rate": float(n_trades / max(len(returns), 1)),
        "trades_per_year": trades_per_year,
        "mean_return": mean,
        "sharpe": sharpe,
        "max_zero_trade_drought_periods": int(longest),
        "years": float(years),
    }


def _sid(x: float) -> float:
    if x is None or not math.isfinite(float(x)):
        return 0.0
    if x >= 0:
        return 1.0 / (1.0 + math.exp(-min(x, 60.0)))
    ex = math.exp(max(x, -60.0))
    return ex / (1.0 + ex)


@dataclass
class MetaLabelResult:
    artifact: dict[str, Any]
    oof: Any
    metrics: dict[str, Any]
    lgbm_metrics: dict[str, Any]

    def save(self, directory: str | Path, name: str) -> Path:
        out_dir = Path(directory)
        out_dir.mkdir(parents=True, exist_ok=True)
        path = out_dir / f"{name}.json"
        path.write_text(
            json.dumps(_sanitize_json(self.artifact), indent=2, sort_keys=True, allow_nan=False) + "\n",
            encoding="utf-8",
        )
        return path


def _sanitize_json(value):
    if isinstance(value, dict):
        return {str(k): _sanitize_json(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_sanitize_json(v) for v in value]
    if isinstance(value, bool) or value is None:
        return value
    if isinstance(value, (int, float)):
        import math
        f = float(value)
        return value if math.isfinite(f) else None
    try:
        import numpy as np
        if isinstance(value, np.generic):
            f = float(value)
            return float(value) if math.isfinite(f) else None
        if isinstance(value, np.ndarray):
            return [_sanitize_json(v) for v in value.tolist()]
    except Exception:
        pass
    if hasattr(value, "isoformat"):
        return value.isoformat()
    return value


def fit_meta_labeler(
    data,
    features: Sequence[str],
    *,
    sleeve: str = "generic",
    label_col: str = "label_binary",
    primary_col: str = "primary_signal",
    return_col: str = "forward_return",
    time_col: str = "event_time",
    label_end_col: str = "label_end_time",
    n_splits: int = 5,
    embargo: int = 5,
    max_features: int = 6,
    corr_threshold: float = 0.75,
    logistic_c: float = 0.25,
    threshold: float | None = None,
    periods_per_year: float = 252.0,
    random_state: int = 42,
    include_lightgbm: bool = True,
) -> MetaLabelResult:
    """Fit purged-CV logistic meta-labeler plus shallow LightGBM diagnostic."""
    import numpy as np
    import pandas as pd
    from sklearn.linear_model import LogisticRegression
    from sklearn.metrics import roc_auc_score

    data = data.copy()
    for col in (label_col, primary_col, return_col, time_col, label_end_col):
        if col not in data.columns:
            raise ValueError(f"meta_label_column_missing:{col}")
    data = data.replace([np.inf, -np.inf], np.nan)
    data = data[data[label_col].notna() & data[return_col].notna()].copy()
    if len(data) < int(n_splits) * 4:
        raise ValueError("meta_label_too_few_events")
    # Keep time ordering deterministic.
    times_raw = data[time_col].tolist()
    ends_raw = data[label_end_col].fillna(data[time_col]).tolist()
    times_idx, ends_idx = _to_dense_index(times_raw, ends_raw)
    data["_event_time_idx"] = times_idx
    data["_label_end_idx"] = ends_idx
    # Sort by event time for deterministic folds.
    data = data.sort_values(["_event_time_idx", return_col], kind="mergesort").reset_index(drop=True)

    candidate_features = [f for f in features if f in data.columns]
    selected = prune_orthogonal_features(
        data,
        data[label_col].to_numpy(),
        candidate_features,
        max_features=max_features,
        corr_threshold=corr_threshold,
    )
    if not selected:
        selected = candidate_features[: min(max_features, len(candidate_features))]
    if not selected:
        raise ValueError("meta_label_no_features")

    X_raw = data[selected].astype(float).copy()
    fill_values = X_raw.median().fillna(0.0)
    X_filled = X_raw.fillna(fill_values)
    y = data[label_col].astype(int).to_numpy()
    times = data["_event_time_idx"].to_numpy(dtype=float)
    ends = data["_label_end_idx"].to_numpy(dtype=float)
    primary = data[primary_col].fillna(0).astype(float).to_numpy()
    returns = data[return_col].astype(float).to_numpy()

    kfold = PurgedKFold(n_splits=n_splits, embargo=embargo, embargo_sessions=embargo)
    splits = list(kfold.split_times(times.tolist(), ends.tolist()))
    if not splits:
        raise ValueError("meta_label_no_valid_folds")

    oof_logistic = np.full(len(data), np.nan)
    oof_lgbm = np.full(len(data), np.nan)
    means_sum = np.zeros(len(selected))
    stds_sum = np.zeros(len(selected))
    n_folds = 0

    try:
        import lightgbm as lgb
        lgb_available = True
    except Exception:  # pragma: no cover - optional diagnostics
        lgb_available = False

    for train_idx, test_idx in splits:
        train_idx = np.asarray(train_idx, dtype=int)
        test_idx = np.asarray(test_idx, dtype=int)
        if len(train_idx) == 0 or len(test_idx) == 0:
            continue
        X_train = X_filled.iloc[train_idx].to_numpy(dtype=float)
        X_test = X_filled.iloc[test_idx].to_numpy(dtype=float)
        y_train = y[train_idx]
        mean = np.nanmean(X_train, axis=0)
        mean = np.nan_to_num(mean, nan=0.0)
        std = np.nanstd(X_train, axis=0)
        std = np.where(std > 1e-9, std, 1.0)
        X_train_z = (X_train - mean) / std
        X_test_z = (X_test - mean) / std
        means_sum += mean
        stds_sum += std
        n_folds += 1
        if len(np.unique(y_train)) < 2:
            prior = float(np.mean(y_train)) if len(y_train) else 0.5
            oof_logistic[test_idx] = prior
            oof_lgbm[test_idx] = prior
            continue
        clf = LogisticRegression(
            C=float(logistic_c),
            solver="lbfgs",
            max_iter=2000,
            random_state=random_state,
        )
        clf.fit(X_train_z, y_train)
        oof_logistic[test_idx] = clf.predict_proba(X_test_z)[:, 1]
        if include_lightgbm and lgb_available:
            try:
                model = lgb.LGBMClassifier(
                    max_depth=2,
                    num_leaves=4,
                    min_child_samples=50,
                    reg_lambda=10.0,
                    n_estimators=120,
                    learning_rate=0.05,
                    subsample=0.8,
                    colsample_bytree=0.8,
                    random_state=random_state,
                    verbosity=-1,
                )
                model.fit(X_train, y_train)
                oof_lgbm[test_idx] = model.predict_proba(X_test)[:, 1]
            except Exception:
                pass

    valid_oof = np.isfinite(oof_logistic)
    if valid_oof.sum() < 5:
        raise ValueError("meta_label_oof_empty")
    # Fit full-data standardized logistic model for the exported artifact.
    full_model = LogisticRegression(
        C=float(logistic_c),
        solver="lbfgs",
        max_iter=2000,
        random_state=random_state,
    )
    X_all = X_filled.to_numpy(dtype=float)
    mean_full = np.nanmean(X_all, axis=0)
    mean_full = np.nan_to_num(mean_full, nan=0.0)
    std_full = np.nanstd(X_all, axis=0)
    std_full = np.where(std_full > 1e-9, std_full, 1.0)
    X_all_z = (X_all - mean_full) / std_full
    if len(np.unique(y)) >= 2:
        full_model.fit(X_all_z, y)
        weights = full_model.coef_[0].astype(float)
        intercept = float(full_model.intercept_[0])
    else:
        weights = np.zeros(len(selected))
        intercept = float(math.log((float(np.mean(y)) + 1e-6) / (1 - float(np.mean(y)) + 1e-6)))

    raw_weights = weights / std_full
    raw_intercept = intercept - float(np.sum(weights * mean_full / std_full))

    # Choose a threshold on out-of-fold predictions (only when not provided).
    base_mask = primary > 0
    if not base_mask.any():
        base_mask = primary >= np.nanmedian(primary)
    if threshold is None:
        candidates = np.unique(np.round(np.linspace(0.30, 0.90, 25), 4))
        best_t = 0.5
        best_score = -1e18
        min_trades = max(5, int(0.01 * max(base_mask.sum(), 1)))
        for cand in candidates:
            mask = base_mask & (np.nan_to_num(oof_logistic, nan=0.0) >= cand)
            if mask.sum() < min_trades:
                continue
            stats = _sharpe_and_trade_stats(
                returns,
                mask,
                periods_per_year=periods_per_year,
                event_times=times,
            )
            score = stats["sharpe"]
            if not np.isfinite(score):
                score = stats["mean_return"] * 100.0 if np.isfinite(stats["mean_return"]) else -1e9
            if score > best_score:
                best_score = score
                best_t = float(cand)
        threshold = best_t
    threshold = float(threshold)

    def probability_auc(prob, target):
        mask = np.isfinite(prob)
        if mask.sum() < 5 or len(np.unique(target[mask])) < 2:
            return float("nan")
        try:
            return float(roc_auc_score(target[mask], prob[mask]))
        except ValueError:
            return float("nan")

    def model_metrics(prob, name: str):
        mask = base_mask & (np.nan_to_num(prob, nan=-1.0) >= threshold)
        raw_stats = _sharpe_and_trade_stats(
            returns, base_mask, periods_per_year=periods_per_year, event_times=times
        )
        filt_stats = _sharpe_and_trade_stats(
            returns, mask, periods_per_year=periods_per_year, event_times=times
        )
        precision = float(np.mean(y[mask])) if mask.any() else float("nan")
        recall = float(np.mean(mask[y == 1])) if (y == 1).any() else float("nan")
        auc = probability_auc(prob, y)
        sharpe_improvement = (
            float(filt_stats["sharpe"] - raw_stats["sharpe"])
            if np.isfinite(filt_stats["sharpe"]) and np.isfinite(raw_stats["sharpe"])
            else float("nan")
        )
        return {
            "model": name,
            "threshold": threshold,
            "precision": precision,
            "recall": recall,
            "auc": auc,
            "raw_trades": raw_stats["trades"],
            "raw_sharpe": raw_stats["sharpe"],
            "raw_mean_return": raw_stats["mean_return"],
            "filtered_trades": filt_stats["trades"],
            "filtered_sharpe": filt_stats["sharpe"],
            "filtered_mean_return": filt_stats["mean_return"],
            "sharpe_improvement": sharpe_improvement,
            "trade_rate": filt_stats["trade_rate"],
            "trades_per_year": filt_stats["trades_per_year"],
            "max_zero_trade_drought_periods": filt_stats["max_zero_trade_drought_periods"],
            "max_zero_trade_drought": filt_stats["max_zero_trade_drought_periods"],
            "event_coverage": float(valid_oof.mean()),
        }

    logistic_metrics = model_metrics(oof_logistic, "logistic_l2")
    lgbm_metrics = (
        model_metrics(oof_lgbm, "lightgbm_shallow")
        if np.isfinite(oof_lgbm).sum() >= 5
        else {"model": "lightgbm_shallow", "available": False}
    )

    artifact = {
        "version": 1,
        "sleeve": sleeve,
        "model_type": "logistic_meta_labeler",
        "features": selected,
        "means": [float(v) for v in mean_full],
        "stds": [float(v) for v in std_full],
        "weights": [float(v) for v in weights],
        "intercept": float(intercept),
        "raw_weights": [float(v) for v in raw_weights],
        "raw_intercept": float(raw_intercept),
        "fill_values": {name: float(val) for name, val in zip(selected, fill_values.tolist())},
        "threshold": float(threshold),
        "oof_metrics": logistic_metrics,
        "diagnostic_lgbm": lgbm_metrics,
        "n_events": int(len(data)),
        "n_splits": int(n_splits),
        "embargo_sessions": int(embargo),
        "logistic_c": float(logistic_c),
        "pruned_from_features": [f for f in candidate_features if f not in selected],
    }
    oof = pd.DataFrame(
        {
            "event_time": data[time_col].to_numpy(),
            "event_time_idx": times,
            "label_binary": y,
            "primary_signal": primary,
            "forward_return": returns,
            "oof_logistic": oof_logistic,
            "oof_lgbm": oof_lgbm,
            "taken": base_mask & (np.nan_to_num(oof_logistic, nan=-1.0) >= threshold),
        }
    )
    return MetaLabelResult(
        artifact=artifact,
        oof=oof,
        metrics=logistic_metrics,
        lgbm_metrics=lgbm_metrics,
    )
