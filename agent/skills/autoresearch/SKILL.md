---
name: autoresearch
description: "Run an evidence-driven search on Nivra's five paper research arenas. Use for each autonomous goal turn."
---

# Run an experiment

Read the current brief first. Read `reference/strategies/RESEARCH_TOOLS.md` for complete tool arguments. Use the logical night and the host's active partition. The memo is optional and can be wrong. The ledger owns scores, quotas and promotion. Only Rust and the desk can change the paper book.

## Choose a baseline

1. Read `goal_status({})`. Prefer an unblocked arena with quota left and no new peak. Use `peak_candidate` and `tonight_peak_candidate` to recover leaders on this evaluator. Check `recent_explore`, `closed_families` and `research_history` for prior failures. A partition change invalidates comparisons with the old partition.
2. Read the shipped `strategy-abi` and `backtest-methodology` skills. Inspect a matching baseline and its params under `reference/strategies/`. Use daily bars for `cash_swing`, the cash action ABI for `cash_intraday` and the matching slot for `options:open`, `options:midday` or `options:afternoon`.
3. Keep each tested version in a separate `strategies/<name>/` folder with `draft.luau`, `draft.json` and a short `STRATEGY.md`. Record the candidate ID, partition, prediction, change, result and decision. Copy a parent before editing it. Pass candidate_id to `research_history` to recover the frozen params and source digest. Compare the digest with the file before editing because a draft can change.
4. Before a paid trial, check the ABI, missing values, causal timing, warm-up, reset, units, costs, feasible size and exits. Run `nivra strategy-check --source strategies/<name>/draft.luau --params strategies/<name>/draft.json --kind action` for action code or use `--kind bar` for swing. A syntax pass alone says nothing about activity or net returns.

## Measure a causal change

Pass `evaluate` the arena, source_path, the **object** from draft.json as params (use only the inner params object for a versioned file), and parent_candidate (null for the baseline). Never pass a JSON string or a params file path as params. A child identifies its actual parent in the same arena. Change one mechanism or one meaningful variable at a time. Keep everything else fixed.

Use `parent_comparison` to compare the child's trades, drawdown and net with
the parent. The parent must have a scored Explore result on the active
partition and evaluator. For `research_parent_unavailable`, evaluate that
baseline first. For `research_parent_mismatch`, recover the original parent
from `research_history`. The host rejects both before reserving a trial.

Example hypothesis: wider spreads erase the entry edge. Predict that a stricter spread filter will improve stressed net returns without concentrating profits in a few days. Compare the parent and child on the same partition. Examine the normal and doubled spread scenarios, trade count, active sessions, drawdown, yearly net, fold consistency and gate reason. If the change removes almost all activity or only improves the best day, discard it. If the effect is stable, check a nearby value or remove the filter to test whether it matters. Avoid large grids and repeated tiny tweaks. Every distinct trial raises the evidence burden.

| Observation | Next check |
| --- | --- |
| Invalid run or worker failure | Read the failure code. Fix the contract or data prerequisite. A host failure says nothing about the signal. Move to another ready arena if blocked. |
| `params_exceeded` | Too many parameters (`> max_params`, default 16). Collapse redundant thresholds or use frozen standardized weights (`conviction`) instead of tuning dozens of knobs. |
| `insufficient_activity` or `activity_drought` | Annualized trades/yr too low or zero-trade drought too long to pass a 20–30 session Forward test. Widen triggers or test a mechanism that fires cleanly across regimes. |
| No trades | Trace one decision through feature availability, warm-up, time window, spread, signal, whole-lot size and execution refusal. Change only the first failed assumption. |
| Low activity | Count reachable triggers and usable sessions. Check whether one symbol, session or expiry explains the sample. |
| Loss under stress | Compare gross movement with both legs of spread and fees. Test a lower-turnover mechanism or scale size continuously via `conviction` (`0..1`). |
| Drawdown failure | Inspect the worst day and regime concentration. Test an exit or exposure hypothesis (e.g. `bars.market.market_vol_20d_bps` vol-scaling or `obs.options.iv_rv_ratio` / `pcr_oi` regime filters) and compare missed gains as well as losses. |
| Weak paired folds or deflated Sharpe | Compare with the baseline across folds. Drop complexity without a stable benefit. |
| Closed family or identical behavior | Stop that line. A cosmetic edit or an unused parameter cannot produce new evidence. |

## Decide and continue

Use `finding_record` with candidate_id, kind, observation, scope, limitation and next_test. Distinguish a negative result from missing data. Preserve both sides of a comparison. A finding, a repeated score and a failed Explore run do not reset the idle counter. After two consecutive idle goal turns the host pauses that night.

Only a robust Explore pass with `can_request_validation` warrants `request_validation({"candidate_id": ...})`. When blocked, read `validation_blocked` before retrying. Check for concentration, adequate activity and both spread scenarios first. The host freezes source, parameters and holdout. A queued request belongs to the host. Never use validation as a parameter search or infer its returns. A pass still needs forward evidence and selection.

Continue with a justified child, an independent mechanism or another ready arena. Stop when the host intervenes, the budget is spent, or you can name the reason no useful experiment remains. Never claim a trade or profit from research. A procedure reproduced on two distinct experiments may be proposed in `skills-proposed/<name>/SKILL.md` with name, description and findings frontmatter for review.
