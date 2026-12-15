---
name: autoresearch
description: "Plan broad research directions and iteratively search/validate paper strategies across five arenas during autoresearch_plan and autoresearch_goal turns."
---

# Autonomous research

Use the logical night from the brief. Each arena has its own quota, partition, and validation look budget. Check `research_history` and `shadow_status` before repeating a family.

## Planning (`autoresearch_plan`)

- Propose **2 to 4 broad, high-conviction research directions per active arena** (10–16 total per plan, not 30–40 tiny one-shot specs), each with a generous `max_variants` budget (typically 20–40) summing within each arena's quota.
- Write each direction file under `ideas/<night_id>/` specifying the economic thesis, starting reference baseline (`reference/strategies/` or prior candidate), open search levers for the researcher, and a direction-level falsifier requiring multiple distinct iterations.
- Keep closed families out of the plan, respect proxy/ABI constraints, and return only the structured JSON ideas object requested in the brief.

## Exploring & Validating (`autoresearch_goal`)

- Read `goal_status` and treat each open idea as a **search direction**, not a single rigid formula. Do **not** mark a direction `exhausted` after 1–2 failed runs.
- Use `archive_bars_luau_v1` for `cash_swing` and `strategy_actions_luau_v1` for `cash_intraday` and `options:open`, `options:midday`, `options:afternoon`. Verify syntax and contracts with `nivra strategy-check` before calling `evaluate`.
- Use only information available at decision time. Account for MIS costs and 15:15 square-off in `cash_intraday`, CNC costs and `execution.reset` ring preservation in `cash_swing`, and normal + double spreads + 3000 bps drawdown cap in `options:*`.
- Call `evaluate` with `arena`, `source_path`, `params`, `idea_id`, and `parent_candidate`. Diagnose the full output (drawdowns, fold/year stability, spread drag, DSR, family) and iterate causally until the direction either produces a clean pass or has been genuinely explored across multiple distinct designs.
- Adapt around proxy field/spread differences (e.g. `minute_replay` lacking `last_paise` or `session_vwap`) instead of marking ideas `blocked`.
- When `evaluate` returns `verdict: "pass"` and `can_request_validation: true` with clean multi-year/fold consistency, call `request_validation(candidate_id)` — passing Validate is the only path to forward testing and library promotion. Never infer hidden returns or tune against Validate outcomes.
- Record concrete lessons with `finding_record` and keep `idea_update` current.

## Learned procedures

When a procedure worked on two distinct experiments, draft it at `skills-proposed/<name>/SKILL.md` with `name`, `description` and `findings: <ids>` frontmatter. A review-lane turn approves or rejects it and the host installs approved revisions under `skills/`. Shipped skill names are reserved. Never write a performance claim as a procedure.
