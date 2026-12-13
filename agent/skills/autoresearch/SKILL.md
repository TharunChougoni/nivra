---
name: autoresearch
description: "Plan and evaluate paper strategies across five arenas during autoresearch_plan and autoresearch_goal turns."
---

# Autonomous research

Use the logical night from the brief. Each arena has its own quota, partition and validation budget. Check research_history and shadow_status before repeating a family. During planning, write causal rules and falsifiers in ideas/<night_id>/ and return the structured ideas object requested in the brief. Keep closed families out of the plan.

During a goal turn, read goal_status and the selected idea. Implement one change at a time. Use archive_bars_luau_v1 for cash_swing and strategy_actions_luau_v1 for cash_intraday and options:open, options:midday or options:afternoon. Check the source with nivra strategy-check. Use only information available at the decision time. Account for both MIS legs and the intraday square-off.

Call evaluate with arena, source_path, params and the relevant idea_id and parent_candidate. The host owns the dates, instrument split and spread policy. Compare Explore drawdowns, fold wins, stressed costs and daily performance against the parent. A minute proxy cannot qualify a strategy. Record failures with finding_record and keep idea_update current.

Reserve scarce validation looks for robust candidates with can_request_validation. Pass only candidate_id to request_validation. Treat passed and reason as the entire result. Never infer hidden returns or retry a spent look. The host runs forward tests and updates the library. Move to another arena when one is blocked.

## Learned procedures

When a procedure worked on two distinct experiments, draft it at
`skills-proposed/<name>/SKILL.md` with `name`, `description` and
`findings: <ids>` frontmatter. A review-lane turn approves or rejects it and
the host installs approved revisions under `skills/`. Shipped skill names are
reserved. Never write a performance claim as a procedure.
