"""Causal vectorized factor and signal IC scanners for Nivra's three sleeves."""
from __future__ import annotations

import math
from dataclasses import dataclass, field
from typing import Any, Iterable, Sequence

import numpy as np
import pandas as pd

from .data import ist_date_from_ms, ist_minute_from_ms

SWING_FACTORS = [
    "residual_momentum",
    "vol_managed_momentum",
    "downside_semidev_improvement",
    "high_52w_proximity",
    "pullback_uptrend",
    "volume_range_compression",
    "overnight_intraday_ratio",
    "amihud_adjusted_momentum",
    "regime_momentum",
    "low_volatility",
    "turnover_trend",
]

# Factors whose Luau implementation is supported by export_luau.
SWING_EXPORT_FEATURES = [
    "residual_momentum",
    "vol_managed_momentum",
    "downside_semidev_improvement",
    "high_52w_proximity",
    "pullback_uptrend",
    "volume_range_compression",
    "overnight_intraday_ratio",
    "amihud_adjusted_momentum",
    "low_volatility",
    "turnover_trend",
]

OPTIONS_FEATURES = [
    "orb_breakout_up",
    "orb_breakout_down",
    "orb_width_bps",
    "momentum_bps",
    "reversion_bps",
    "atm_iv",
    "rv_20d",
    "iv_rv_ratio",
    "iv_skew",
    "pcr_oi",
    "pcr_depth",
    "overnight_gap_bps",
    "prior_day_range_position",
]

INTRADAY_FEATURES = [
    "overnight_gap_bps",
    "atr_20d_bps",
    "ret_5d_bps",
    "dist_high_20d_bps",
    "move_bps",
    "market_move_bps",
    "market_relative_bps",
    "above_vwap_bps",
    "rel_volume_tod",
    "range_position",
    "volatility_bps",
    "book_imbalance",
]


@dataclass
class ScreenResult:
    summary: pd.DataFrame
    correlation: pd.DataFrame
    panel: pd.DataFrame
    extras: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "summary": self.summary.replace({np.nan: None}).to_dict(orient="records"),
            "correlation": self.correlation.replace({np.nan: None}).to_dict(),
            "rows": int(len(self.panel)),
            "extras": {
                k: v
                for k, v in self.extras.items()
                if isinstance(v, (str, int, float, bool, list, dict))
            },
        }


# ---------------------------------------------------------------------------
# Generic IC report helpers
# ---------------------------------------------------------------------------


def _ic_stats_from_series(ic: pd.Series, periods_per_year: float = 252.0) -> dict[str, float]:
    ic = pd.to_numeric(ic, errors="coerce").replace([np.inf, -np.inf], np.nan).dropna()
    if ic.empty:
        return {
            "ic_mean": float("nan"),
            "ic_std": float("nan"),
            "icir": float("nan"),
            "hit_rate": float("nan"),
            "positive_ic_rate": float("nan"),
            "n_periods": 0,
        }
    mean = float(ic.mean())
    std = float(ic.std(ddof=1)) if len(ic) > 1 else 0.0
    icir = (mean / std * math.sqrt(periods_per_year)) if std > 1e-12 else float("nan")
    positive_rate = float((ic > 0).mean())
    hit = float((np.sign(ic) == (1 if mean >= 0 else -1)).mean())
    return {
        "ic_mean": mean,
        "ic_std": std,
        "icir": icir,
        "hit_rate": hit,
        "positive_ic_rate": positive_rate,
        "n_periods": int(len(ic)),
    }


def _cross_sectional_ic(
    factor: pd.DataFrame,
    forward: pd.DataFrame,
    min_group_size: int = 8,
) -> tuple[pd.Series, pd.Series]:
    """Return per-date rank-IC and per-date top-minus-bottom decile spread."""
    mask = factor.notna() & forward.notna() & np.isfinite(factor) & np.isfinite(forward)
    x = factor.rank(axis=1, pct=False).where(mask)
    y = forward.rank(axis=1, pct=False).where(mask)
    n = mask.sum(axis=1)
    valid = n >= max(min_group_size, 10)
    if not valid.any():
        return pd.Series(dtype=float), pd.Series(dtype=float)
    xv = x.where(valid, axis=0)
    yv = y.where(valid, axis=0)
    sx = xv.sum(axis=1, min_count=1)
    sy = yv.sum(axis=1, min_count=1)
    sxx = (xv * xv).sum(axis=1, min_count=1)
    syy = (yv * yv).sum(axis=1, min_count=1)
    sxy = (xv * yv).sum(axis=1, min_count=1)
    nn = n.astype(float).where(valid)
    cov = sxy - sx * sy / nn
    varx = sxx - sx * sx / nn
    vary = syy - sy * sy / nn
    denom = np.sqrt(varx.clip(lower=0) * vary.clip(lower=0))
    ic = (cov / denom.replace(0, np.nan)).replace([np.inf, -np.inf], np.nan)
    ic = ic[valid]

    # Top minus bottom decile forward return, using rank position per row.
    valid_mask = mask & valid.to_numpy(dtype=bool)[:, None]
    fv = factor.where(valid_mask, axis=0)
    fr = fv.rank(axis=1, pct=True)
    decile_n = np.floor(n.to_numpy(dtype=float) * 0.10)
    top_n = np.maximum(decile_n, 1.0)[:, None]
    bottom_n = np.maximum(decile_n, 1.0)[:, None]
    top = fr.rank(axis=1, ascending=False, method="first").le(top_n)
    bottom = fr.rank(axis=1, ascending=True, method="first").le(bottom_n)
    fwd_valid = forward.where(valid_mask, axis=0)
    top_mean = fwd_valid.where(top).mean(axis=1)
    bottom_mean = fwd_valid.where(bottom).mean(axis=1)
    spread = (top_mean - bottom_mean).dropna()
    return ic, spread


def _factor_correlation(panel: pd.DataFrame, factor_cols: Sequence[str], max_rows: int = 200_000) -> pd.DataFrame:
    cols = [c for c in factor_cols if c in panel.columns]
    if len(cols) < 2:
        return pd.DataFrame(index=cols, columns=cols, dtype=float)
    data = panel[cols].replace([np.inf, -np.inf], np.nan)
    data = data.dropna(how="all")
    if len(data) > max_rows:
        step = max(1, len(data) // max_rows)
        data = data.iloc[::step].head(max_rows)
    return data.corr(method="spearman")


def _screen_wide(
    factors: dict[str, pd.DataFrame],
    forward: pd.DataFrame,
    min_group_size: int = 8,
    periods_per_year: float = 252.0,
    sample_rows: int = 200_000,
    extra_market_regime: pd.DataFrame | None = None,
) -> ScreenResult:
    date_idx = forward.index
    key_cols = list(forward.columns)
    summary_rows = []
    all_rows = []
    for name, wide in factors.items():
        ic, spread = _cross_sectional_ic(wide, forward, min_group_size=min_group_size)
        stats = _ic_stats_from_series(ic, periods_per_year=periods_per_year)
        stats.update(
            {
                "factor": name,
                "rank_ic": stats["ic_mean"],
                "top_minus_bottom": float(spread.mean()) if len(spread) else float("nan"),
                "top_minus_bottom_decile": float(spread.mean()) if len(spread) else float("nan"),
                "top_minus_bottom_ir": (
                    float(spread.mean() / spread.std(ddof=1) * math.sqrt(periods_per_year))
                    if len(spread) > 1 and spread.std(ddof=1) > 1e-12
                    else float("nan")
                ),
                "coverage": float(wide.notna().to_numpy().mean()),
                "n_obs": int((wide.notna() & forward.notna()).to_numpy().sum()),
            }
        )
        summary_rows.append(stats)
        # Deterministic long-panel sample for correlation/diagnostics.
        arr_f = wide.to_numpy(dtype=float).ravel()
        arr_y = forward.to_numpy(dtype=float).ravel()
        arr_d = np.repeat(date_idx.to_numpy(), wide.shape[1])
        arr_k = np.tile(np.asarray(key_cols, dtype=object), len(date_idx))
        finite = np.isfinite(arr_f) & np.isfinite(arr_y)
        idx = np.flatnonzero(finite)
        if len(idx) > sample_rows:
            take = np.linspace(0, len(idx) - 1, sample_rows).astype(int)
            idx = idx[take]
        all_rows.append(
            pd.DataFrame(
                {
                    "date": arr_d[idx],
                    "instrument_key": arr_k[idx],
                    name: arr_f[idx],
                    "forward_return": arr_y[idx],
                }
            )
        )
    summary = pd.DataFrame(summary_rows)
    if extra_market_regime is not None:
        if isinstance(extra_market_regime, pd.DataFrame):
            regime_factor = extra_market_regime["x"]
            regime_forward = extra_market_regime[["mkt"]]
        else:
            regime_factor = extra_market_regime
            regime_forward = forward.mean(axis=1).to_frame("mkt")
        mr_ic, mr_spread = _time_series_ic(regime_factor, regime_forward)
        stats = _ic_stats_from_series(mr_ic, periods_per_year=periods_per_year)
        stats.update(
            {
                "factor": "market_breadth_vol20_regime",
                "rank_ic": stats["ic_mean"],
                "top_minus_bottom": float(mr_spread.mean()) if len(mr_spread) else float("nan"),
                "top_minus_bottom_decile": float(mr_spread.mean()) if len(mr_spread) else float("nan"),
                "top_minus_bottom_ir": float("nan"),
                "coverage": 1.0,
                "n_obs": int(len(mr_ic)),
            }
        )
        summary = pd.concat([summary, pd.DataFrame([stats])], ignore_index=True)
    panel = pd.concat(all_rows, ignore_index=True) if all_rows else pd.DataFrame(
        columns=["date", "instrument_key", "forward_return"]
    )
    corr_cols = [c for c in factors if c in panel.columns]
    corr = _factor_correlation(panel, corr_cols)
    return ScreenResult(
        summary=summary,
        correlation=corr,
        panel=panel,
        extras={"wide_factors": factors, "forward_wide": forward},
    )


def _time_series_ic(factor: pd.Series, forward: pd.DataFrame) -> tuple[pd.Series, pd.Series]:
    y = forward.iloc[:, 0].reindex(factor.index)
    df = pd.DataFrame({"x": factor, "y": y}).replace([np.inf, -np.inf], np.nan).dropna()
    if len(df) < 5:
        return pd.Series(dtype=float), pd.Series(dtype=float)
    rx = df["x"].rank()
    ry = df["y"].rank()
    ic = float(rx.corr(ry))
    # Rolling/walk-forward monthly IC blocks make ICIR meaningful in time series.
    block = max(20, len(df) // 12)
    block_ics = []
    for start in range(0, len(df), block):
        chunk = df.iloc[start : start + block]
        if len(chunk) >= 8:
            c = chunk["x"].rank().corr(chunk["y"].rank())
            if np.isfinite(c):
                block_ics.append(c)
    ic_series = pd.Series(block_ics if block_ics else [ic])
    # Top-minus-bottom decile across time-series observations.
    decile = max(1, len(df) // 10)
    order = df["x"].sort_values(ascending=False)
    top = order.head(decile).index
    bottom = order.tail(decile).index
    spread = pd.Series([df.loc[top, "y"].mean() - df.loc[bottom, "y"].mean()])
    return ic_series, spread


def _screen_long(
    panel: pd.DataFrame,
    factor_cols: Sequence[str],
    forward_col: str = "forward_return",
    date_col: str = "date",
    cross_sectional: bool = True,
    min_group_size: int = 8,
    periods_per_year: float = 252.0,
    correlation_max_rows: int = 200_000,
) -> ScreenResult:
    summary_rows = []
    if cross_sectional and date_col in panel.columns:
        grouped = panel.groupby(date_col, sort=False)
        for name in factor_cols:
            if name not in panel.columns:
                continue
            sub = panel[[date_col, name, forward_col]].replace(
                [np.inf, -np.inf], np.nan
            ).dropna()
            counts = sub.groupby(date_col)[name].transform("size")
            sub = sub[counts >= max(min_group_size, 10)]
            ics = []
            spreads = []
            for _, group in sub.groupby(date_col, sort=False):
                xr = group[name].rank()
                yr = group[forward_col].rank()
                if xr.std() > 1e-12 and yr.std() > 1e-12:
                    ics.append(float(xr.corr(yr)))
                n = len(group)
                dec = max(1, int(n * 0.10))
                ordered = group.sort_values(name, ascending=False)
                spreads.append(
                    float(ordered[forward_col].head(dec).mean() - ordered[forward_col].tail(dec).mean())
                )
            stats = _ic_stats_from_series(pd.Series(ics), periods_per_year)
            stats.update(
                {
                    "factor": name,
                    "rank_ic": stats["ic_mean"],
                    "top_minus_bottom": float(np.nanmean(spreads)) if spreads else float("nan"),
                    "top_minus_bottom_decile": (
                        float(np.nanmean(spreads)) if spreads else float("nan")
                    ),
                    "top_minus_bottom_ir": (
                        float(np.nanmean(spreads) / np.nanstd(spreads, ddof=1) * math.sqrt(periods_per_year))
                        if len(spreads) > 1 and np.nanstd(spreads, ddof=1) > 1e-12
                        else float("nan")
                    ),
                    "coverage": float(panel[name].replace([np.inf, -np.inf], np.nan).notna().mean()),
                    "n_obs": int(sub[name].notna().sum()),
                }
            )
            summary_rows.append(stats)
    else:
        for name in factor_cols:
            if name not in panel.columns:
                continue
            if date_col in panel.columns:
                sub = panel.set_index(date_col)[[name, forward_col]]
                ic, spread = _time_series_ic(sub[name], sub[[forward_col]])
            else:
                ic, spread = _time_series_ic(panel[name], panel[[forward_col]])
            stats = _ic_stats_from_series(ic, periods_per_year)
            stats.update(
                {
                    "factor": name,
                    "rank_ic": stats["ic_mean"],
                    "top_minus_bottom": float(spread.mean()) if len(spread) else float("nan"),
                    "top_minus_bottom_decile": (
                        float(spread.mean()) if len(spread) else float("nan")
                    ),
                    "top_minus_bottom_ir": float("nan"),
                    "coverage": float(panel[name].replace([np.inf, -np.inf], np.nan).notna().mean()),
                    "n_obs": int(panel[name].replace([np.inf, -np.inf], np.nan).notna().sum()),
                }
            )
            summary_rows.append(stats)
    summary = pd.DataFrame(summary_rows)
    corr = _factor_correlation(panel.drop(columns=[date_col], errors="ignore"), factor_cols, correlation_max_rows)
    return ScreenResult(summary=summary, correlation=corr, panel=panel)


# ---------------------------------------------------------------------------
# Swing daily factors
# ---------------------------------------------------------------------------


def _rolling_sum(df: pd.DataFrame, window: int, min_periods: int | None = None) -> pd.DataFrame:
    return df.rolling(window, min_periods=min_periods or max(2, window // 2)).sum()


def screen_swing_factors(
    daily: pd.DataFrame,
    forward_horizon: int = 5,
    min_group_size: int = 8,
    sample_rows: int = 200_000,
) -> ScreenResult:
    """Compute causal swing factors and cross-sectional RankIC diagnostics.

    Input is the long frame from ``load_swing_daily``.  Every factor at day
    ``t`` uses bars through ``t`` only; ``forward_return`` is close-to-close
    over the next ``forward_horizon`` sessions.
    """
    if daily.empty:
        return ScreenResult(pd.DataFrame(), pd.DataFrame(), pd.DataFrame())
    df = daily.sort_values(["day", "instrument_key"]).copy()
    close = df.pivot(index="day", columns="instrument_key", values="close").sort_index()
    open_ = df.pivot(index="day", columns="instrument_key", values="open").sort_index()
    high = df.pivot(index="day", columns="instrument_key", values="high").sort_index()
    low = df.pivot(index="day", columns="instrument_key", values="low").sort_index()
    volume = df.pivot(index="day", columns="instrument_key", values="volume").sort_index()
    close = close.apply(pd.to_numeric, errors="coerce")
    open_ = open_.apply(pd.to_numeric, errors="coerce")
    high = high.apply(pd.to_numeric, errors="coerce")
    low = low.apply(pd.to_numeric, errors="coerce")
    volume = volume.apply(pd.to_numeric, errors="coerce")

    returns = close.pct_change(fill_method=None)
    returns = returns.replace([np.inf, -np.inf], np.nan)
    market_ret = returns.mean(axis=1, skipna=True)
    forward = (close.shift(-forward_horizon) / close - 1).replace([np.inf, -np.inf], np.nan)

    factors: dict[str, pd.DataFrame] = {}

    # 1. Residual momentum: 120d skip 10d beta-adjusted vs equal-weight market.
    L, skip = 120, 10
    sr = _rolling_sum(returns, L, L // 2).shift(skip)
    sm = market_ret.rolling(L, min_periods=L // 2).sum().shift(skip)
    srm = _rolling_sum(returns.mul(market_ret, axis=0), L, L // 2).shift(skip)
    sm2 = (market_ret * market_ret).rolling(L, min_periods=L // 2).sum().shift(skip)
    n_eff = float(L)
    cov = srm.sub(sr.mul(sm, axis=0) / n_eff)
    var = sm2 - sm * sm / n_eff
    beta = cov.div(var.replace(0, np.nan), axis=0)
    factors["residual_momentum"] = (sr.sub(beta.mul(sm, axis=0))).replace([np.inf, -np.inf], np.nan)
    del sr, srm, cov, beta, var

    mom60 = (close / close.shift(60) - 1).replace([np.inf, -np.inf], np.nan)
    vol20 = returns.rolling(20, min_periods=10).std()
    factors["vol_managed_momentum"] = (mom60 / (vol20.pow(2) + 1e-8)).clip(-1e6, 1e6)
    vol60 = returns.rolling(60, min_periods=30).std()
    factors["low_volatility"] = -vol60

    # 3. Downside semideviation improvement (recent 20d vs previous 20d).
    downside = returns.clip(upper=0.0)
    down20 = np.sqrt((downside * downside).rolling(20, min_periods=10).mean())
    factors["downside_semidev_improvement"] = down20.shift(20) - down20

    # 4. 52-week high proximity.
    high_max = high.rolling(252, min_periods=60).max()
    factors["high_52w_proximity"] = (close / high_max - 1).replace([np.inf, -np.inf], np.nan)

    # 5. Short-term pullback inside uptrend (5d reversal above 50d MA).
    ma50 = close.rolling(50, min_periods=25).mean()
    ret5 = close / close.shift(5) - 1
    factors["pullback_uptrend"] = (-ret5).where(close > ma50, 0.0).fillna(0.0)

    # 6. Volume-range compression.
    bar_range = ((high - low) / close).replace([np.inf, -np.inf], np.nan)
    range5 = bar_range.rolling(5, min_periods=3).mean()
    range60 = bar_range.rolling(60, min_periods=20).mean()
    vol5 = volume.rolling(5, min_periods=3).mean()
    vol60_mean = volume.rolling(60, min_periods=20).mean()
    ratio_range = (range5 / range60.replace(0, np.nan)).replace([np.inf, -np.inf], np.nan)
    ratio_vol = (vol5 / vol60_mean.replace(0, np.nan)).replace([np.inf, -np.inf], np.nan)
    factors["volume_range_compression"] = -(ratio_range + ratio_vol)

    # 7. Overnight-vs-intraday return ratio (20d).
    prev_close = close.shift(1)
    overnight = (open_ / prev_close - 1).clip(-0.5, 0.5)
    intraday = (close / open_ - 1).clip(-0.5, 0.5)
    on20 = overnight.rolling(20, min_periods=10).sum()
    id20 = intraday.rolling(20, min_periods=10).sum()
    factors["overnight_intraday_ratio"] = (on20 / (id20.abs() + 1e-3)).clip(-5.0, 5.0)

    # 8. Amihud illiquidity-adjusted momentum.
    dollar_volume = (close * volume).replace(0, np.nan)
    amihud = (returns.abs() / dollar_volume).rolling(20, min_periods=10).mean()
    factors["amihud_adjusted_momentum"] = (
        mom60 / (1.0 + amihud * 1e10)
    ).clip(-1e3, 1e3)

    # 9. Market breadth / market Vol-20d regime conditioned momentum.
    breadth = (close > ma50).astype(float).where(close.notna() & ma50.notna()).mean(axis=1)
    market_vol20 = market_ret.rolling(20, min_periods=10).std() * math.sqrt(252.0)
    vol_hist_mean = market_vol20.rolling(252, min_periods=60).mean()
    vol_hist_std = market_vol20.rolling(252, min_periods=60).std()
    vol_z = (market_vol20 - vol_hist_mean) / (vol_hist_std + 1e-9)
    regime_score = (breadth - 0.25 * vol_z).clip(-3, 3)
    factors["regime_momentum"] = mom60.mul(regime_score, axis=0)
    market_regime = pd.DataFrame(
        {"breadth": breadth, "market_vol20": market_vol20, "regime_score": regime_score}
    ).fillna(0.0)
    # Use regime score vs forward market return for the market-level IC row.
    regime_series = pd.concat(
        [
            regime_score.rename("x"),
            (
                close.mean(axis=1).shift(-forward_horizon) / close.mean(axis=1) - 1
            ).rename("mkt"),
        ],
        axis=1,
    ).dropna()

    # 10. Turnover trend.
    vol20_mean = volume.rolling(20, min_periods=10).mean()
    factors["turnover_trend"] = (vol20_mean / vol60_mean.replace(0, np.nan) - 1).replace(
        [np.inf, -np.inf], np.nan
    )

    factors = {name: mat.replace([np.inf, -np.inf], np.nan) for name, mat in factors.items()}
    result = _screen_wide(
        factors,
        forward,
        min_group_size=min_group_size,
        periods_per_year=252.0 / max(forward_horizon, 1),
        sample_rows=sample_rows,
        extra_market_regime=regime_series if not regime_series.empty else None,
    )
    result.extras.update(
        {
            "wide_factors": factors,
            "forward_wide": forward,
            "close_wide": close,
            "open_wide": open_,
            "high_wide": high,
            "low_wide": low,
            "volume_wide": volume,
            "market_regime": market_regime,
        }
    )
    return result


# ---------------------------------------------------------------------------
# Options factors
# ---------------------------------------------------------------------------


def _norm_cdf(x: float) -> float:
    return 0.5 * (1.0 + math.erf(x / math.sqrt(2.0)))


def bs_price(option_type: str, spot: float, strike: float, t: float, rate: float, vol: float) -> float:
    if spot <= 0 or strike <= 0 or t <= 0 or vol <= 0:
        return 0.0
    sqrt_t = math.sqrt(t)
    d1 = (math.log(spot / strike) + (rate + 0.5 * vol * vol) * t) / (vol * sqrt_t)
    d2 = d1 - vol * sqrt_t
    if option_type.upper() in {"CE", "CALL"}:
        return spot * _norm_cdf(d1) - strike * math.exp(-rate * t) * _norm_cdf(d2)
    return strike * math.exp(-rate * t) * _norm_cdf(-d2) - spot * _norm_cdf(-d1)


def bs_implied_vol(
    option_type: str,
    price: float,
    spot: float,
    strike: float,
    t: float,
    rate: float = 0.065,
) -> float:
    if price <= 0 or spot <= 0 or strike <= 0 or t <= 0:
        return float("nan")
    is_call = option_type.upper() in {"CE", "CALL"}
    intrinsic = max(spot - strike, 0.0) if is_call else max(strike - spot, 0.0)
    if price <= intrinsic + 1e-6:
        return float("nan")
    lo, hi = 1e-4, 5.0
    if bs_price(option_type, spot, strike, t, rate, hi) < price:
        return float("nan")
    for _ in range(60):
        mid = 0.5 * (lo + hi)
        value = bs_price(option_type, spot, strike, t, rate, mid)
        if value < price:
            lo = mid
        else:
            hi = mid
    return 0.5 * (lo + hi)


def screen_options_factors(
    options_data: dict[str, Any],
    decision_minute: int = 590,
    horizon_minutes: int = 60,
    range_minutes: int = 15,
    momentum_minutes: int = 10,
    rate: float = 0.065,
    max_sessions: int | None = None,
) -> ScreenResult:
    """Compute Nifty spot/options features and time-series IC diagnostics."""
    sessions = options_data.get("sessions", pd.DataFrame())
    index_df = options_data.get("index_minute", pd.DataFrame())
    option_df = options_data.get("option_minute", pd.DataFrame())
    if sessions.empty or index_df.empty or option_df.empty:
        return ScreenResult(pd.DataFrame(), pd.DataFrame(), pd.DataFrame())

    index_df = index_df.sort_values(["session", "bar_ms"]).copy()
    day_ohlc = (
        index_df.groupby("session", sort=True)
        .agg(open=("open", "first"), high=("high", "max"), low=("low", "min"), close=("close", "last"))
        .sort_index()
    )
    day_ret = day_ohlc["close"].pct_change(fill_method=None)
    rv20 = (day_ret.shift(1).rolling(20, min_periods=10).std() * math.sqrt(252.0))
    prev_close = day_ohlc["close"].shift(1)
    prev_high = day_ohlc["high"].shift(1)
    prev_low = day_ohlc["low"].shift(1)
    prior_range_pos = ((prev_close - prev_low) / (prev_high - prev_low)).replace(
        [np.inf, -np.inf], np.nan
    )

    # Latest chain snapshot at or before the decision minute per session.
    option_df = option_df.sort_values(["session", "contract_id", "bar_ms"]).copy()
    if "oi" in option_df.columns:
        oi_positive = option_df["oi"].where(option_df["oi"].fillna(0) > 0)
        option_df["_oi_known"] = oi_positive.groupby(
            [option_df["session"], option_df["contract_id"]]
        ).ffill()
    else:
        option_df["_oi_known"] = np.nan
    decision_opt = (
        option_df[option_df["minute"] <= int(decision_minute)]
        .sort_values(["session", "contract_id", "bar_ms"])
        .groupby(["session", "contract_id"], sort=False)
        .tail(1)
    )
    # Index bars at/before decision and future horizon.
    index_by_session = {s: g.sort_values("bar_ms") for s, g in index_df.groupby("session", sort=False)}
    opt_by_session = {s: g for s, g in option_df.groupby("session", sort=False)}

    session_rows = []
    for row in sessions.itertuples(index=False):
        session = row.session
        expiry = row.expiry
        bars = index_by_session.get(session)
        if bars is None or bars.empty:
            continue
        past = bars[bars["minute"] <= int(decision_minute)]
        if past.empty:
            continue
        current = past.iloc[-1]
        spot = float(current["close"])
        if not np.isfinite(spot) or spot <= 0:
            continue
        open_bar = bars.iloc[0]
        day_open = float(open_bar["open"])
        or_bars = bars[bars["minute"] < int(open_bar["minute"]) + int(range_minutes)]
        if or_bars.empty:
            or_bars = past.iloc[:1]
        or_high = float(or_bars["high"].max())
        or_low = float(or_bars["low"].min())
        or_open = float(or_bars.iloc[0]["open"])
        or_width_bps = (or_high - or_low) / or_open * 1e4 if or_open > 0 else np.nan
        orb_up = 1.0 if spot > or_high else 0.0
        orb_down = 1.0 if spot < or_low else 0.0
        mom_bars = past[past["minute"] <= int(decision_minute) - int(momentum_minutes)]
        if mom_bars.empty:
            ref = float(past.iloc[0]["close"])
        else:
            ref = float(mom_bars.iloc[-1]["close"])
        momentum_bps = (spot / ref - 1.0) * 1e4 if ref > 0 else np.nan
        reversion_bps = -momentum_bps if np.isfinite(momentum_bps) else np.nan
        chain = decision_opt[decision_opt["session"] == session]
        if chain.empty:
            continue
        # ATM strike nearest current spot.
        strikes = sorted(chain["strike"].unique().tolist())
        atm_strike = min(strikes, key=lambda s: abs(s - spot))
        t_days = max((expiry - session).days, 0)
        remaining_minutes = max(930 - int(decision_minute), 1)
        t_years = max((t_days + remaining_minutes / 375.0) / 365.0, 1.0 / (365.0 * 24.0 * 60.0))

        atm = chain[np.isclose(chain["strike"], atm_strike)]
        ivs = {}
        atm_prices = {}
        for option_type in ("CE", "PE"):
            side = atm[atm["option_type"] == option_type]
            if not side.empty:
                price = float(side.iloc[0]["close"])
                atm_prices[option_type] = price
                ivs[option_type] = bs_implied_vol(
                    option_type, price, spot, float(atm_strike), t_years, rate
                )
        finite_ivs = [v for v in ivs.values() if np.isfinite(v) and v > 0]
        atm_iv = float(np.mean(finite_ivs)) if finite_ivs else np.nan

        # IV skew: OTM PE (strike below ATM) minus OTM CE (strike above ATM).
        otm_put = chain[(chain["option_type"] == "PE") & (chain["strike"] < atm_strike)]
        otm_call = chain[(chain["option_type"] == "CE") & (chain["strike"] > atm_strike)]
        put_ivs = []
        for rec in otm_put.itertuples(index=False):
            iv = bs_implied_vol("PE", float(rec.close), spot, float(rec.strike), t_years, rate)
            if np.isfinite(iv):
                put_ivs.append(iv)
        call_ivs = []
        for rec in otm_call.itertuples(index=False):
            iv = bs_implied_vol("CE", float(rec.close), spot, float(rec.strike), t_years, rate)
            if np.isfinite(iv):
                call_ivs.append(iv)
        iv_skew = (
            float(np.median(put_ivs) - np.median(call_ivs))
            if put_ivs and call_ivs
            else np.nan
        )
        oi_col = chain["_oi_known"].where(chain["_oi_known"].fillna(0) > 0, chain["oi"])
        pe_oi = oi_col.loc[chain["option_type"] == "PE"].sum(min_count=1)
        ce_oi = oi_col.loc[chain["option_type"] == "CE"].sum(min_count=1)
        pe_vol = chain.loc[chain["option_type"] == "PE", "volume"].sum()
        ce_vol = chain.loc[chain["option_type"] == "CE", "volume"].sum()
        pcr_oi = float(pe_oi / ce_oi) if np.isfinite(pe_oi) and np.isfinite(ce_oi) and ce_oi > 0 else 1.0
        pcr_depth = float(pe_vol / ce_vol) if ce_vol and ce_vol > 0 else 1.0
        prev_c = prev_close.get(session, np.nan)
        overnight_gap_bps = (day_open / prev_c - 1.0) * 1e4 if np.isfinite(prev_c) and prev_c > 0 else np.nan
        prior_pos = prior_range_pos.get(session, np.nan)
        rv = rv20.get(session, np.nan)
        iv_rv = atm_iv / rv if np.isfinite(atm_iv) and np.isfinite(rv) and rv > 0 else np.nan

        score = (momentum_bps if np.isfinite(momentum_bps) else 0.0) + 25.0 * orb_up - 25.0 * orb_down
        side = "CE" if score >= 0 else "PE"
        # Forward option return: ATM contract selected by the primary direction.
        opt_session = opt_by_session.get(session)
        fwd_return = np.nan
        if opt_session is not None and not opt_session.empty:
            side_strike = atm_strike
            candidates = opt_session[
                (opt_session["option_type"] == side) & np.isclose(opt_session["strike"], side_strike)
            ]
            if candidates.empty:
                side_chain = opt_session[opt_session["option_type"] == side]
                if not side_chain.empty:
                    side_strike = min(
                        side_chain["strike"].unique().tolist(), key=lambda s: abs(s - spot)
                    )
                    candidates = side_chain[np.isclose(side_chain["strike"], side_strike)]
            if not candidates.empty:
                entry_bars = candidates[candidates["minute"] <= int(decision_minute)]
                future_bars = candidates[
                    (candidates["minute"] > int(decision_minute))
                    & (candidates["minute"] <= int(decision_minute) + int(horizon_minutes))
                ]
                if not entry_bars.empty and not future_bars.empty:
                    entry_price = float(entry_bars.sort_values("bar_ms").iloc[-1]["close"])
                    future_price = float(future_bars.sort_values("bar_ms").iloc[-1]["close"])
                    if entry_price > 0 and future_price > 0:
                        fwd_return = future_price / entry_price - 1.0

        session_rows.append(
            {
                "date": session,
                "session": session,
                "expiry": expiry,
                "decision_minute": int(decision_minute),
                "spot": spot,
                "atm_strike": atm_strike,
                "side": side,
                "orb_breakout_up": orb_up,
                "orb_breakout_down": orb_down,
                "orb_width_bps": or_width_bps,
                "momentum_bps": momentum_bps,
                "reversion_bps": reversion_bps,
                "atm_iv": atm_iv,
                "rv_20d": rv,
                "iv_rv_ratio": iv_rv,
                "iv_skew": iv_skew,
                "pcr_oi": pcr_oi,
                "pcr_depth": pcr_depth,
                "overnight_gap_bps": overnight_gap_bps,
                "prior_day_range_position": prior_pos,
                "primary_signal": score,
                "forward_return": fwd_return,
            }
        )
    panel = pd.DataFrame(session_rows)
    if max_sessions is not None and max_sessions > 0:
        panel = panel.tail(int(max_sessions)).reset_index(drop=True)
    if panel.empty:
        return ScreenResult(pd.DataFrame(), pd.DataFrame(), panel)
    result = _screen_long(
        panel,
        OPTIONS_FEATURES,
        forward_col="forward_return",
        date_col="date",
        cross_sectional=False,
        periods_per_year=252.0,
    )
    return result


# ---------------------------------------------------------------------------
# Intraday cash factors
# ---------------------------------------------------------------------------


def screen_intraday_factors(
    intraday_data: dict[str, Any],
    decision_minutes: Sequence[int] | None = None,
    horizon_minutes: int = 30,
    lookback_minutes: int = 20,
    range_minutes: int = 15,
) -> ScreenResult:
    """Compute prior-day context and intraday causal features for cash names."""
    minute_df = intraday_data.get("minute_bars", pd.DataFrame())
    daily_df = intraday_data.get("daily_bars", pd.DataFrame())
    if minute_df.empty or daily_df.empty:
        return ScreenResult(pd.DataFrame(), pd.DataFrame(), pd.DataFrame())
    if decision_minutes is None:
        decision_minutes = (585, 615, 645, 705, 765, 825)
    decisions = sorted({int(m) for m in decision_minutes})

    daily = daily_df.sort_values(["instrument_key", "day"]).copy()
    daily["day"] = pd.to_datetime(daily["day"]).dt.normalize()
    grp = daily.groupby("instrument_key", sort=False)
    prev_close = grp["close"].shift(1)
    tr = pd.concat(
        [
            daily["high"] - daily["low"],
            (daily["high"] - prev_close).abs(),
            (daily["low"] - prev_close).abs(),
        ],
        axis=1,
    ).max(axis=1)
    daily["atr_20d"] = tr.groupby(daily["instrument_key"]).transform(
        lambda s: s.rolling(20, min_periods=10).mean()
    )
    daily["avg_volume_20d"] = grp["volume"].transform(
        lambda s: s.rolling(20, min_periods=10).mean()
    )
    daily["prev_close"] = prev_close
    daily["atr_20d_bps"] = (daily["atr_20d"] / prev_close * 1e4).replace(
        [np.inf, -np.inf], np.nan
    )
    daily["ret_5d_bps"] = (prev_close / grp["close"].shift(5) - 1.0) * 1e4
    daily["dist_high_20d_bps"] = (
        prev_close / grp["high"].transform(lambda s: s.rolling(20, min_periods=10).max()) - 1.0
    ) * 1e4
    daily["prev_high"] = grp["high"].shift(1)
    daily["prev_low"] = grp["low"].shift(1)

    # Prior-day context keyed by instrument, available only from days < session.
    context_cols = [
        "instrument_key",
        "day",
        "prev_close",
        "atr_20d_bps",
        "ret_5d_bps",
        "dist_high_20d_bps",
        "avg_volume_20d",
    ]
    daily_ctx = daily[context_cols].dropna(subset=["prev_close"]).copy()
    daily_ctx = daily_ctx.sort_values(["instrument_key", "day"])
    ctx_groups = {
        key: group.reset_index(drop=True)
        for key, group in daily_ctx.groupby("instrument_key", sort=False)
    }

    minute_df = minute_df.sort_values(["session", "instrument_key", "bar_ms"]).copy()
    panel_rows: list[dict[str, Any]] = []
    for (session, key), bars in minute_df.groupby(["session", "instrument_key"], sort=False):
        bars = bars.sort_values("bar_ms").reset_index(drop=True)
        if bars.empty:
            continue
        day_open = float(bars.iloc[0]["open"])
        close_arr = bars["close"].to_numpy(dtype=float)
        high_arr = bars["high"].to_numpy(dtype=float)
        low_arr = bars["low"].to_numpy(dtype=float)
        vol_arr = bars["volume"].to_numpy(dtype=float)
        minute_arr = bars["minute"].to_numpy(dtype=int)
        if not np.isfinite(day_open) or day_open <= 0:
            continue
        ctx = ctx_groups.get(key)
        if ctx is None:
            continue
        prior_idx = ctx.index[ctx["day"] < pd.Timestamp(session)]
        if len(prior_idx) == 0:
            continue
        prior_row = ctx.loc[prior_idx[-1]]
        prev_c = float(prior_row["prev_close"])
        if not np.isfinite(prev_c) or prev_c <= 0:
            continue
        overnight_gap_bps = (day_open / prev_c - 1.0) * 1e4

        for decision_minute in decisions:
            idx = np.searchsorted(minute_arr, int(decision_minute), side="right") - 1
            if idx < 0:
                continue
            current = float(close_arr[idx])
            if not np.isfinite(current) or current <= 0:
                continue
            lb_idx = max(0, idx - int(lookback_minutes))
            ref = float(close_arr[lb_idx])
            move_bps = (current / ref - 1.0) * 1e4 if ref > 0 else np.nan
            window = close_arr[max(0, idx - int(lookback_minutes) + 1) : idx + 1]
            lo = float(np.nanmin(window))
            hi = float(np.nanmax(window))
            range_pos = (current - lo) / (hi - lo) if hi > lo else 0.5
            typical = (high_arr[: idx + 1] + low_arr[: idx + 1] + close_arr[: idx + 1]) / 3.0
            vol_slice = vol_arr[: idx + 1]
            total_vol = float(np.nansum(vol_slice))
            if total_vol > 0:
                vwap = float(np.nansum(typical * vol_slice) / total_vol)
            else:
                vwap = current
            above_vwap_bps = (current / vwap - 1.0) * 1e4 if vwap > 0 else np.nan
            minutes_open = max(int(decision_minute) - 555, 1)
            avg_daily_vol = float(prior_row["avg_volume_20d"])
            fraction = min((minutes_open / 375.0) ** 0.7, 1.0)
            if np.isfinite(avg_daily_vol) and avg_daily_vol > 0 and fraction > 0:
                rel_volume_tod = total_vol / (avg_daily_vol * fraction)
            else:
                rel_volume_tod = np.nan
            ret_start = max(0, idx - int(lookback_minutes))
            price_window = close_arr[ret_start : idx + 1]
            if len(price_window) > 1:
                ret_window = (
                    price_window[1:] / np.maximum(price_window[:-1], 1e-12) - 1.0
                ) * 1e4
                volatility_bps = float(np.nanstd(ret_window, ddof=0))
            else:
                volatility_bps = np.nan
            if hi > lo:
                bar_imbalance = float(
                    np.clip((current - low_arr[idx]) / max(high_arr[idx] - low_arr[idx], 1e-12), 0.0, 1.0)
                )
            else:
                bar_imbalance = 0.5
            future_idx = np.searchsorted(
                minute_arr, int(decision_minute) + int(horizon_minutes), side="right"
            ) - 1
            future_idx = max(future_idx, idx)
            future_price = float(close_arr[future_idx])
            forward_return = (
                future_price / current - 1.0
                if future_idx > idx and future_price > 0 and current > 0
                else np.nan
            )
            panel_rows.append(
                {
                    "date": session,
                    "session": session,
                    "decision_minute": int(decision_minute),
                    "instrument_key": key,
                    "overnight_gap_bps": overnight_gap_bps,
                    "atr_20d_bps": float(prior_row["atr_20d_bps"]),
                    "ret_5d_bps": float(prior_row["ret_5d_bps"]),
                    "dist_high_20d_bps": float(prior_row["dist_high_20d_bps"]),
                    "move_bps": move_bps,
                    "above_vwap_bps": above_vwap_bps,
                    "rel_volume_tod": rel_volume_tod,
                    "range_position": range_pos,
                    "volatility_bps": volatility_bps,
                    "book_imbalance": bar_imbalance,
                    "forward_return": forward_return,
                }
            )
    panel = pd.DataFrame(panel_rows)
    if panel.empty:
        return ScreenResult(pd.DataFrame(), pd.DataFrame(), panel)
    panel["event_time"] = panel["session"].astype(str) + "_" + panel["decision_minute"].astype(str)
    panel["market_move_bps"] = panel.groupby(["session", "decision_minute"])["move_bps"].transform(
        "median"
    )
    panel["market_relative_bps"] = panel["move_bps"] - panel["market_move_bps"]
    panel = panel.replace([np.inf, -np.inf], np.nan)
    # Grouping by event_time makes IC cross-sectional within each minute bucket.
    result = _screen_long(
        panel,
        INTRADAY_FEATURES,
        forward_col="forward_return",
        date_col="event_time",
        cross_sectional=True,
        min_group_size=5,
        periods_per_year=252.0 * len(decisions) / 6.0,
    )
    # market_move_bps is a market-level series; report its time-series IC.
    if "market_move_bps" in panel.columns and not result.summary.empty:
        by_event = panel.groupby("event_time", sort=False).agg(
            market_move_bps=("market_move_bps", "first"),
            forward_return=("forward_return", "mean"),
        )
        if len(by_event) >= 5:
            ts_ic, ts_spread = _time_series_ic(
                by_event["market_move_bps"], by_event[["forward_return"]]
            )
            stats = _ic_stats_from_series(
                ts_ic, periods_per_year=252.0 * len(decisions) / 6.0
            )
            stats.update(
                {
                    "factor": "market_move_bps",
                    "rank_ic": stats["ic_mean"],
                    "top_minus_bottom": float(ts_spread.mean()) if len(ts_spread) else float("nan"),
                    "top_minus_bottom_decile": (
                        float(ts_spread.mean()) if len(ts_spread) else float("nan")
                    ),
                    "top_minus_bottom_ir": float("nan"),
                    "coverage": 1.0,
                    "n_obs": int(len(by_event)),
                }
            )
            mask = result.summary["factor"] == "market_move_bps"
            if mask.any():
                result.summary = pd.concat(
                    [result.summary.loc[~mask], pd.DataFrame([stats])],
                    ignore_index=True,
                )
    return result
