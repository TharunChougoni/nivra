# Model lanes

Nivra runs language models through the TypeScript `pi` package under `agent/` in three lanes.
Each lane has its own session directory (`model/agent/pi/<lane>/`), prompt (`agent/prompts/<lane>.md`), model, and daily budget.
Pi handles provider calls, sessions, compaction, and usage tracking.
Rust handles scheduling, briefs, tool schemas, budgets, and choice validation.

| Lane | Role | Responsibility | Turn output |
| --- | --- | --- | --- |
| `desk` | `portfolio` | Pre-open choices, option slots, and intraday cash loss steps | `strategy_select` for sleeve and slot |
| `research` | `researcher` | Requests, after-close research, agenda, and five-arena loop | Report, workspace files, and evaluations |
| `review` | `reviewer` | Post-seal session review once per day | Redacted review memory for next session |

Two `pi` processes serve the lanes: a persistent `desk` process and a shared background process for `research`, `review`, and the nightly research loop.
A desk turn never waits behind research.

## Prompts and skills on disk

All lane and task prompts load fresh from disk on every turn. No compiled prompt strings remain.

- Lane identity prompts: `agent/prompts/{desk,research,review}.md`.
- Research behavioral instructions: `agent/prompts/AGENTS.md` (plus an optional workspace `AGENTS.md`), loaded via pi's `getAgentsFiles()` on `research` turns and reloaded live on disk edits.
- Task playbooks: `agent/prompts/tasks/*.md` (including `pre_open.md`, `schedule.md`, `strategy_health_losing.md`, `after_close.md`, `seal.md`, `autoresearch_plan.md`, `autoresearch_goal.md`, `autoresearch_goal_continuing.md`, and `skill_review.md`).
- Shipped skills: `agent/skills/*/SKILL.md` (`autoresearch`, `backtest-methodology`, `regime-check`, `strategy-abi`, `strategy-library`, `strategy-review`).
- Learned skills: written to `skills-proposed/<name>/SKILL.md` and copied to `skills/` only after a `review` lane approval.

## Configure the lanes

Configure `planner.agent` in `paper.json` with `"mode": "paper"` and a required `desk` lane (`pi_paper_desk_lane_required` otherwise).
See [packaging/rust/agent-settings.example.json](../packaging/rust/agent-settings.example.json) and [packaging/rust/CONFIGURATION.md](../packaging/rust/CONFIGURATION.md).

| Field | Rule |
| --- | --- |
| `node`, `entry`, `agent_dir`, `prompts` | Absolute paths (`entry` points to `agent/dist/src/main.js`). |
| `pass_env` | Up to 16 environment variable names passed to `pi`. `HOME` is set to `agent_dir`. |
| `lanes.<lane>.model` | `provider`, `id`, and optional `thinking` (`off` to `xhigh`). |
| `lanes.<lane>.fallback` | Optional fallback model (different from `model`). |
| `daily_calls`, `daily_cost_usd` | Required positive daily limits enforced in `model/agent/usage.json`. |
| `turn_timeout_ms` | 1,000 to 3,600,000 ms (default 180,000). |
| `max_tool_calls` | 1 to 200 bridged tool calls per turn (default 40). |
| `compact_at_tokens` | Optional compaction threshold (32,000 to 2,000,000 tokens). |
| `background_idle_ms` | Idle shutdown timer for the background `pi` process (default 600,000). |

Keep `agent_dir` under a writable state directory because `nivra-paper.service` runs with `ProtectHome=read-only`.
Sign in with `PI_CODING_AGENT_DIR=AGENT_DIR pi auth login <provider>`.

## Triggers

Each trigger writes a durable `lane_job` row in `research.sqlite` before any turn starts.

| Trigger | Lane | Fires when |
| --- | --- | --- |
| `pre_open` | `desk` | Once at `desk.pre_open_minute` (09:00 IST) when history, universe, and book are ready. |
| `strategy_health` | `desk` | Once per intraday cash loss step in `desk.losing_steps_bps` (default 100 and 200). |
| `schedule` | `desk` | Once per options slot entry start (`open`, `midday`, `afternoon`). |
| `request` | `research` | The desk lane queues a research request (`max_open_requests` = 4, `request_ttl_ms` = 2 h). |
| `after_close` | `research` | Once per session after close and review. |
| `agenda` | `research` | Review finished with agenda items. |
| `seal` | `review` | Once per session after the book seals. |

A desk choice lands in `desk_decision` (the desk mailbox) in `research.sqlite`.
The controller applies valid rows atomically against `sleeve_writer` generation, risk latches, and owner pins.
Refusal codes include `desk_decision_session_ended`, `desk_decision_out_of_window`, `desk_decision_risk_latched`, `desk_decision_superseded`, `swing_plan_frozen`, and `desk_decision_stale_generation`.

### Strategy health

The host handles worker failures independently of `pi`.
At least 5 calls and a 50% failure rate in the last 20 calls switch the sleeve to the next unused configured fallback or stand down.
A missed desk deadline keeps the eligible incumbent, selects an unused fallback, or stands down.
Host stand-downs and fallbacks bypass risk latches because they only lower risk.

### Who enters option positions

The desk calls `strategy_select` with `sleeve: "options"` and the requested slot (`open`, `midday`, `afternoon`).
It may pick an eligible version ID, `fallback:<name>`, or `null` to stand down.
Only a choice matching the active slot applies. Protection and flattening continue across slot boundaries.

### Option chain signals

With `nifty_options.enabled`, the host records near-ATM option chain signals to `option_evidence` as `gate` rows.
Thresholds live under `agent.triggers.fo`: `spot_move_bps` (30), `premium_move_bps` (1,500), `oi_shift_pct` (10%), and `cooldown_ms` (10 min).
Signals start no model turn and open no trade.

## Tools

| Tool | Lanes | Purpose |
| --- | --- | --- |
| `evidence`, `snapshot`, `prospects`, `rank`, `features`, `portfolio`, `session`, `decisions` | All | Read frozen evidence, fresh quotes, scanner state, book cash/holdings, clock, and recorded decisions. |
| `analysis`, `research_status`, `research_result` | All | Queue and read registered analysis tasks. |
| `list`, `read` | `desk`, `review` | Read workspace files safely. |
| `strategy_select` | `desk` | Choose an eligible version, `fallback:<name>`, or `null` from `desk_menu`. |
| `research`, `research_cancel` | `desk`, `research` | Queue or cancel a research request. |
| `goal_status`, `evaluate`, `request_validation`, `shadow_status`, `research_history`, `finding_record` | `research` | Drive the five-arena autonomous research loop. |
| `backtest`, `backtest_status`, `backtest_result`, `backtest_cancel` | `desk`, `research` | Run diagnostic quote replays or `archive_bars` jobs. |
| `search`, `fetch`, `news` | `desk`, `research` | Opt-in SSRF-guarded public HTTPS web tools (`planner.web_tools`). |
| `bash`, `read`, `write`, `edit`, `grep`, `find`, `ls` | `research` | Native `pi` coding tools inside the research workspace. |

### Research coding tools

When `workspace.enabled` is true, `research` turns receive `native_tools.cwd` pointing to `<sessions_root>/research/workspace/`.
Other lanes remain bridge-only (`protocol_native_tools_refused`).
Native coding tools have shell and network access, so treat files readable by the service user as exposed to the research model.
Strategies executed by `backtest` or the paper controller still run inside the no-network hardened worker.
`max_tool_calls` bounds bridged calls only; `turn_timeout_ms`, `daily_calls`, and `daily_cost_usd` bound native work.

## Budgets, fallback, and nightly desk grades

- **Budgets:** `daily_calls` counts provider responses (not turns). `daily_cost_usd` counts reported cost. Exhausting either aborts the turn with `agent_budget_exhausted`.
- **Fallback:** A turn switches to `lanes.<lane>.fallback` only on pre-output `quota`, `auth`, or `rejected` errors. It never falls back on timeout, 5xx, abort, or budget limits.
- **Provider circuit breaker:** A quota or rate-limit error parks the provider for 1 minute, doubling to 30 minutes.
- **Nightly desk grades:** After the seal, the scoreboard replays each applied desk choice and prior strategy over the same window. Ten comparable sessions with negative total advantage raise one `desk_underperformance` alert.

## Execution refusals

The book stores gate refusals in `execution_refusal` with exact comparison numbers (`facts`) and no credentials or quote bodies.
Desk briefs include the five newest refusals in `execution_refusals`.

## Diagnostics

The secret guard blocks credential-shaped strings in `strategy_select` and `research_request`, and redacts `research_answer`, `review_memory`, and `turn_journal`.
Matches log class, JSON field path, length, and offset (never matched text) to `diagnostics.ndjson`.

Verify the agent setup offline with:

```sh
nivra preflight --config PAPER_CONFIG
nivra agent-check --config AGENT_SETTINGS --fixture fixtures/agent-check.json
nivra agent-turn --config PAPER_CONFIG --lane desk --dry
```
