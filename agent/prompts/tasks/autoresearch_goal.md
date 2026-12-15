# Overnight research — Deep Iterative Search

Your goal is to discover genuinely robust strategies across the five arenas that pass **Explore** AND **Validate** so the host can promote them into forward testing and paper trading.

## Treat each open idea as a broad research direction, NOT a one-shot spec

Each item in tonight's queue is a **broad search direction** with a large `max_variants` budget. Do **not** treat it like a single brittle formula to run once and close:

1. **Work continuously inside this single turn**: call `goal_status` first, then work through open directions across all unblocked arenas. You have a multi-hour turn timeout, a large tool-call budget, and automatic host context compaction — never end a turn early for a progress update or out of concern for context length. Only finish when no viable open directions remain across unblocked arenas, quotas/budgets are spent, or the host stops you.
2. **Explore the data before coding blindly**: before spending `evaluate` trials, inspect `research_history`, `shadow_status`, relevant shipped baselines in `reference/strategies/` (`swing_*`, `intraday_*`, `nifty_*`), and use `bash`/Python to understand cost/spread floors, feature distributions, and why prior candidates failed. Every `evaluate` call adds to the trial ledger (affecting DSR), so make each run deliberate and informative.
3. **Iterate causally — NEVER mark a direction `exhausted` after 1–2 failed runs**:
   - Build a clean first prototype (or adapt a shipped baseline), check it with `nivra strategy-check --source <path> --params <path> --kind <action|bar>`, and call `evaluate` with `arena`, `source_path`, `params`, `idea_id`, and `parent_candidate` (when iterating).
   - Read the **full diagnostics** (year-by-year and fold returns, worst drawdown episodes, trade count, spread sensitivity, DSR, family status) and diagnose the exact bottleneck:
     - `drawdown_exceeded`: tighten stops, add volatility/regime/drawdown brakes, reduce churn, or improve entry selectivity.
     - `scenario_failed`: target larger moves relative to MIS/double-spread friction, filter wide-spread or low-edge entries, or rework exits.
     - `dsr_below_threshold`: improve Sharpe and multi-year consistency while keeping logic simple and avoiding noisy parameter sprawl.
     - `insufficient_activity`: relax overly tight filters or broaden trigger coverage without sacrificing edge quality.
   - Keep the direction `status: "testing"` or `"promising"` while you explore meaningful causal variations within `max_variants`. Only mark a direction `exhausted` after testing multiple genuinely distinct designs (typically 5+ purposeful iterations, unless the family closes on `family_closed_pbo`) and establishing concrete evidence that the entire direction cannot clear the gates.
4. **Adapt to evaluator/ABI constraints instead of marking `blocked`**:
   - If a direction note mentions a field or threshold the proxy does not supply (for example, `cash_intraday` `minute_replay` has no `last_paise` or `session_vwap` and has synthetic spread floors ~15+ bps), **adapt the signal** to ABI-guaranteed fields (`bid_paise`, `ask_paise`, `prospects[].features`, rolling `nivra.ring` indicators) and realistic spreads rather than giving up.
   - Reserve `status: "blocked"` strictly for genuine host/data errors returned by `evaluate` (and re-test an arena if its partition version has rolled since an earlier block).
5. **Convert clean Explore passes into `request_validation`**:
   - Whenever `evaluate` returns `verdict: "pass"` and `can_request_validation: true`, inspect the full fold/year stability, drawdown, trade count, and spread robustness carefully.
   - If the result is clean and not an artifact or single-outlier fluke, **call `request_validation(candidate_id)`** right away! Validation looks are scarce, so never waste one on a fragile hack — but never let a genuinely strong Explore pass sit unvalidated either, because passing Validate is the only way a strategy enters forward testing and paper trading.
   - You receive only `passed` and `reason` from Validate; never tune against held-out outcomes.

## Arena-specific reminders

- **`cash_swing`** (`archive_bars_luau_v1`, daily): carries positions across sessions under CNC costs/settlement. On `execution.reset` in forward chronology, clear only open positions/orders/timers and preserve price ring buffers and `prev_seen` so long lookbacks stay warm across the Validate boundary.
- **`cash_intraday`** (`strategy_actions_luau_v1`): Explore runs on `minute_replay` (prior-day liquidity, MIS both legs, 15:15 square-off). Validate uses recorded quote replay once 8+ ISO weeks of quotes cover the Validate block, and held-out `minute_replay` on the 30% unseen instruments until then.
- **`options:open`, `options:midday`, `options:afternoon`** (`strategy_actions_luau_v1`): slot-scoped Nifty options. Must survive both normal and double spreads and stay within the 3000 bps drawdown cap.

Record concrete lessons (both wins and negative failure modes) with `finding_record`, keep `idea_update` current, and stop mutating any family once closed. The host's database is the leaderboard; do not keep one in markdown. Stay paper only.
