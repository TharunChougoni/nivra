# Paper configuration

These files are templates for a paper installation. Replace each placeholder
with an installed path. Keep credentials in the application's private files,
never in a template.

| File | Contents |
| --- | --- |
| `paper-current.example.json` | Runtime paper config: account, session, paths, quota journal, the inline `planner`, the three `sleeves`, the cash `paper_costs` stack and the `NSE_FO` stack from [F&O paper costs](../../docs/reference/NSE_FO_PAPER_COSTS.md) |
| `paper-costs.fragment.json` | Copyable `paper_costs` and `paper_costs_by_segment` stacks (cash equity, ETF and `NSE_FO` option rates) |
| `agent-settings.example.json` | The pi `agent` block: `node`, `entry`, `agent_dir` and one model and budget per lane (`desk`, `research`, `review`) |
| `updater.example.json` | Updater remote, paper config path, and `trusted_signers_file` |
| `risk.fragment.json` | Copyable paper `risk` policy for the `planner` block (cash intraday ₹10,000 + options ₹15,000 defaults) |
| `*.fragment.json` | Optional blocks to merge into a reviewed config |

See [agent](../../docs/AGENT.md) for the lane keys and
[operations](../../docs/OPERATIONS.md) for how to apply a config change.

## Updater configuration

The updater config (`updater.example.json`) takes:

| Key | Required | Meaning |
| --- | --- | --- |
| `remote` | yes | Git remote using the `github-nivra:` SSH host alias |
| `paper_config` | yes | Absolute path to the runtime `paper.json` |
| `trusted_signers_file` | yes | Absolute path to an owner-provisioned OpenSSH `allowed_signers` file (`0600`, regular non-symlink file owned by the service user or root) used to verify `release.json.sig` in the `nivra-release` namespace |
| `alert_webhook_file` | no | Optional path to the alert webhook file |

`nivra update` fails closed before staging or activating a release if
`trusted_signers_file` is missing, unreadable, writable by group/others, empty,
or does not verify `release.json.sig` (`release_trust_missing`,
`release_trust_invalid`, `release_signature_missing`,
`release_signature_invalid`). See
[releases and updates](../../docs/OPERATIONS.md#releases-and-updates).

## Agent lanes and triggers

`agent.lanes` takes one block per lane: `desk` (cash strategy supervision,
required for the paper controller), `research` and `review`. Any other lane name
is refused with `planner_config_invalid`. Each lane has its own `model`, optional `fallback`, `daily_calls`,
`daily_cost_usd`, `turn_timeout_ms`, `max_tool_calls` and
`compact_at_tokens`. `agent.background_idle_ms` (10000 to 86400000, default
600000) stops the background pi process (research, review and the research
loop) after it sat idle that long; the desk's process runs for the session.
`max_tool_calls` counts bridged tools. With
`workspace.enabled` the research lane also has pi's own
[coding tools](../../docs/AGENT.md#research-coding-tools), which the time, call
and cost limits bound. Adding or renaming a lane changes the policy hash; the
change binds at the next session rollover.

Trigger thresholds are optional and live under `agent.triggers`:

| Key | Default | Meaning |
| --- | --- | --- |
| `desk.top_k` | 5 | Leading ranks the full-depth research tape watches (1 to 20) |
| `desk.pre_open_minute` | 540 (09:00 IST) | Minute of the pre-open strategy choice, after history preparation |
| `desk.losing_steps_bps` | `[100, 200]` | Increasing intraday cash loss levels, 1 through 10000 basis points of allocation. Each fires once per session; a loss that crosses several steps in one pass fires only the highest and spends the lower ones. An empty list disables loss turns. |
| `desk.pre_close_minute` | 900 | Start of the pre-close phase |
| `desk.strategy_health` | defaults below | Strategy health thresholds |
| `research.request_ttl_ms` | 7200000 | A research request expires after this long |
| `research.max_open_requests` | 4 | Open research requests at most (1 to 32) |
| `review.seal` | true | Run the review after the seal |
| `fo.*` | see below | Option chain signals the host archives |

## Web tools

`planner.web_tools` turns on the `web_search`, `web_fetch` and `news_lookup`
tools for the Desk and research lanes. The block is optional and off by
default. No provider URL or key is compiled in.

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | false | Expose the web tools |
| `provider` | `none` | Search provider: `none`, `searxng`, `brave` or `tavily` |
| `search_url` | unset | Absolute public HTTPS search endpoint, including its path |
| `api_key_file` | unset | Absolute path to the application's private key file. Required for `brave` and `tavily` |
| `news_feeds` | empty | Up to 4 public HTTPS RSS or Atom feeds for `news_lookup` |
| `timeout_ms` | 8000 | Deadline for one call (500 to 30000) |
| `max_calls_per_run` | 6 | Web calls in one agent turn (1 to 32) |
| `min_interval_ms` | 1000 | Minimum spacing between two web calls (0 to 60000) |
| `max_results` | 8 | Search results returned (1 to 20) |

Each provider sends the query in its own way:

- `searxng` sends `GET search_url?q=…&count=…`. Put `format=json` in `search_url`.
- `brave` sends the same `GET` with the key in the `X-Subscription-Token` header.
- `tavily` sends `POST search_url` with the JSON body
  `{"query", "max_results", "search_depth": "basic"}` and the header
  `Authorization: Bearer <key>`. Set `search_url` to
  `https://api.tavily.com/search`.

```json
"web_tools": {
  "enabled": true,
  "provider": "tavily",
  "search_url": "https://api.tavily.com/search",
  "api_key_file": "/var/lib/nivra/secrets/tavily.key"
}
```

Every request goes to the checked public addresses of its host. Private,
loopback and instance-metadata addresses are refused.

## One paper config

`paper.json` is the only config file. The planner, pi lanes and research
policy live inline under `planner`; there is no separate planner file and no
dated chain of planner files. Validate the whole file with
`nivra planner config-check --config PAPER_JSON` and apply it with
`nivra config-apply --config PAPER_JSON --confirm-paper-review`. The file may
be up to 256 KiB.

`config-apply` changes only the planner. Every other setting, such as
`sleeves`, binds the session's book. `config-check` reports
`book_binding: "changed"` for such an edit, which takes effect when the
controller's next rollover reads the file again. `config-apply` cannot
apply it: on an open book it refuses with `book_config_changed_restore_backup`.
See
[change settings outside the planner](../../docs/OPERATIONS.md#change-settings-outside-the-planner).

## Capital sleeves and sizing

The book has three sleeves. Each sleeve spends only its own cash, holds only
its own lots, and has its own loss and drawdown limits.

| Sleeve | Trades | Product | Runs |
| --- | --- | --- | --- |
| `options` | Nifty options from `strategy_execution.options_fallback` | NRML | Today |
| `cash_intraday` | Cash-equity action strategies | MIS | Today |
| `cash_swing` | Cash equity held across sessions (`archive_bars_luau_v1` nightly rebalance) | CNC | Today |

The book's capital is the sum of the three sleeve capitals. There is no
top-level `capital`; the config refuses one as an unknown field. A config
without all three sleeves is invalid.

```json
"sleeves": {
  "options": {
    "capital": "15000",
    "sizing": {"risk_per_trade_bps": 2000, "max_position_bps": 10000,
               "max_positions": 1, "min_order_rupees": "200"},
    "loss_bps": 2000,
    "drawdown_bps": 3000
  },
  "cash_intraday": {
    "capital": "10000",
    "sizing": {"risk_per_trade_bps": 50, "max_position_bps": 4000,
               "max_positions": 3, "min_order_rupees": "200"},
    "loss_bps": 2000,
    "drawdown_bps": 3000,
    "entry_cutoff_minute": 905,
    "square_off_minute": 915
  },
  "cash_swing": {
    "capital": "0",
    "sizing": {"risk_per_trade_bps": 50, "max_position_bps": 2500,
               "max_positions": 4, "min_order_rupees": "200"},
    "drawdown_bps": 1500
  }
}
```

| Key | Range | Meaning |
| --- | --- | --- |
| `capital` | >= 0 | Rupees allocated to the sleeve when a fresh book opens. `0` leaves it unfunded |
| `sizing.risk_per_trade_bps` | 1 to 10000, and at most `loss_bps` for `config-check` | Sleeve equity one buy may lose if its stop fills, fees and exit slippage included |
| `sizing.max_position_bps` | 1 to 10000 | Largest single position, in bps of sleeve equity |
| `sizing.max_positions` | >= 1 | Open positions the sleeve may hold |
| `sizing.min_order_rupees` | >= 0 | A sized buy below this notional is refused with `size_below_min_order` |
| `loss_bps` | 1 to 10000 | Session net loss, in bps of the sleeve's session baseline, that latches the sleeve. Not accepted on `cash_swing` |
| `drawdown_bps` | 1 to 10000 | Marked drawdown below the sleeve's high-water mark that latches the sleeve |
| `entry_cutoff_minute` | IST minute, default `905` (15:05) | `cash_intraday` only: buys at or after it are refused with `mis_entry_cutoff_reached` |
| `square_off_minute` | IST minute, default `915` (15:15) | `cash_intraday` only: open MIS lots sell at the first fresh bid at or after it |
| `slot_schedule` | 3 non-overlapping `{slot, entry_from, entry_until, flatten_at}` windows (default NSE: `open` 560–630/645, `midday` 645–780/795, `afternoon` 795–895/915) | `options` only: entries run in `entry_from..entry_until`, open lots ride stops/targets through `flatten_at`, then hand off (`slot_end`) before the next slot starts (stuck cutoff 10 min after `afternoon.flatten_at`) |
| `sale_credit_bps` | 1 to 10000, default `8000` (80%) | `cash_swing` only: same-day spendable `BuyOnly` credit on delivery CNC sale proceeds (remainder settles D+1) |
| `max_shortfall_bps` | 1 to 5000, default `150` | `cash_swing` only: maximum adverse opening shortfall vs plan reference price before abandoning an order as `abandoned_shortfall` |
| `open_from_minute` / `open_until_minute` | IST minutes, default `555` (09:15) / `585` (09:45) | `cash_swing` only: opening rebalance execution window; orders still pending at `open_until_minute` expire as `abandoned_window` |

`cash_swing` has no `loss_bps`: a swing sleeve holds across sessions, so one
bad day must not stop it buying. Setting `loss_bps` there fails the config
with `unknown field loss_bps`. The MIS minutes must satisfy
`entry_cutoff_minute <= square_off_minute < execution.session_end_minute`,
or the config fails with `mis_window_invalid`. A limit outside 1 to 10000
fails with `sleeve_risk_limit_invalid`. `nivra planner config-check` refuses
a sleeve whose `sizing.risk_per_trade_bps` is greater than its `loss_bps` with
`sleeve_trade_risk_above_loss_limit`, because one trade could then latch the
sleeve's daily loss limit before its own stop fills. The controller still
loads such a file, so a host that has one can install the release: at start
and at each rollover it logs
`sleeve_trade_risk_above_loss_limit sleeve=<sleeve> risk_per_trade_bps=<n> loss_bps=<n> capped_by=daily_loss_room`,
and the daily loss room below caps every buy. `cash_swing` has no
`loss_bps`, so this check does not apply to it.

The runtime sizes every buy from these numbers and the live book. A buy must
carry a stop below its `max_price`. Its units are the most whole lots that
the risk budget, the position cap, the sleeve's cash, its daily loss room and
the displayed depth allow. The daily loss room is the sleeve's `loss_bps`
limit less the sleeve's loss so far this session, measured on the same marks
as the latch, and never below zero. A buy's loss at its stop (units times the
distance from `max_price` to the stop fill, plus both fees) must fit the room.
The buys earlier in the same plan use up the room first. A Nifty option uses the contract lot; cash equity uses one share. A
cash intraday buy is sized with MIS costs: no buy-side STT and an intraday
sale. A strategy buy never names units. Refusals are `sleeve_positions_full`,
`size_below_lot`, `sleeve_cash_insufficient`, `size_stop_not_below_price` and
`sleeve_loss_room_insufficient`, when not even one lot fits the daily loss
room.
An order for a symbol another sleeve holds is refused with
`held_by_other_sleeve`.

The sleeve policies are runtime config, like `execution`. The allocation
ledger is book state: a fresh book records one entry per funded sleeve, and
each sleeve's cash is its allocation plus its sells, minus its buys and fees.
Reconciliation refuses a buy that overdrew its sleeve
(`sleeve_cash_overdrawn`).

### Cash intraday (MIS) session

A `cash_intraday` buy opens an MIS lot. The paper book follows the NSE MIS
rules in live trading and in quote-replay backtests:

- An MIS purchase pays `intraday_buy_bps` STT (`0`) and an MIS sale pays
  `intraday_sell_bps` (`2.5` bps on equity). Neither side pays the
  depository charge, and sale proceeds are spendable at once.
- From `entry_cutoff_minute` (15:05) the sleeve refuses new buys with
  `mis_entry_cutoff_reached`. Sales and protective exits continue.
- From `square_off_minute` (15:15) protection sells every open MIS lot at
  the first fresh bid (at most 2 seconds old), with exit reason
  `mis_square_off`.
- An MIS lot that still has no fresh bid at the session close is not priced.
  The book records a `Mis` to `Cnc` product conversion, carries the lot into
  the next session as CNC, and sells it at the first fresh bid of that session
  with exit reason `conversion_unwind`. That sale is a delivery sale: delivery
  STT and the depository charge apply.

## Paper costs

`paper_costs` is the cash-equity statutory stack. Every field is required and a
missing policy fails with `paper_costs_required`; a schedule with no STT table
for an instrument's class fails with `cost_class_missing`. Merge
[`paper-costs.fragment.json`](paper-costs.fragment.json) for the shipped
defaults, which are the same blocks as `paper-current.example.json`.

| Key | Meaning |
| --- | --- |
| `brokerage_per_order`, `brokerage_bps` | Brokerage per order and in bps of turnover |
| `exchange_bps` | Exchange transaction charge and IPFT, each side |
| `sebi_bps` | SEBI turnover fee, each side |
| `stamp_duty_buy_bps` | Stamp duty, buy side only |
| `gst_bps` | GST on brokerage, exchange and SEBI (`1800` = 18%) |
| `dp_charge_per_sell` | Depository charge, once per delivered sale order |
| `stt` | STT bps per class (`equity`, `etf`, `option`): `delivery_buy_bps`, `delivery_sell_bps`, `intraday_sell_bps` and optional `intraday_buy_bps` (default `0`, the NSE rate). An MIS purchase pays `intraday_buy_bps`; every other purchase pays the delivery rate |
| `stt_rounding` | `nearest_rupee` (STT rule 4, half upward) or `exact` |
| `slippage_bps` | Adverse slippage per side, below 10000 |
| `rounding_increment` | Upward rounding step for the order charge; `null` is exact |

A new session may choose new costs. Resume refuses a changed policy with
`paper_cost_policy_changed`; a legacy book without a stored policy needs a
reviewed `paper_cost_transition`. The fee model, the class split and the
settlement rule are in [paper mandate](../../docs/STRATEGY.md#fees).

## Stream executable depth

Nivra streams on two Upstox sockets, one mode each, because Upstox applies
its key limits per socket. Socket A carries the whole cash universe and the
index keys in LTPC mode. Socket B carries Full depth for holdings, the Nifty
chain, the shortlist and the derivative families. See
[market data](../../docs/MARKET_DATA.md#the-v3-feed).

Set these keys under `planner.discovery.market_feed` in the paper config:

| Key | Value | Meaning |
| --- | --- | --- |
| `mode` | `"ltpc"` | Open socket A |
| `depth_mode` | `"full"` | Stream depth on socket B |
| `max_connections` | `2` | Allow the second socket. With `1`, socket B stays closed and depth comes from REST |
| `shortlist_size` | 1 to 200, default 40 | Socket B slots for holdings and the ranker's shortlist. The research tape rides the same socket after them |
| `derivatives` | see below | Index options and futures streamed as context |

`derivatives` is off until `underlyings` names an index. It is not
serialized at its default, so a planner without it keeps its policy digest.

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `underlyings` | `[]` | up to 8 `NSE_INDEX\|` keys | Index families, highest priority first |
| `strikes_each_side` | 10 | 1 to 50 | Strikes kept on each side of the strike nearest the spot |
| `option_expiries` | 2 | 0 to 4 | Option expiries per index, nearest first |
| `future_expiries` | 2 | 0 to 3 | Futures expiries per index, nearest first |

The largest family set plus `shortlist_size` must fit the 1,500-key Full
limit, and the block needs `depth_mode: "full"` with `max_connections: 2`
(`market_feed_derivatives_need_full_socket`). The
[discovery fragment](scanner-discovery.fragment.json) streams Nifty 50,
Bank Nifty, Fin Nifty and Midcap Nifty: at most 344 keys.

With `depth_mode: "full"` and `max_connections: 2`, no depth REST read runs
for a key socket B carries: held names, the shortlist, the research tape and
the chain read depth from their pushed Full frames. `depth_poll_ms` (default
8000) still paces the read for a key the socket does not carry — a
research-tape name over the 1,500-key budget, or every key while the socket
is down. `/api/v1/summary` reports the split under `market_feed.depth`.

Apply the paper config through the reviewed procedure between sessions.
During the next open session, check `/api/v1/summary`:
`market_feed.sockets.ltpc.state` and `market_feed.sockets.full.state` are
`streaming`, `market_feed.connections` is 2, `market_feed.full_fresh_keys`
is above 0, and each family under `market_feed.sockets.full.families`
reports futures and, once its spot arrives, options.
[Planner policy changes](../../docs/OPERATIONS.md#change-the-planner-policy)

## Option chain signals

The host archives moves on the Nifty option chain. The thresholds live in the pi
`agent` block under `triggers.fo`. Every key is optional, and a block left at its
defaults is not serialized, so the policy hash does not change. The
[option chain signals](../../docs/AGENT.md#option-chain-signals) section describes how they
fire.

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `spot_move_bps` | 30 | > 0 | Nifty spot move since the reference |
| `premium_move_bps` | 1500 | > 0 | Mid-premium move of a near-money contract |
| `oi_shift_pct` | 10 | > 0 | Open-interest change of a near-money contract, in % |
| `strikes_near` | 2 | 1 to 10 | Strikes either side of the at-the-money strike in the chain |
| `max_spread_ticks` | 4 | 1 to 1000 | Widest spread a tradable contract may show |
| `min_depth_lots` | 2 | 1 to 1000 | Lots the thinner side of the best level must hold |
| `max_cost_bps` | 300 | > 0 | Highest round-trip fees, slippage and spread, in bps of the premium |
| `cooldown_ms` | 600000 | 0 to 86400000 | Quiet time per contract and reason after a signal |
| `expiry_day_last_minute` | 810 | 0 to 1439 | Exchange-local minute (13:30) after which expiry day raises no signal |

Signals need `nifty_options.enabled` and `market_archive` in the paper config.

## Install a fresh paper account

A fresh account needs an explicit decision by the repository owner and a
starting capital. Keep the original account and its evidence as an archive.

1. Prepare the pi settings JSON with `mode` set to `paper` and a
   `desk` lane. Confirm that each lane's provider account can use its model.
2. Prepare a private paper base config with an exchange-verified session and
   previous session, the account, fee, market and dashboard credential paths,
   the market archive for pre-open preparation, and the read quota journal
   with its device and inode.
3. Choose two new absolute paths whose parent directories exist, outside the
   original config and session directories.
4. Run setup:

	```sh
	nivra setup --paper PAPER_BASE_CONFIG \
		--agent-settings AGENT_SETTINGS_JSON \
		--config-directory NEW_CONFIG_DIRECTORY \
		--state-directory NEW_STATE_DIRECTORY \
		--cash-capital CASH_SLEEVE_CAPITAL \
		--options-capital OPTIONS_SLEEVE_CAPITAL --confirm-fresh-paper
	```

Setup writes private `paper.json` (with the planner inline) and `setup.json` with
`activated: false`, and creates empty state directories. It does not touch the
original book or quota journal, open credential files or start a session.
Before the first start, sign in to each provider in the application's pi
directory, then run `preflight` and `readiness`.

## Exchange calendar

Holidays and special sessions come from reviewed NSE circulars. The compiled
calendar is the 2026 circular `NSE/CMTR/71775`. Install later years as files
instead of waiting for a release. Loaded calendars are overlaid onto the
compiled year in date order: adjacent annual files merge into one continuous
coverage range, an overlapping file takes precedence on the dates it covers,
and a gap between two ranges is refused with `calendar_coverage_gap`. An
installed 2027 file therefore keeps the 2026 dates covered during year-end
rollover instead of replacing them.

| Key | Required | Meaning |
| --- | --- | --- |
| `calendar_source` | yes | The circular the newest loaded calendar was verified against: `NSE/CMTR/` and up to eight digits. It must equal the `source` inside the newest loaded calendar |
| `calendar_file` | no | Absolute path to one reviewed calendar JSON. Omitted, the compiled year applies |
| `calendar_files` | no | Array of absolute paths to reviewed calendar JSON files, stacked by date. The newest file's circular is `calendar_source` |

Install the next year before the current one ends:

1. Save the circular's holiday list and any special session as a calendar JSON
   whose `source` is that circular's own number. Never guess a date or copy one
   from a year with no circular.
2. Set `calendar_source` to that number, and `calendar_file` to the file's
   absolute path, in the paper config. To stack several annual files, append
   them to `calendar_files` instead. Write a new file and keep a backup named
   `*.pre-<reason>`.
3. Run `nivra planner config-check --config PAPER_JSON` and
   `nivra preflight --config PAPER_JSON`. Inside the 30-day horizon they print
   `calendar_coverage_expiring`, and `calendar_coverage_expired` after the
   covered end. Apply the paper config with
   `nivra config-apply --config PAPER_JSON --confirm-paper-review` on a flat,
   open book. The apply validates the calendar before it takes effect.
4. Read the dashboard's operational health: it names the circular, the covered
   range and the days left.

A refused apply or start names the reason rather than falling back to the
compiled year: `calendar_source_invalid` (not a circular number),
`calendar_file_not_absolute`, `calendar_file_unreadable`,
`calendar_file_invalid` (not a calendar record), `calendar_file_synthetic`,
`calendar_source_mismatch` (the newest file's `source` is not the configured
circular) and `calendar_coverage_gap` (installed years leave an uncovered day
between them). A date outside the loaded calendar still refuses with
`calendar_coverage_missing`.

## History preparation settings

These optional runtime keys control pre-open history preparation.

| Key | Default | Meaning |
| --- | --- | --- |
| `history_preparation_enabled` | `false` | Prepare missing daily history before the open |
| `history_preparation_start_minute` | 480 (08:00 IST) | Start of the window |
| `history_preparation_cutoff_minute` | 550 (09:10 IST) | End of the window; must be before 555 |
| `history_preparation_max_attempts` | 3 | Attempts per session; 0 disables preparation |
| `history_preparation_retry_ms` | 60000 | Wait between partial passes |
| `history_preparation_failed_retry_ms` | 60000 | Wait after a failed pass |
| `history_preparation_max_fetch_failures` | 25 | Transient per-instrument failures skipped before a pass stops |
| `history_skip_unavailable` | `false` | Record HTTP 400 ranges as exclusions instead of failures |
| `daily_history_sessions` | 21 | Sessions of daily history; at least 21 |

Authentication, quota and malformed-response failures stop a pass at once.

## Strategy execution settings

These planner keys run an action strategy on each scan and choose it before
the open.

| Key | Default | Meaning |
| --- | --- | --- |
| `strategy_execution.enabled` | absent (off) | Run the library's active strategy on each scan |
| `strategy_execution.fallback` | `[]` | Shipped action strategies (`strategies/<name>.luau`), best first. The desk can select a fallback even when a qualified version is available |
| `strategy_execution.options_fallback` | `[]` | Shipped Nifty option strategies, best first. The desk lane's choice, else the first one that passes the static check, opens long options in the options sleeve. Needs `nifty_options.enabled` in the paper config. A cash strategy here fails with `strategy_options_fallback_invalid`, and an option strategy in `fallback` fails with `strategy_fallback_invalid` |
| `strategy_execution.swing_fallback` | `[]` | Shipped daily `archive_bars_luau_v1` swing strategies (`strategies/<name>.luau` with `"unit":"day"`), best first. Runs on the `cash_swing` sleeve (replaying up to one trailing year of daily bars) when no accepted swing version has been selected or when the desk picks one explicitly. A lane stand-down or a refused accepted swing choice still triggers protective exits. An invalid entry fails with `strategy_swing_fallback_invalid` |
| `strategy_execution.call_deadline_ms` | `250` | Per-call monotonic deadline (ms, `10..=30000`) enforced on the persistent hardened strategy worker, and on each call of a replay |
| `agent.triggers.desk.pre_open_minute` | 540 (09:00 IST) | Minute of the pre-open strategy choice on the desk lane, after history preparation |
| `research_tools.candidate_compute.strategy.recent_archive_sessions` | 3 | Closed sessions in the rolling `recent_archive` replay dataset (3 to 20) |
| `research_tools.candidate_compute.strategy.decision_latency_ms` | absent | Time between freezing an observation and applying a strategy's actions (`0..=60000`) on a quote-tape replay. A receipt inside the window that replaces a key's quote makes that action `quote_unavailable`, as the paper controller does. Absent fills at the observed quote |
| `research_tools.candidate_compute.strategy.replay_universe_size` | 100 | Most liquid archived cash names an archive replay tape carries, ranked by prepared daily traded value before the window (1 to 1000). A tape still over the receipt or observation bounds refuses with its measured size |

```json
{
	"strategy_execution": {
		"enabled": true,
		"fallback": ["intraday_liquidity_surge", "intraday_rs_rvol_leader", "intraday_pullback_rvol", "intraday_open_breakout", "intraday_gap_hold_rvol", "intraday_absorption_reversal"],
		"options_fallback": ["nifty_vol_expansion_trend", "nifty_vol_exp_active", "nifty_midday_breakout", "nifty_afternoon_momentum", "nifty_afternoon_breakout", "nifty_open_trend_drive"],
		"swing_fallback": ["swing_regime_trend", "swing_trend_pullback", "swing_smooth_momentum", "swing_low_beta_trend", "swing_downside_capture", "swing_high_proximity"],
		"call_deadline_ms": 250
	}
}
```

The options sleeve trades only when all of these hold:

- `nifty_options.enabled` is true, `index_feeds` carries the underlying key,
  and `paper_costs_by_segment` and `quote_keys` admit `NSE_FO`.
- The options sleeve can pay for one lot. A 65-unit lot of a ₹120 option costs
  about ₹7,800, so a ₹5,000 sleeve usually finds nothing near the money.
- Socket B streams (`market_feed.depth_mode` `full`, two connections). Without
  it the chain is read every 5 s, and the strategy runs once per read.

The shipped `strategy-execution.fragment.json` names strategies for both sleeves.

Under `agent.triggers.desk.strategy_health`, `min_calls` (default 5 of the last 20)
and `failure_rate_pct` (default 50) control the host's operational fallback.
The desk starts no idle, quiet, refusal, drawdown, replay-gap or regime turns.
See [strategy health](../../docs/AGENT.md#strategy-health).

> **Sandbox:** `strategy_actions_luau_v1` strategies run in a persistent hardened worker, `nivra strategy-worker` (rlimits, Landlock, seccomp), after passing the deterministic `luau_static_check` review gate. Bar strategies (`archive_bars_luau_v1`) run in `nivra bar-worker` under the same embedded Luau VM and process hardening.
>
> `SandboxConfig` (under `research_tools.candidate_compute.sandbox`) takes `cpu_seconds` (`1..=30`, default `1`), `memory_mb` (`32..=2048`, default `128`), `wall_ms` (`1..=30000`, default `2000`), `max_output_bytes` (`1..=262144`, default `65536`), `max_keys` (`1..=4096`, default `4096`), `max_processes` (`8..=256`, default `64`), and `max_open_files` (`16..=128`, default `32`). See [research](../../docs/RESEARCH.md#sandbox-and-action-worker).

`packaging/rust/strategy-execution.fragment.json` holds the block with an
empty fallback list. A fallback name that is not a shipped
`strategy_actions_luau_v1` script refuses with `strategy_fallback_invalid`.

## Strategy qualification

A registered strategy version is a candidate. It reaches the desk menu and
can run on paper only after its sleeve's number of clean shadow sessions.
The nightly scoreboard runs in the research loop, before the night's first
research turn, and replays each version on the last sealed session: an
intraday cash version on that session's recorded quotes, a swing version as
a dry run of its plan at that session's official open, and an options
version on its slot of that session's recorded option tape. A session is
clean when the run had data for the version, no strategy failure, and
refused no more than `max_refusal_bps` of its actions. P&L is recorded but
is not a gate. A candidate that keeps failing is retired and not replayed
again. See [research](../../docs/RESEARCH.md#qualification).

These keys go under `planner.strategy_qualification`. An absent block uses
the defaults.

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `shadow_sessions.cash_intraday` | 1 | 1 to 60 | Clean shadow sessions in a row before an intraday cash version is eligible |
| `shadow_sessions.cash_swing` | 1 | 1 to 60 | The same for a swing version |
| `shadow_sessions.options` | 1 | 1 to 60 | The same for an options version in each slot |
| `scoreboard_max_versions` | 10 | 1 to 50 | Versions the scoreboard replays per sleeve and session: the running versions (one per options slot), then half the other places for the candidates scored on the fewest sessions, the newest first among equals, then eligible versions by their last result. Disabled, refused, demoted and retired versions never take a place |
| `max_refusal_bps` | 2000 | 0 to 10000 | Refused actions above this share of a session's actions make the session unclean. A buy refused only because the sleeve had no room counts neither as an action nor as a refusal |
| `retire_after_failed_sessions` | 3 | 1 to 60 | Shadow sessions with a strategy failure that retire a candidate before it is eligible, an inconclusive session that failed to run included. A retired version is not replayed again |
| `demote.max_failure_bps` | 100 | 0 to 10000 | Strategy failures above this share of calls on a later session demote an eligible version |
| `demote.drawdown_multiple_of_holdout` | 1.5 | 1 to 100 | A drawdown above this multiple of the version's holdout drawdown demotes it; for an options version, its accepted backtest's drawdown at the normal spread. A version with no drawdown on record is demoted only for failures |
| `demote.min_drawdown_bps` | 100 | 1 to 10000 | The demotion drawdown limit is never below this, in bps of the sleeve's capital |
| `demote.swing_drawdown_sessions` | 10 | 1 to 60 | A swing version's drawdown is the largest fall of its summed shadow P&L over this many latest sessions |

```json
{
	"strategy_qualification": {
		"shadow_sessions": { "options": 1, "cash_intraday": 1, "cash_swing": 1 },
		"scoreboard_max_versions": 10,
		"max_refusal_bps": 2000,
		"retire_after_failed_sessions": 3,
		"demote": { "max_failure_bps": 100, "drawdown_multiple_of_holdout": 1.5, "min_drawdown_bps": 100, "swing_drawdown_sessions": 10 }
	}
}
```

`packaging/rust/strategy-qualification.fragment.json` holds the defaults.
The block stays out of the planner policy digest, so changing it keeps the
desk's current choice. A new value applies at the next nightly scoreboard
step, which derives every rung again from the recorded sessions.

## Autonomous research loop

The planner key `autoresearch` runs the research loop described in
[research](../../docs/RESEARCH.md#the-autonomous-research-loop).
[`autoresearch.fragment.json`](autoresearch.fragment.json) turns it on with
the defaults below. It needs an enabled `workspace` block and
`research_tools.candidate_compute`, refusing with
`autoresearch_requires_workspace_and_candidate_compute` otherwise, plus a
`market_archive` in the paper config for bar jobs and a `review` lane for skill
review. The block is operational: it never enters the planner policy hash.

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `enabled` | `false` | | Run the five-arena loop |
| `arenas.<id>.enabled` | `true` | | Enable one of the five arenas (`cash_swing`, `cash_intraday`, `options:open`, `options:midday`, `options:afternoon`). Missing keys inherit defaults; present keys override only named fields |
| `arenas.<id>.release_refs` | `[]` | `[{"name", "manifest_sha256"}]` | Pinned research-history releases for the arena. Options validation requires `nifty_options_minute_2017` pinned here alongside the primary release |
| `arenas.<id>.history_from` | `2016-01-01` (swing) / `2026-01-02` (intraday) / `2021-05-24` (options) | `YYYY-MM-DD` | Earliest date Explore may read (intraday requires one prior trading session for T-1 liquidity warmup) |
| `arenas.<id>.validate_months` | `6` (`2` intraday) | 1 to 60 | Newest calendar months held out as the Validate block |
| `arenas.<id>.look_budget` | `4` | 1 to 200 | Validate looks per partition. Exhaustion triggers a roll after another sealed session arrives, or immediately when frozen partition terms change |
| `arenas.<id>.max_looks_per_night` | omitted (`null`) | 1 to `look_budget` | Optional cap on validation looks spent in a rolling 18-hour night window so one night cannot burn a partition's entire `look_budget` |
| `arenas.<id>.roll_months` | `3` | 1 to 24 | Months of new sealed data that trigger an automatic partition roll |
| `arenas.<id>.forward_capacity` | `6` | 1 to 20 | Concurrent versions forward-tested in this arena |
| `arenas.<id>.spread_bps` | `1` (`cash_intraday`) / `10` (others) | 1 to 500 | Host per-side spread in bps; the stress scenario doubles it. Intraday cash uses 1 bps per side, matching the measured ~2.2 bps full spread of the top-50 NSE cash universe |
| `arenas.<id>.instrument_split` | 70/30 (`explore_mod: 7`) on cash arenas, `null` on options | `{"salt", "explore_mod": 1..9}` | Deterministic SHA-256 instrument split so Explore sees 70% and Validate sees the held-out 30% |
| `arenas.<id>.universe_size` | `50` | 1 to 500 | Most liquid point-in-time T-1 instruments for intraday runs |
| `arenas.<id>.decision_latency_ms` | `50` | 0 to 10000 | Frozen decision latency in milliseconds for intraday replays |
| `arenas.<id>.max_drawdown_bps` | *(uses `gates.max_drawdown_bps`)* | 1 to 10000 | Optional per-arena drawdown ceiling override (also raises the arena's forward ceiling when higher than `forward.max_drawdown_bps`) |
| `arenas.<id>.max_params` | *(uses `gates.max_params`)* | 1 to 200 | Optional per-arena maximum top-level parameter count override |
| `arenas.<id>.min_trades_per_year` | *(uses `gates.min_trades_per_year`)* | > 0 to 5000 | Optional per-arena minimum annualized trade rate override |
| `arenas.<id>.max_zero_trade_streak` | *(uses `gates.max_zero_trade_streak`)* | 1 to 1000 | Optional per-arena maximum consecutive zero-P&L session streak override |
| `gates.min_dsr` | `0.95` | 0 to 1 | Minimum Deflated Sharpe probability required to pass Explore when `min_dates` are present |
| `gates.min_dates` | `60` | ≥ 60 | Minimum daily return observations for mandatory DSR evaluation |
| `gates.max_drawdown_bps` | `300` | 0 to 10000 | Maximum drawdown allowed across all scenarios |
| `gates.min_trades` | `10` | ≥ 1 | Minimum closed trades required |
| `gates.min_active_sessions` | `5` | ≥ 1 | Minimum active sessions required |
| `gates.max_params` | absent | 1 to 200 | Optional maximum top-level strategy parameter count; rejects with `params_exceeded` (excluded from DSR dispersion pool) |
| `gates.min_trades_per_year` | absent | > 0 to 5000 | Optional minimum annualized closed-trade rate (`trades * 252 / daily.len()`) enforced when `daily.len() >= 120`; rejects with `insufficient_activity` |
| `gates.max_zero_trade_streak` | absent | 1 to 1000 | Optional maximum consecutive zero-P&L sessions; rejects with `activity_drought` (excluded from DSR dispersion pool) |
| `gates.validate_alpha` | `0.05` | (0, 0.5) | Familywise Validate alpha, divided by `look_budget` (`α = validate_alpha / look_budget`) |
| `gates.min_validate_sharpe_ratio` | `0.5` | ≥ 0 | Minimum ratio of Validate Sharpe to Explore Sharpe (decay check) |
| `gates.max_family_look_share` | `0.4` | (0, 1] | Maximum share of one partition's Validate looks one correlation-clustered family may use |
| `forward.swing_sessions` / `intraday_sessions` / `options_sessions` | `20` / `20` / `30` | `min_check_sessions` to 250 | Forward sessions required to graduate from `forward` to `eligible` |
| `forward.min_check_sessions` | `5` | ≥ 1 | Minimum forward sessions before the Pocock sequential consistency boundary can demote (`overfit_suspected`) |
| `forward.min_trades` | `10` | ≥ 1 | Minimum cumulative trades before forward graduation |
| `forward.max_drawdown_bps` | `300` | 1 to 10000 | Hard forward drawdown ceiling |
| `forward.reject_alpha` | `0.05` | (0, 0.5) | Pocock false-reject budget through the required session count. Drawdown and failure checks continue afterward |
| `forward.drawdown_multiple` | `2.0` | 1 to 20 | Forward drawdown cap relative to Validate drawdown (clamped by `forward.max_drawdown_bps`) |
| `forward.probation_when_empty` | `true` | | When an arena has 0 eligible versions, allow its best `forward` version on the desk menu labelled `probation` |
| `day.variants` | `30` | 1 to 1000 | Total Explore evaluations per logical night split into hard per-arena quotas |
| `day.turns` | `60` | 1 to 1000 | Research and review turns per logical night. Unanswered turns do not count |
| `day.calls` | `200` | 1 to 100000 | Research and review model calls per logical night |
| `day.usd` | `8.0` | above 0 to 1000 | Research and review model cost per logical night in USD |
| `day.compute_minutes` | `360` | 1 to 1440 | Evaluator compute budget split across arenas by deficit |
| `turn.calls` | `8` | 1 to 10000 | Worst-case calls reserved before each turn |
| `turn.usd` | `0.4` | above 0 to `day.usd` | Worst-case cost reserved before each turn |
| `turn.max_tool_calls` | `8` | 1 to 2000 | Bridged tool calls per autonomous turn. Research's own coding tools do not count |
| `turn.timeout_ms` | `120000` | 10000 to 18000000 | Wall time per autonomous turn |
| `stop_minute` | `510` (08:30 IST) | 0 to 1439 | Logical night boundary (`night_id = IST date(now - stop_minute)`) and pre-open cutoff on trading days |
| `delay_after_close_minutes` | `300` (five hours) | 0 to 510 | Wait after a trading session's close before opening that night; non-session days never wait |
| `max_consecutive_failures` | `2` | 1 to 10 | Infrastructure failures in a night that pause the loop |
| `idle_poll_ms` | `300000` | 10000 to 3600000 | Poll interval while waiting |
| `skill_review` | `true` | | Review learned skill drafts on the review lane |
| `plan` | absent | `{"enabled": true, "model": {"provider", "id", "thinking"}}` | Optional adviser step that runs once per logical night for a Markdown memo passed to each goal turn. `enabled` defaults to `true` when `plan` is present; set `"enabled": false` (or omit `plan`) to skip the adviser turn and preflight credential check so the researcher runs direct search and hillclimbing while keeping the saved `model` block ready to re-enable. |

Run `nivra research-loop migrate --config PAPER_CONFIG` before starting an upgraded
controller on an existing v2 `research.sqlite`: it creates a backup snapshot,
preserves desk decisions, lane jobs, findings, skills and immutable objects,
creates the v3 `STRICT` arena tables, and seeds conservative historical
`lifetime_trials` and `data_exposure`.

A forward test runs when `autoresearch.enabled` and
`strategy_execution.enabled` are both true. The paper sleeves provide their
funding and sizing policies, and the nightly scoreboard evaluates every
pre-registered forward candidate on sealed sessions.

The research lane's own `daily_calls` and `daily_cost_usd` also cap each
autonomous turn on the book's day. Install `nivra-research-loop.service` and
`nivra-research-loop.timer` from this directory so the loop also runs when the
controller is stopped. The timer reports a `research_loop_stall` notice through
`alert_webhook_file` when it runs a step that has waited through two eligible
nights, and retries a queued notice on each later tick.

## Market archive

Set this block before starting the paper controller or running archive-backed
commands. Use a dedicated PostgreSQL database with TimescaleDB available.

```json
{
	"market_archive": {
		"url": "postgresql://nivra@127.0.0.1/nivra_market",
		"password_file": "/absolute/path/to/archive-password"
	}
}
```

Include the database user, host, and database name in `url`. Put the password
on one line in the owner-readable `0600` file at `password_file`. The client
uses PostgreSQL without TLS. Use a local socket, loopback, or an encrypted
tunnel for the connection.

Run `nivra archive init --config PAPER_JSON` as a role that can create the
schema objects. Install the TimescaleDB extension in the database first if
the role lacks permission to create it. Run
`nivra archive check --config PAPER_JSON` to print the schema version and
counts of instruments, receipts, observations, bars, and coverage.

Archive schema 6 converts `option_evidence` into a one-day compressed
hypertable segmented by `(session, kind)`, applies the measured chunk width and
compression settings across every hypertable on `nivra archive init`, and
prepares the archive for bounded maintenance via `nivra archive maintenance
--config PAPER_JSON [--dry-run | --apply]`.

Archive schema 7 stores `session_vwap` in `quote_obs` and `feed_obs` as whole
paise instead of `double precision`. `nivra archive init` performs that
conversion once, decompressing and recompressing the affected chunks in the
same transaction, so budget one rewrite of both tables for the upgrade and run
it outside market hours. See
[market data](../../docs/MARKET_DATA.md#shared-market-archive).

Optional `market_archive.retention` keys configure how many days each table
retains before `nivra archive maintenance --apply` may release older chunks or
rows (`1..=36500` days; defaults are starting points, not an automatic policy,
and `--apply` always clamps every cutoff to the start of the previous trading
session so the current and previous sessions survive):

| Key | Default (days) | Applies to |
| --- | ---: | --- |
| `quote_obs_days` | `90` | Whole `quote_obs` chunks |
| `feed_obs_days` | `90` | Whole `feed_obs` chunks |
| `minute_bars_days` | `730` | Whole `minute_bars` chunks |
| `option_evidence_days` | `180` | Whole `option_evidence` chunks |
| `coverage_days` | `400` | `coverage` rows by `day` |
| `session_universes_days` | `730` | `session_universes` rows by `session` |
| `receipt_days` | `90` | `receipts` (`kind IN (1, 4)`) older than the oldest retained `quote_obs`/`feed_obs` chunk and unreferenced by `book_quote_imports` |

### Verified quote backups, scheduled maintenance, and low-disk alerts

Recorded quotes (`quote_obs`, `feed_obs`, `option_evidence`, and their
referenced `receipts`) cannot be re-downloaded once retention drops them. Back
up completed sessions into a zstd-compressed bundle with `manifest.json`
SHA-256 checksums and verify it before pruning:

```sh
nivra archive backup-quotes --config PAPER_JSON --out BACKUP_DIR [--session YYYY-MM-DD]
nivra archive backup-quotes --verify BACKUP_DIR
nivra archive maintenance --config PAPER_JSON --apply --require-verified-backup BACKUP_DIR
```

When `--require-verified-backup BACKUP_DIR` is set, `nivra archive maintenance`
verifies `manifest.json` and every compressed file's SHA-256 and uncompressed
row count, and fails closed (`archive_backup_manifest_missing`,
`archive_backup_hash_mismatch`, `archive_backup_session_uncovered`) before
dropping any quote chunk if any session being released is missing or tampered.

Install [`nivra-archive-maintenance.service`](nivra-archive-maintenance.service)
and [`nivra-archive-maintenance.timer`](nivra-archive-maintenance.timer) to run
post-close backup and verified maintenance daily at 11:30 UTC (17:00 IST) in a
memory- and CPU-bounded user unit outside `nivra-paper.service`. Override
`NIVRA_ARCHIVE_BACKUP_DIR` (and `ReadWritePaths`) via a systemd drop-in to
target an off-host mount.

Optional runtime paper config keys control the controller's low-free-disk-space
health check (`operational_health.disk_space`) and `low_disk_space` warning
alert (deduped once per contiguous low-space episode; omitted fields keep
defaults without changing the book binding):

| Key | Default | Bounds | Meaning |
| --- | ---: | --- | --- |
| `alert_low_disk_free_percent` | `10` | `1..=50` | Warn when available space on the data volume drops below this percentage |
| `alert_low_disk_free_mb` | `2048` | `64..=1048576` | Warn when available space on the data volume drops below this many MiB |

### Strategy replay tape bounds

Under `planner.json`'s `candidate_compute.strategy`, `max_quote_events` and
`max_observations` bound the measured size of an archive replay window, and
`max_tape_bytes` bounds what a tape holds in memory: a book-journal tape, or
the measured events an archive window replays instead of reading the archive
again (a window past it streams):

| Key | Default | Bounds | Meaning |
| --- | ---: | --- | --- |
| `max_quote_events` | `500000` | `1..=5000000` | Maximum receipts per replay window (sized for multi-session pushed depth) |
| `max_observations` | `2500000` | `1..=25000000` | Maximum decoded quote observations per replay window |
| `max_tape_bytes` | `33554432` | `1..=134217728` | Maximum in-memory bytes for a book-journal tape or an archive window's kept events |

Archive schema 5 adds recorded corporate actions (`nivra archive
import-corporate-actions`, or `import-nse-actions` for NSE's CSV; `archive
check-scales` audits daily bars for unrecorded splits). Run `archive init` after updating Nivra to create
or upgrade the schema; the command is idempotent. A replay or dashboard bar
read restates a window that spans a recorded ex-date and reports the basis.
Archive schema 2 adds Nifty option evidence. Run `archive init` when
upgrading an existing archive. Capturing this evidence uses the existing
`nifty_options.enabled` and `market_archive` settings. The research loop
uses `autoresearch.enabled`, the research workspace and lane,
`sleeves.options` sizing, and `paper_costs_by_segment.NSE_FO`.

## Paper risk policy

Add `risk` to the `planner` block of `paper.json` (the runtime config uses
strict field checking and rejects unknown keys). Merge
[`risk.fragment.json`](risk.fragment.json), validate with
`nivra planner config-check --config PAPER_JSON`, and apply to a stopped book
with `nivra config-apply --config PAPER_JSON --confirm-paper-review`.
Editing any `risk` field changes `planner::policy_bytes`, rebinding reserved
plans cleanly. Omitting `risk` keeps risk gates disabled.

Copyable paper defaults for the ₹10,000 cash intraday + ₹15,000 options
sleeves. The book limits live here; each sleeve's own limits are its
`loss_bps` and `drawdown_bps` in `sleeves`.

```json
{
  "risk": {
    "max_quote_age_ms": 2000,
    "daily_loss_bps": 1200,
    "drawdown_bps": 2000,
    "max_order_rupees": "15000",
    "max_position_bps": 6000,
    "max_group_bps": 6000,
    "buys": { "actions": 6, "window_ms": 300000 },
    "revisions": { "actions": 6, "window_ms": 300000 },
    "reset_drawdown_on_open": false,
    "allow_reset_while_open": false,
    "allow_reset_with_positions": false
  }
}
```

A breach sets a latch with a scope. A book breach (`daily_loss_bps`,
`drawdown_bps`) latches every sleeve; a sleeve breach (its `loss_bps` or
`drawdown_bps`) latches that sleeve only. A latched scope refuses new buys
with `risk_reducing` (book) or `sleeve_risk_reducing` (sleeve); other sleeves
keep buying, and sales and protective exits are never refused. A daily-loss
latch lapses when the next session opens; a drawdown latch stays. Only the
reviewed `nivra risk-reset --config PAPER_JSON --confirm-paper-review` clears
the latches;
`resume`, `config-apply` and `planner-recover` never do. See
[operations](../../docs/OPERATIONS.md#reset-a-risk-latch).

| Field | Limit / Rule |
| --- | --- |
| `max_quote_age_ms` | `1..=2000`; cap on mark/trailing freshness (never looser than 2 s executable limit) |
| `daily_loss_bps` | `1..=10000`; session net loss (₹3,000 on ₹25,000 book at `1200`) before `REDUCING` latch |
| `drawdown_bps` | `1..=10000`; marked drawdown from HWM (`2000` = ₹5,000) before `REDUCING` latch |
| `max_order_rupees` | `> 0`; max single-order notional (`15000` fits 1 Nifty 65-unit lot inside the ₹15,000 options sleeve) |
| `max_position_bps` | `1..=10000`; max single-instrument exposure in bps of book equity (`6000` = ₹15,000 of ₹25,000) |
| `max_group_bps` | `1..=10000`; max group exposure in bps of book equity |
| `buys` | `{ actions, window_ms }`; committed buys allowed per window (`1..=86400000` ms) |
| `revisions` | `{ actions, window_ms }`; risk-increasing exit revisions per window |
| `trail_bps` | Optional `1..=9999`; trailing stop distance below fresh bid (`null`/omitted keeps static stops) |
| `groups` | Optional `{ "name": ["NSE_EQ\|...", ...] }`; explicit disjoint instrument concentration groups |
| `reset_drawdown_on_open` | Boolean (default `false`); clears a drawdown latch when a new session opens |
| `allow_reset_while_open` | Boolean (default `false`); lets `nivra risk-reset` clear a latch before the session closes |
| `allow_reset_with_positions` | Boolean (default `false`); lets `nivra risk-reset` clear a latch while positions are held |

## Compatibility

Remove `research_env`, `strategy_review`, `python_path`, `bwrap_path`, `env_dir`,
and `env_sha256` from installed planner configs (including nested `workspace`
and `sandbox` blocks), and set `candidate_compute.strategy.abi` to
`strategy_actions_luau_v1`. Strategies and bar backtests now run in
the embedded Luau VM with deterministic static checks (`luau_static_check`), so
those Python-era keys are refused on load.

Remove `history_directory`, `dashboard.retention.keep_full_quote_bodies`, and
`dashboard.retention.max_quote_body_bytes` from installed configs. Import
legacy history with `nivra archive import-history --config PAPER_JSON HISTORY_DIR`.
If removing custom retention settings changes a sealed book's config binding,
keep that book for history and prepare a fresh paper config and book.

Every paper fill now requires its original executable quote price
(`expected_price`) and the fee policy used at execution (`costs`). Check a
stopped book with a read-only query. A nonzero result identifies a book
that cannot load with the new format.

```sh
sqlite3 -readonly PAPER_BOOK "SELECT count(*) FROM state,
    json_each(state.body, '$.fills') AS fill
    WHERE json_type(fill.value, '$.costs') IS NOT 'object'
       OR json_type(fill.value, '$.expected_price') IS NOT 'text';"
```

Close the old book flat with the prior binary before replacing it. Keep its
config and state directory for history. With the owner's approval for a fresh
paper account, follow [fresh paper setup](#install-a-fresh-paper-account) with new config
and state directories.

A planner key outside the pi policy shape refuses with `planner_config_invalid`.
Optional keys at their defaults are not serialized, so they leave a sealed
policy hash unchanged. Without a `workspace` or `web_tools` block, those lane
tools are off.
