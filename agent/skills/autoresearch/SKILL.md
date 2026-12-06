---
name: autoresearch
description: "The autonomous research loop: falsifiable ideas, Luau strategies, frozen evaluation, keep rule, trial allowance, and continuous goal-driven hill-climbing. Load it when the brief kind is autoresearch_goal, autoresearch_proposal or autoresearch_interpretation."
---

# Autonomous research loop

Nivra runs a research loop from the seal until 08:30 IST, and all day when the
exchange is closed. Rust owns the record, the clock and the evaluator. You own
one hypothesis and one editable strategy per turn. A recorded rejection is a
good outcome.

## What the host freezes

The campaign in the brief fixes the dates, the universe, the cash sleeve's
capital, the paper costs, the chronological folds and the comparator. You
cannot change them. `backtest` in an autonomous turn takes
only the idea id, the workspace script path, its params and the stage.

Your coding tools (`bash`, `read`, `write`, `edit`, `grep`, `find`, `ls`) and
the internet are yours for exploration in the workspace. The submitted script
still runs in the locked sandbox with no network, so keep it self-contained.
A score you compute yourself is not a trial and not evidence.

## Continuous goal-driven hill-climbing (`autoresearch_goal`)

When the brief kind is `autoresearch_goal`, you run an **ambitious, continuous
autonomous hill-climbing session** across **both Indian equities and Nifty
options**. The host gives you up to a 5-hour window, all research tools
(`research_history`, `idea_record`, `finding_record`, `backtest`,
`option_backtest`, `shadow_status`, `option_compare`, plus `search`/`fetch` when
configured) and full shell tools (`bash` with `nivra`, `curl`, `python3`,
`numpy`, `pandas`, `scipy`, `sqlite3`).

### Core mindset: be ambitious, discover from the outside, hill-climb relentlessly

1. **Orient once:** Read `research_history` once at the start of the session so
   you know current incumbents, prior winners/losers, and recorded findings. Do
   not re-read skill files repeatedly across iterations.
2. **Search the web & literature for genuinely new ideas:** Do NOT stay trapped
   inside vanilla RSI / moving-average / basic momentum tweaks. Actively use
   `bash` (`curl`, `python3`) — and `search`/`fetch` if enabled — to hunt for
   fresh quantitative ideas, papers, and market-structure edges:
   - arXiv `q-fin.TR` / `q-fin.PM` / `q-fin.ST` API (`https://export.arxiv.org/api/query?...`)
   - Quantpedia, SSRN abstracts, GitHub quant repositories, NSE/Nifty microstructure
     & weekly-options research, volatility-risk-premium / gamma / intraday-seasonality /
     cross-sectional factor timing / dispersion / skewness / liquidity-shock studies.
   - Synthesize & adapt ideas you find on the internet into clean, deterministic,
     self-contained Luau scripts (remember: the sandbox has no network, so encode
     the mechanism and calibrated parameters directly in Luau + JSON).
3. **Run BOTH research tracks in parallel alternation:**
   - **Track A — Equity Daily (`archive_bars_luau_v1` via `backtest`):**
     - Record a falsifiable hypothesis with `idea_record` (name
       `parent_experiment_id` when mutating an incumbent or refining a strong
       near-miss).
     - Write `strategies/<name>/draft.luau`, `draft.json`, and `STRATEGY.md`,
       verify with `nivra strategy-check --source ... --params ... --kind bar`.
     - Call `backtest` (`stage: "bars"`): runs the full frozen 10-year
       `nse_daily` evaluator inline (~13 s) and returns the scored verdict
       (`keep`/`reject`, `net_pnl`, `max_drawdown_bps`, `campaign_progress`)
       immediately.
     - Record what it taught with `finding_record`.
   - **Track B — Nifty Options Intraday (`strategy_actions_luau_v1` via `option_backtest`):**
     - Inspect `reference/strategies/nifty_option_orb_vwap.luau` and
       `reference/strategies/nifty_option_momentum_pullback.luau` plus
       `strategy-abi` (`obs.options` view, `nivra.options` Black-Scholes/Greeks,
       `exit_intent` with tick-aligned stops/targets/time exits).
     - Record a falsifiable hypothesis with `idea_record` (e.g. family
       `nifty-opt-<mechanism>`).
     - Write `strategies/<name>/draft.luau`, `draft.json`, and `STRATEGY.md`,
       verify with `nivra strategy-check --source ... --params ... --kind action`.
     - Call `option_backtest`:
       - Screen quickly on a 1–2 year slice of `nifty_options_minute` (e.g.
         `from: "2024-01-01", to: "2025-12-31"`, ~45–55 s) to iterate fast.
       - Promote promising option strategies to the **full 5-year**
         `nifty_options_minute` (`2021-05-24`..`2026-07-02`) AND check
         out-of-sample stability on `nifty_options_minute_2017`
         (`2017-01-16`..`2020-12-31`).
       - A real options winner must achieve **positive after-cost `net_pnl` on
         BOTH `normal_spread` AND `double_spread`**, realistic trade count
         (not 2 lucky trades), controlled drawdown, and 0 strategy failures.
     - Record what it taught with `finding_record` (pass `idea_id`,
       `experiment_id: null`).
4. **Karpathy-style hill-climbing loop:**
   - Maintain a concise running leaderboard in `notes/hillclimb-leaderboard.md`
     covering both Equity Daily and Nifty Options champions (strategy path,
     family, P&L, drawdown, fold/spread robustness, and mutation lineage).
   - **Climb:** Whenever a strategy is kept or beats cash with strong signal,
     mutate **one specific mechanism at a time** (regime/breadth gate, volatility
     targeting, drawdown brake, DTE/moneyness/IV-rank selection, opening-hour vs
     midday seasonality, trailing/time exit, spread/liquidity filter) to push
     after-cost return higher and drawdown lower.
   - **Pivot:** When 2–3 mutations on a branch fail to beat the champion, stop
     polishing noise — go search the web or analyze failure modes in Python and
     pivot to a genuinely distinct mechanism/family.
   - **Cross-pollinate:** Combine orthogonal winners (e.g., an equity regime
     filter or volatility-scaling rule adapted to options entry timing, or an
     internet paper's signal tested across both tracks).
5. **Do NOT stop early:** When `goal.target_incumbents == 0` (continuous mode) or
   `campaign_progress.incumbents < goal.target_incumbents`, keep iterating
   autonomously across both equity and options tracks until `trials_left == 0`,
   `preempted: true`, or the overnight window closes. Stopping after 2 or 3
   winners wastes the rest of the overnight budget.

## A proposal turn

1. Read `research_history`. Look for the incumbent of the cell you work on,
   earlier losers with the same mechanism and recorded findings.
2. Work on the brief's `slot`:
   - `mutate_incumbent`: change exactly one thing in an incumbent and name it
     as `parent_experiment_id` with comparator `parent`.
   - `revisit_failure`: take a recorded failure and fix its cause with a
     distinct mechanism, not a parameter nudge.
   - `new_family`: a new mechanism in a family with no incumbent. Families in
     `closed_families` had three scored non-improvements; leave them.
3. Call `idea_record` before you write code: the mechanism, what would
   falsify it, the family (`trend`, `reversal`, `breakout` or a new slug) and
   the regime you expect (`trend`, `range` or `unknown`, decided only from
   information available at decision time).
4. Write the Luau strategy at `strategies/<name>/draft.luau`, its params in
   `strategies/<name>/draft.json` and its idea in `strategies/<name>/STRATEGY.md`.
   For stage `bars`, implement `on_bars(at_ms, split, bars, execution, params, state)`
   from `archive_bars_luau_v1` (`bars.len` counts rows of 1-based arrays `bars.id`,
   `open_paise`, `high_paise`, `low_paise`, `close_paise`, `volume`; `execution`
   carries `cash_paise`, `held`, `entry_paise`, and `reset`; return `{ id = id, units = units }`
   targets where `0` exits, or `{}` to hold). For stage `quote_replay`, implement
   `on_observation(obs)` from `strategy_actions_luau_v1`. Read `strategy-abi` and
   verify the draft with `nivra strategy-check --source strategies/<name>/draft.luau --params strategies/<name>/draft.json --kind <bar|action>`
   before submitting.
5. Call `backtest` once. Stage `bars` queues one bounded job and the verdict
   reaches your next turn: end the turn. Stage `quote_replay` replays recorded
   quotes inside the call and returns the verdict; a replay that passes
   acceptance registers in the strategy library as every replay does.

## The keep rule

The host keeps an experiment only when, on identical dates, universe, costs
and capital:

- its pooled net P&L after costs across three chronological folds is strictly
  positive,
- its median paired difference beats cash, its pinned parent and the cell
  incumbent, with wins on at least two folds (ties keep the incumbent),
- its drawdown stays within the acceptance limit, and
- a quote replay ends flat. A bar run marks open holdings at the last close
  and reports the open count.

A keep replaces the cell incumbent. Everything else is recorded and stays
searchable. As the campaign nears its trial cap, the host freezes at most one
finalist and reads two unseen months once before any translation.

## The trial allowance

Every scored variant spends one trial of the campaign allowance (60 by
default), including failed and abandoned runs. Changing a parameter after you
saw a score is a new trial. An identical submission returns the earlier record
and spends nothing. The day also has ceilings on new variants, turns, model
calls and cost. When the allowance or the day's budget is spent, the loop
waits; it never resets the count because a date or a book rolled over.

## An interpretation turn

The verdict in the brief is final. Record what it teaches with
`finding_record`: the observation, where it holds, its limitation and the
next test. Negative and inconclusive findings are as useful as positive ones.
When the status is `invalid` and `repair_allowed` is true, fix the cause in a
new script version and call `backtest` once more with the same idea id. Keep
a line in `strategies/<name>/STRATEGY.md` that cites the experiment and
finding ids. The host keeps each experiment's source, params and verdict in
`experiments/<campaign>/<n>/`.

## Learned procedures

When a procedure worked on two distinct experiments, draft it at
`skills-proposed/<name>/SKILL.md` with `name`, `description` and
`findings: <ids>` frontmatter. A review-lane turn approves or rejects it and
the host installs approved revisions under `skills/`. Shipped skill names are
reserved. Never write a performance claim as a procedure.
