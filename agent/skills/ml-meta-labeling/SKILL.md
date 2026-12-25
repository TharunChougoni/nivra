---
name: ml-meta-labeling
description: Local PC ML Alpha Studio workflow for Nivra research. Use when screening causal factors, fitting purged/embargoed triple-barrier meta-labelers, or compiling frozen parsimonious Luau strategies for the five research arenas.
---

# Local PC ML Alpha Studio

The studio reads the local TimescaleDB clone (`.qa/`) without ever printing or
logging credentials. It runs strictly on the **Explore** partition: 70/30
SHA-256 instrument split (`salt="nivra"`, `explore_mod=7`) and the Explore date
window. Validate data is never touched.

## Layout and commands

- `ml/pyproject.toml` — Python 3.11+, numpy/pandas/scipy/scikit-learn/lightgbm/psycopg.
- `ml/data.py` — connection resolution, bit-exact `InstrumentSplit`, and loaders
  `load_swing_daily`, `load_options_minute`, `load_intraday_minute`.
- `ml/factors.py` — vectorized causal factor/signal IC scanners.
- `ml/meta_label.py` — triple-barrier labels, `PurgedKFold`, pruned L2 logistic
  meta-labeler plus shallow LightGBM diagnostic.
- `ml/export_luau.py` — compiles ≤6-feature linear models into frozen-weight
  Luau + `.params.json` (≤12 free params).
- `ml/run_lab.py` — end-to-end CLI with automatic `nivra strategy-check`.
- `scripts/ml-lab.sh` — bootstraps `.venv-ml`, sources `.qa/env.sh`, starts
  `nivra-history-db`, and runs the lab.

```sh
scripts/ml-lab.sh --sleeve swing --out-dir .qa/ml-runs
scripts/ml-lab.sh --sleeve options --out-dir .qa/ml-runs
scripts/ml-lab.sh --sleeve intraday --out-dir .qa/ml-runs
scripts/ml-lab.sh --sleeve all --out-dir .qa/ml-runs
# Fast local trial on a subset while iterating:
scripts/ml-lab.sh --sleeve intraday --max-sessions 40 --out-dir .qa/ml-runs
```

Artifacts live under `.qa/ml-runs/<sleeve>/` (`factors.json`,
`factor_correlation.csv`, `model.json`, `oof.csv`, `.luau`, `.params.json`,
`strategy_report.json`). `.qa/` is git-ignored; never commit models, OOF CSVs or
connection data.

## 1. Factor / signal IC screening

`ml/factors.py` computes strictly causal features only (bar `t` uses data
through `t`; forward return is labelled separately):

- **`cash_swing`** (`archive_bars_luau_v1`): residual momentum (120d skip 10d
  beta-adjusted vs equal-weight market), volatility-managed momentum
  (`ret / vol^2`), downside semideviation improvement, 52-week high proximity,
  short-term pullback inside uptrend, volume-range compression, overnight vs
  intraday return ratio, Amihud illiquidity-adjusted momentum, breadth/vol-20d
  regime momentum, low volatility and turnover trend.
- **`options`**: Nifty opening-range breakout/momentum/reversion triggers,
  Black-Scholes ATM IV, 20d realized vol (`rv_20d`), `iv_rv_ratio`, IV skew,
  `pcr_oi`, `pcr_depth`, `overnight_gap_bps`, prior-day range position.
- **`cash_intraday`**: prior-day context (`overnight_gap_bps`, `atr_20d_bps`,
  `ret_5d_bps`, `dist_high_20d_bps`) plus `move_bps`, market median move,
  `market_relative_bps`, `above_vwap_bps`, `rel_volume_tod`, `range_position`,
  rolling volatility and bar imbalance.

Each scanner reports Spearman RankIC, annualized ICIR, directional hit rate,
top-minus-bottom decile forward return and a factor correlation matrix. Prefer
factors with stable RankIC and use the correlation matrix to avoid stacking
near-duplicate momentum variants. Never add a factor that reads future bars,
current-session future minutes or undisclosed metadata.

## 2. Triple-barrier labeling and purged CV

`ml/meta_label.py` implements López de Prado's triple-barrier method:

- volatility-scaled upper profit target and lower stop loss, plus a time barrier;
- stop wins on an ambiguous bar (`ambiguous_bars` convention);
- `label_binary = 1` when the profit target or signed vertical barrier is
  positive, `0` otherwise.

`PurgedKFold` splits on unique event times, purges every training sample whose
label interval overlaps the test span, and drops training observations starting
inside the post-test embargo (`embargo` sessions after dense session-index
mapping). Do not tune on Validate, and do not skip embargo sessions on
overlapping labels (swing holding 10 sessions needs e.g. `embargo=5`).

## 3. Meta-labeling models

`fit_meta_labeler` prunes candidate features greedily to the strongest **≤6
orthogonal** features (pairwise |Spearman| ≤ 0.75), then fits both:

1. **Heavily L2-regularized logistic regression** on standardized features
   (`LogisticRegression(C=0.25)` by default) — this is the exported model.
2. **Shallow regularized LightGBM** (`max_depth=2`, `num_leaves=4`,
   `min_child_samples=50`, `reg_lambda=10.0`) — diagnostic benchmark only.

OOF metrics reported: precision, AUC, filtered Sharpe vs raw primary signal,
filtered trade rate, `trades_per_year` and max zero-trade drought in event
periods. Compare the logistic and LightGBM diagnostics; if the tree model does
not beat the linear model out-of-fold, keep the simpler linear model.

Artifacts store `features`, `means`, `stds`, `weights`, `intercept`,
`raw_weights`, `raw_intercept`, `fill_values`, `threshold` and `oof_metrics`.

## 4. Frozen-weight Luau compilation

`ml/export_luau.py` freezes model weights/means/stds/intercept into clean,
self-contained deterministic Luau and writes a `.params.json` with **≤12 free
parameters**.

- `cash_swing`: `archive_bars_luau_v1`, `on_bars(at_ms, split, bars, execution,
  params, state)`. Reads `bars.market` when present with `pcall` fallback,
  keeps warm history rings across `execution.reset`, uses `execution` truth,
  sizes each target with `conviction = clip(2*p - 1, conviction_floor, 1.0)`.
- `options`: `strategy_actions_luau_v1`, `on_observation(obs)`, top-level
  `"sleeve":"options"`. Reads new `obs.options` IV/RV/PCR/prior-day fields with
  `pcall`, falls back to Black-Scholes from `obs.options.rows` and spot bars
  when absent, refuses expiry day, uses `nivra.adjust_tick_paise` /
  `nivra.round_tick_paise`, target clears `round_trip_cost_bps` with margin,
  emits `conviction = clip(2*p - 1, conviction_floor, 1.0)`.
- `cash_intraday`: `strategy_actions_luau_v1`, `on_observation(obs)`. Reads new
  prior-day features from `row.features` with finite fallbacks, respects slots,
  entry cutoff, flat minute and runway, deterministic score/key sorting.

Every export is validated automatically with:

```sh
target/debug/nivra strategy-check --source <file>.luau \
  --params <file>.params.json --kind bar|action
```

## Guardrails

- **Paper only.** Never place live orders or activate a live broker.
- **Explore only.** No Validate queries, no forward peeking, no credential logs.
- **Parsimony.** ≤6 model features, ≤12 free params; extra weights belong only
  in frozen source constants, not params.
- **Activity density.** Check `trades_per_year` and max zero-trade drought; a
  high-AUC meta-labeler that suppresses nearly all trades is not useful.
- **Costs and sizing.** Rust owns validation, cash, fees, fills and protection.
  Target/stop prices must clear spreads and costs; options must check
  `affordable_lots`, `depth_lots`, `quote_age_ms` and `round_trip_cost_bps`.
- **Determinism.** Sort picks by score then key/id; never use `math.random`,
  unsorted `pairs`, clock or filesystem inside Luau.
