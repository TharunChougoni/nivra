// Plain-language labels for values the backend records as code names. One
// lookup table plus a humanizing fallback, so a page never formats a code
// itself and an unknown code still reads as a sentence.
import { datetime, instrumentClassLabels, refusalLabels } from "./data";
import { instrumentLabel } from "./model";
import type { InstrumentRecord } from "./model";
import type {
  AgentTurn,
  DeskDecision,
  GateProspect,
  RequestedAction,
  RiskCoverage,
  RiskMode,
  RiskLatch,
  RiskReason,
  SleeveWriter,
} from "./types";

/** Known codes → plain labels. Anything missing falls back to `plain`'s sentence case. */
export const LABELS: Record<string, string> = {
  paper_only: "Paper only",
  live_enabled: "Live trading",
  session_nse_bod: "NSE start-of-day file",
  nse_cm_security_sha256: "NSE security file",
  upstox_nse_bod_sha256: "Upstox NSE file",
  upstox_suspended_bod_sha256: "Upstox suspended list",
  NSE_EQ: "NSE cash",
  NSE_FO: "NSE F&O",
  NSE_INDEX: "NSE index",
  BSE_EQ: "BSE cash",
  BSE_FO: "BSE F&O",
  ok: "OK",
  sse: "SSE",
  http_503: "HTTP 503",
  read_failure: "Read failed",
  partial_read: "Partly read",
  held_quote_stale: "A held instrument has no fresh quote; its sleeve waits for entries",
  held_exit_execution_failed: "A protective sale could not fill",
  held_exit_depth_insufficient: "A protective sale is waiting for more bids",
  held_mark_value_invalid: "A held position could not be valued",
  insufficient_evidence: "Not enough evidence",
  gate_escalated: "Escalated",
  gate_declined: "Declined",
  pending_fresh_book: "Pending fresh book",
  fired: "Triggers fired",
  dispatched: "Turns started",
  skipped: "Skipped",
  deferred: "Deferred",
  gate_bypassed: "Gate bypassed",
  fo_chain_unavailable: "Option chain unavailable",
  option_gate_chain_missing: "No option chain to record",
  option_gate_spot_missing: "No fresh Nifty spot to record",
  option_cohort_input_missing: "The option evidence has no spot or chain to replay",
  journal_write_failed: "Journal write failed",
  risk_reducing: "Risk latch active; new entries wait while protective exits run",
  risk_halted_protective_exits_only:
    "Risk halted the book; protective exits only",
  operator_stopped: "The operator stopped the book",
  strategy_execution_active: "Strategy execution is active",
  strategy_execution_off: "Strategy execution is off; no new entries open",
  no_strategy_run_here: "No strategy runner is configured for this sleeve",
  no_swing_plan_today: "No swing plan for today, so no new swing entries open",
  swing_protective_exits: "No swing version may run today, so the held swing shares are sold at the open",
  model_plan_ready: "A model plan is ready to trade",
  model_plan_unavailable_no_trades:
    "No model plan is available, so no new entries open",
  model_plan_no_prospects_no_positions:
    "A model plan found no prospects and holds nothing",
  planning_no_new_entries: "A model turn is planning, so no new entries open",
  plan_has_no_action_here: "The current plan names nothing in this sleeve",
  sleeve_writer_unauthorized: "The current plan has no valid sleeve authority",
  sleeve_trade_risk_above_loss_limit:
    "One trade is set to risk more than the sleeve's daily loss limit; each buy is held to what the limit has left",
  sleeve_loss_room_insufficient:
    "Not enough of today's loss limit is left for one lot",
};

/** Capital sleeves, in the owner's words. */
export const SLEEVE_LABELS: Record<string, string> = {
  options: "Nifty options",
  cash_intraday: "Intraday stocks",
  cash_swing: "Swing stocks",
};
export const sleeveLabel = (sleeve: unknown) =>
  typeof sleeve === "string" ? (SLEEVE_LABELS[sleeve] ?? plain(sleeve)) : "—";

/** The run or plan that may open new risk, named in plain language. */
export function writerLabel(writer: SleeveWriter | null | undefined): string {
  if (!writer) return SLEEVE_TEXT.noWriter;
  if (writer.kind === "strategy_run") {
    const basis =
      writer.basis === "fallback"
        ? "configured fallback"
        : writer.basis === "accepted"
          ? "accepted version"
          : plain(writer.basis);
    const name = writer.version
      ? plain(writer.version, REFERENCE_STRATEGY_LABELS)
      : shortId(writer.id).text;
    return `Strategy runner, ${basis} ${name}`;
  }
  if (writer.kind === "model_plan") {
    return `Model plan ${shortId(writer.id).text}`;
  }
  return plain(writer.kind);
}

/** One sleeve row: who opens risk there, what it holds and how old its marks are. */
export const SLEEVE_TEXT = {
  curve: (sleeve: string) => `${sleeveLabel(sleeve)} equity`,
  desk: "Last desk decision",
  chart: (name: string) => `${name} price since entry`,
  chartSummary: (name: string, first: string, last: string) =>
    `${name} opened at ${first}. Last mark ${last}.`,
  noEntry: "Opening fill not recorded",
  noMark: "Waiting for a price after entry",
  since: "Price since entry",
  book: "Whole book",
  partial: "Some earlier prices are missing",
  noBars: "No price history between the fill and the latest mark",

  entries: "Who can open new risk",
  noWriter: "No strategy run or plan may open risk here",
  standingDown: "Standing down",
  assignment: (writer: string | null, generation: number) =>
    writer
      ? `Entry writer ${writer === "pi_fno" ? "Pi F&O" : shortId(writer).text} · generation ${generation}`
      : `Entry authority suspended · generation ${generation}`,
  risk: "Risk",
  riskNamesSleeve: "this sleeve tripped the latch",
  exposure: "Exposure",
  marks: "Marks",
  noMarks: "Nothing held",
  markAge: (age: string) => `oldest ${age} old`,
  stale: (count: number) =>
    `${count === 1 ? "1 mark is" : `${count} marks are`} older than the executable bound`,
  inherited: (count: number) =>
    `${count === 1 ? "1 lot was" : `${count} lots were`} opened by an earlier version`,
};

export function deskLabel(decision?: DeskDecision) {
  if (!decision || decision.choice === undefined) return STATE_TEXT.notReported;
  const choice =
    decision.choice === null
      ? "Stand down"
      : decision.choice.startsWith("fallback:")
        ? plain(decision.choice.slice(9), REFERENCE_STRATEGY_LABELS)
        : /^[a-f0-9]{64}$/i.test(decision.choice)
          ? `Strategy ${shortId(decision.choice).text}`
          : plain(decision.choice);
  const status = plain(decision.state, {
    applied: "Applied",
    refused: "Refused",
    pending: "Waiting",
  });
  const reason = decision.refusal
    ? plain(decision.refusal.replace(/^desk_decision_/, ""), {
        risk_latched: "A risk limit paused new entries",
        out_of_window: "The decision arrived too late",
        stale_generation: "The strategy had already changed",
        wrong_sleeve: "The desk was asked to choose for a different sleeve or slot",
        desk_owner_pinned: "The owner pinned another strategy",
        desk_grade_snapshot_failed: "The opening positions could not be saved",
        swing_plan_frozen: "The swing plan was already set",
        swing_plan_unavailable: "The swing plan could not be read",
        strategy_not_qualified: "That strategy has not qualified",
        book_not_trading: "The book was not trading",
        book_unavailable: "The book could not be read",
        invalid: "The decision could not be read",
        library_unavailable: "The strategy library could not be read",
        policy_unavailable: "This sleeve has no strategy policy",
        record_failed: "The decision could not be saved",
        rotation_unavailable: "Strategy switching was not available",
        session_ended: "The session had ended",
        terms_missing: "The decision was missing its terms",
        strategy_disabled: "That strategy is switched off",
        strategy_fallback_invalid: "The fallback strategy is not valid",
        strategy_fallback_not_configured: "No fallback strategy is set",
        strategy_not_found: "That strategy is not in the library",
        strategy_review_unsafe: "That strategy failed its safety review",
      })
    : null;
  return [choice, status, reason].filter(Boolean).join(" · ");
}

/** Lane tool names. */
export const TOOL_LABELS: Record<string, string> = {
  session: "Session",
  prospects: "Scanner picks",
  rank: "Rank universe",
  intraday: "Intraday bars",
  snapshot: "Quotes",
  quotes: "Quotes",
  verdict: "Gate verdict",
  portfolio: "Portfolio",
  features: "Features",
  decisions: "Past decisions",
  analysis: "Queue analysis",
  plan: "Plan",
  strategy_select: "Select strategy",
  research: "Ask research",
  research_status: "Research status",
  research_result: "Research result",
  research_cancel: "Cancel research",
  run: "Run script",
  backtest: "Run backtest",
  backtest_status: "Backtest status",
  backtest_result: "Backtest result",
  backtest_cancel: "Cancel backtest",
  list: "List files",
  read: "Read file",
  write: "Write file",
  edit: "Edit file",
  bash: "Run command",
  grep: "Search files",
  find: "Find files",
  ls: "List files",
  install: "Install package",
  search: "Web search",
  fetch: "Read page",
  news: "News",
  web_search: "Web search",
  web_fetch: "Read page",
  news_lookup: "News",
  evidence: "Evidence",
  ranking: "Ranking",
};

/** Why a lane turn started: kinds read as titles, reasons as phrases. */
export const TRIGGER_LABELS: Record<string, string> = {
  entry_candidate: "New pick",
  fo_signal: "Option move",
  spot_move: "Nifty moved",
  premium_move: "option premium moved",
  oi_shift: "open interest shifted",
  entered_top_k: "entered the top picks",
  schedule: "Scheduled",
  scheduled: "Scheduled",
  open: "market open",
  pre_close: "before close",
  after_close: "After close",
  post_close: "after close",
  hourly_top_k_changed: "top picks changed",
  pre_open: "Before open",
  choose_strategy: "choosing today's strategy",
  strategy_health: "Strategy health",
  idle: "no actions despite fresh prospects",
  losing: "intraday cash crossed a loss threshold",
  choose_swing: "choosing the strategy for the swing plan",
  choose_options: "choosing the opening options strategy",
  midday: "midday options slot",
  afternoon: "afternoon options slot",
  host_deadline: "the desk missed its deadline",
  host_failing: "the strategy worker failed",
  below_expectation: "return below replay expectation",
  failing: "strategy calls keep failing",
  refusals: "strategy actions keep getting refused",
  fallback_while_eligible:
    "an eligible strategy can replace the fallback or blocked choice",
  strategy_search: "Strategy search",
  no_accepted_strategy: "no accepted strategy",
  fill: "Fill",
  fill_batch: "fills arrived",
  position_risk: "Position risk",
  near_stop: "near stop",
  near_target: "near target",
  score_below_exit: "score below exit",
  adverse_move: "adverse move",
  quiet: "Quiet",
  seal: "Close",
  session_sealed: "session sealed",
  request: "Request",
  lane_request: "a lane asked research",
  agenda: "Agenda",
  autoresearch: "Autoresearch",
  plan: "Night plan",
  goal: "Research goal",
  skill_review: "Skill review",
};

/** Autoresearch step names, in plain words. */
export const AUTORESEARCH_STEP_LABELS: Record<string, string> = {
  plan: "Night plan",
  goal: "Research goal",
  skill_review: "Skill review",
};

/** One trigger's kind and reason in plain words, without repeating a matching reason. */
export function triggerSummary(
  kind?: string | null,
  reason?: string | null,
): string | null {
  const title = kind ? plain(kind, TRIGGER_LABELS) : null;
  const why = reason ? plain(reason, TRIGGER_LABELS).toLowerCase() : null;
  const text = [title, why && why !== title?.toLowerCase() ? why : null]
    .filter(Boolean)
    .join(" · ");
  return text || null;
}

/** What the research loop is doing, and why it waits. */
export const RESEARCH_LOOP_LABELS: Record<string, string> = {
  disabled: "Off",
  waiting: "Waiting",
  proposed: "Proposed an idea",
  queued: "Backtest queued",
  scored: "Scored a backtest",
  interpreted: "Recorded what it learned",
  skills_reviewed: "Reviewed learned skills",
  retrying: "Retrying a backtest",
  preempted: "Paused for trading work",
  failed: "Backtest failed",
  invalid: "Strategy did not run",
  abandoned: "Gave up on a backtest",
  proposal_turn_failed: "Idea turn failed",
  unavailable: "Status unavailable",
  waiting_for_tape: "Waiting for tape",
  using_previous_tape: "Using previous tape",
  waiting_for_seal: "Waiting for the session to close",
  waiting_for_close_delay: "Waiting for the day's books to settle",
  day_variants_exhausted: "Tonight's evaluation budget is spent",
  day_turns_exhausted: "Today's research turns are used up",
  day_calls_exhausted: "Today's model calls are used up",
  day_usd_exhausted: "Today's research spend is used up",
  trial_allowance_spent: "Campaign trials are used up",
  infrastructure_failures: "Paused after repeated failures",
  research_model_unavailable: "The research model is not answering; it will be asked again later",
  lease_held: "Another runner is working",
  decision_preempted: "Paused for trading work",
  no_eligible_work: "Nothing to do",
  guidance_unavailable: "Research will continue without guidance",
  plan_text_invalid: "Guidance was empty or unusable",
  attempted: "Guidance requested",
  goal_turns_idle: "Paused after two turns without new evidence",
  goal_achieved: "Every ready arena set a new Explore peak",
  archive_bars_calendar_mismatch: "Archive bars do not match the exchange calendar",
  archive_bars_months_incomplete: "Archive bars cover too few months",
  campaign_closed: "Campaign closed",
  night_planned: "Saved tonight's guidance",
  plan_turn_running: "Planning tonight's research",
  goal_turn_running: "Research turn running",
  skill_review_running: "Reviewing learned skills",
  scoreboard_cash: "Scored the last session's intraday strategies",
  scoreboard_swing: "Scored a swing strategy on the last session's open",
  scoreboard_options: "Replayed options strategies on the last session's tape",
  goal_step_finished: "Finished a research turn",
  goal_turn_failed: "Research turn failed",
  written: "Written",
  plan_model_unavailable: "The planning model did not answer",
  plan_turn_failed: "The planning turn failed",
  plan_empty: "The planning model wrote no plan",
  swing_registration_failed: "A confirmed swing strategy could not be added to the library",
  research_finalist_frozen: "Daily-bar tests are closed while a finalist is confirmed",
  waiting_for_unseen_quote_tape: "Waiting for unseen quote sessions",
  holdout_passed: "Finalist passed confirmation",
  holdout_finished: "Confirmation finished",
  waiting_for_future_holdout: "Waiting for the confirmation months",
  waiting_for_holdout_tape: "Waiting for confirmation tape",
  arena_quota_spent: "Arena night quota spent",
  all_arenas_exhausted: "All arenas exhausted for the night",
  validate_looks_spent: "Validation looks used up",
  overfit_suspected: "Overfit suspected in forward sessions",
  after_session: "After session",
  non_session: "Non-session day",
  plan_written: "Plan written",
  replanned: "Replanned",
  validated: "Validated",
  promoted: "Promoted",
  partition_rolled: "Partition rolled",
  keep: "Kept",
  reject: "Rejected",
};

/** Plain names for the five permanent research arenas. */
export const ARENA_LABELS: Record<string, string> = {
  cash_swing: "Cash swing",
  cash_intraday: "Cash intraday",
  "options:open": "Options · Open",
  "options:midday": "Options · Midday",
  "options:afternoon": "Options · Afternoon",
};

/** What an old gate turn suggested. */
export const IDEA_LABELS: Record<string, string> = {
  buy_call: "Buy call",
  buy_put: "Buy put",
};

/** A gate prospect's heading: "NIFTY 26000 CE · Buy call · strike 26000 · expiry 2026-10-20 · lot 65". */
export function prospectTitle(
  p: GateProspect,
  index?: Map<string, InstrumentRecord>,
): string {
  return [
    instrumentName(p.instrument_key, index),
    plain(p.idea, IDEA_LABELS),
    `strike ${p.strike}`,
    `expiry ${p.expiry}`,
    `lot ${p.lot_size}`,
  ].join(" · ");
}

/** Why a lane turn failed. */
export const TURN_ERROR_LABELS: Record<string, string> = {
  agent_exited: "Stopped by restart",
  response_validation: "Invalid model reply",
  turn_timeout: "Timed out",
};

/** The paper desk's decision on a lane plan, from the plan outcome journal. */
export const PAPER_DECISION_LABELS: Record<string, string> = {
  committed_for_paper_execution: "Queued for paper execution",
  shadow_not_executed: "Validated only; nothing executed",
  refused_by_validation: "Refused at validation",
  agent_paper_claim_unavailable: "No active decision claim",
  agent_paper_book_not_ready: "Refused: the book was not ready",
  agent_paper_no_validated_decision: "Refused: no validated decision",
  agent_paper_decision_expired: "Refused: the claim deadline passed",
  agent_paper_portfolio_changed: "Refused: the portfolio changed",
  agent_paper_policy_changed: "Refused: the policy changed",
  agent_paper_turn_binding_invalid: "Refused: the turn binding differed",
  agent_paper_instrument_revision_changed: "Refused: the allowlist changed",
  agent_paper_outside_session: "Refused: outside the session window",
  agent_paper_output_secret_refused: "Refused: credential-shaped output",
  agent_paper_option_terms_changed: "Refused: the option entry terms changed",
};

/** The shipped strategies the executor can run as a fallback. */
export const REFERENCE_STRATEGY_LABELS: Record<string, string> = {
  opening_range_breakout: "Opening range breakout",
  vwap_reversion: "VWAP reversion",
  relative_strength: "Relative strength",
  bollinger_reversion: "Bollinger reversion",
  order_book_imbalance: "Order book imbalance",
  circuit_magnet: "Circuit magnet",
  volume_climax_reversal: "Volume climax reversal",
  vwap_trend: "VWAP trend",
  vwap_reclaim: "VWAP reclaim",
  nifty_option_orb_vwap: "Nifty option opening range breakout",
  nifty_option_momentum_pullback: "Nifty option momentum pullback",
};

export const SHADOW_LABELS = {
  title: "Forward test",
  paper: "Active paper strategy",
  shadow: "Shadow strategy",
  coverage: "Scans evaluated",
  scheduledEnd: "Scheduled end",
  workerFailures: "Worker failures",
  markedPnl: "Marked profit after costs",
  fees: "Fees",
  fills: "Fills",
  open: "Open positions",
  refusals: "Refused actions",
  comparable: "Both books covered the same scans.",
  insufficient: "The results have limited comparability.",
  idle: "Waiting for a candidate",
  running: "Collecting evidence",
  between_sessions: "Waiting for the next session",
  completed: "Session complete",
  inconclusive: "Inconclusive",
  unavailable: "Forward test unavailable",
  strategy_shadow_disabled: "The operator disabled the forward test.",
  strategy_shadow_restarted: "The controller restarted during the window.",
  strategy_shadow_stopped: "The controller stopped during the window.",
  strategy_shadow_receipt_gap: "The shadow missed market data.",
  strategy_shadow_no_coverage: "The shadow evaluated no scans.",
  strategy_shadow_session_missed: "The shadow missed a scheduled session.",
  strategy_shadow_build_changed: "The strategy execution build changed.",
  strategy_shadow_priority_failed:
    "The worker could not lower its scheduling priority.",
};

/** The strategy executor's states, reasons and action outcomes. */
export const STRATEGY_LABELS: Record<string, string> = {
  ready: "Running on each scan",
  calling: "Running a call",
  blocked: "Not running",
  nifty_options_disabled: "Nifty options are switched off in the paper config",
  option_catalog_unavailable: "Waiting for today's Nifty contracts",
  option_spot_unavailable: "Waiting for a fresh Nifty price",
  option_quotes_stale: "Waiting for fresh option quotes near the money",
  option_expiry_day: "No new options on expiry day",
  option_lot_unaffordable:
    "One lot near the money costs more than the options cash",
  no_active_strategy: "No accepted strategy yet",
  strategy_lane_stood_down: "The desk lane chose to run no strategy",
  accepted: "Accepted by research",
  fallback: "Fallback: a shipped strategy that has not passed acceptance",
  strategy_engine_changed: "Accepted on a different engine build",
  strategy_adapter_changed: "Accepted with different execution code",
  strategy_library_unavailable: "The strategy library could not be read",
  strategy_exit: "The strategy crashed",
  strategy_wall_timeout: "The strategy ran past its time limit",
  strategy_output_limit: "The strategy printed too much",
  strategy_output_invalid: "The strategy returned actions Nivra cannot use",
  strategy_missing_on_observation:
    "The strategy has no function to answer a scan",
  strategy_worker_build_changed:
    "Nivra was upgraded while running; restart it to run strategies",
  strategy_output_non_finite:
    "The strategy printed a number that is not finite",
  strategy_output_schema: "The strategy's reply had the wrong shape",
  strategy_too_many_actions: "The strategy asked for too many actions",
  strategy_unknown_instrument:
    "The strategy named an instrument it was not shown",
  strategy_call_panicked: "The strategy call failed",
  strategy_sandbox_unavailable: "The sandbox was unavailable",
  filled: "Filled",
  exit_revised: "Exit updated",
  exit_revision_rejected: "Exit update refused",
  quote_unavailable: "Refused: no fresh quote",
  price_above_max: "Refused: the price was above the strategy's limit",
  price_below_min: "Refused: the sale price was below the strategy's limit",
  protective_exit_pending: "Refused: a protective exit is already in progress",
  exit_intent_invalid: "Refused: the combined exit instructions are invalid",
  sizing_policy_exceeded: "Refused: the whole position exceeds its risk budget",
  sleeve_loss_room_insufficient:
    "Refused: not enough of today's loss limit is left for one lot",
  action_cash: "Refused: not enough cash",
  strategy_position_inherited:
    "Refused: an earlier strategy opened this position",
  action_sell_unheld: "Refused: nothing held to sell",
  action_sell_units: "Refused: more units than held",
  action_allowlist: "Refused: instrument not allowed",
  action_bounds: "Refused: the action was malformed",
  action_schema: "Refused: the action was malformed",
  action_zero_units: "Refused: the size came to zero units",
  action_time_exit_expired: "Refused: the exit time had passed",
  action_revise_unheld: "Refused: nothing held to update",
  agent_fno_options_only: "Refused: the F&O model trades Nifty options only",
};

/** An action outcome in plain words; other gate refusals read "Refused: …". */
export function strategyOutcome(code: unknown): string {
  const text = String(code ?? "");
  if (Object.hasOwn(STRATEGY_LABELS, text)) return STRATEGY_LABELS[text];
  if (Object.hasOwn(refusalLabels, text))
    return `Refused: ${refusalLabels[text]}`;
  return plain(code);
}

/** How a strategy id stands in the book, as a distinct status. */
export const IDENTITY_LABELS: Record<string, string> = {
  active: "Active now",
  approved: "Approved by research",
  fallback: "Configured fallback",
  shadow: "Shadow",
};

/** What the selector decided, in the owner's words. */
export const SELECTION_DECISION_LABELS: Record<string, string> = {
  keep: "Kept the incumbent",
  switch: "Switched",
  stand_down: "Stood down",
};

/** Why the selector decided it. Unknown reasons read as sentence case. */
export const SELECTION_REASON_LABELS: Record<string, string> = {
  deadline_keep: "The desk missed its deadline. The current strategy can still run.",
  deadline_fallback: "The desk missed its deadline. A configured fallback took over.",
  deadline_stand_down: "The desk missed its deadline and no strategy could run.",
  failing: "The host stopped the failing strategy.",
  selection_owner_pinned:
    "The owner pinned this sleeve, and a pin outranks every selection.",
  selection_incumbent_retained:
    "The incumbent stays: nothing proposed a change.",
  selection_challenger_ahead:
    "The challenger led the incumbent after costs on the compared dates.",
  selection_without_comparison:
    "No finished comparison governed this switch.",
  selection_initial: "The sleeve selected its first eligible strategy.",
  selection_cooldown_active:
    "The sleeve switched recently, so it waits out the cooldown.",
  comparison_required: "A completed comparison is required to replace the incumbent.",
  selection_evidence_after_cutoff:
    "The comparison used evidence after the decision cutoff.",
  selection_challenger_ineligible:
    "The challenger cannot run on this build, so it cannot win.",
  selection_challenger_mismatch:
    "The comparison named a different winner than the proposal.",
  selection_no_incumbent:
    "No strategy was eligible to take new risk, so the sleeve stays in cash.",
  comparison_pending: "A comparison for this session has not finished.",
  comparison_window_protected:
    "The comparison window is protected; the incumbent keeps the sleeve.",
};

/** The selection record's own reason in plain words. */
export function selectionReason(code: unknown): string {
  return typeof code === "string" &&
    Object.hasOwn(SELECTION_REASON_LABELS, code)
    ? SELECTION_REASON_LABELS[code]
    : plain(code);
}

/** The per-sleeve selection record, in the owner's words. */
export const SELECTION = {
  title: "Sleeve selection",
  titleHint:
    "Which strategy may take new risk in each sleeve, the comparison it read, and why it chose. The host's own rule and the desk lane's turn both write this record.",
  latest: "Latest decision",
  history: "Selection history",
  historyHint:
    "Every decision either authority journalled for this session, newest first.",
  none: "No selection decision yet.",
  noneHint:
    "The sleeve runs its configured fallback until a decision is journalled.",
  noHistory: "No decision has been journalled for this session yet.",
  cutoff: "Decided at",
  session: "Session",
  authority: "Decided by",
  incumbent: "Incumbent",
  challenger: "Challenger",
  noChallenger: "No challenger named",
  cashBaseline: "Cash baseline",
  paired: "Paired after-cost result",
  pairedNone: "No observations: the comparison had no common dates.",
  pairedPending: "Inconclusive: the comparison has not finished.",
  pairedRefused: "Rejected: the comparison refused to run.",
  pairedZero: "Measured zero after costs.",
  commonDates: (days: number) =>
    `${days} common ${days === 1 ? "date" : "dates"}`,
  drawdown: "Drawdown",
  fees: "Fees",
  coverage: "Coverage",
  nextReview: "Next review",
  pinned: "An owner pin holds this sleeve.",
  turn: "Read the turn that decided",
  unavailable: "The selection record could not be read.",
  decision: "Decision",
  reason: "Reason",
  awaiting: (names: string[]) => `Waiting for ${names.join(", ")}.`,
  truncation: "Older decisions are outside the loaded window.",
};

export const sentenceCase = (text: string) =>
  text.charAt(0).toUpperCase() + text.slice(1);

/** The plain label for a code. Null and empty read "Not reported"; unknown codes get sentence case. */
export function plain(
  code: unknown,
  table: Record<string, string> = LABELS,
): string {
  if (code == null || code === "") return "Not reported";
  const text = String(code).trim();
  if (Object.hasOwn(table, text)) return table[text];
  // "PARTIAL" reads as "Partial"; "opening-range-breakout" as "Opening range breakout".
  const words = /^[A-Z]{5,}$/.test(text)
    ? text.toLowerCase()
    : /^[a-z0-9]+(-[a-z0-9]+)+$/.test(text)
      ? text.replaceAll("-", " ")
      : text;
  return sentenceCase(words.replaceAll("_", " ").replace(/\s+/g, " "));
}

/** Instrument class ("cash", "future") as a title; unknown classes read as sentence case. */
export function classLabel(kind?: string | null) {
  return kind ? plain(kind, instrumentClassLabels) : "Class not reported";
}

/** First 8 characters of a hash or id, with the full value kept for a tooltip. */
export function shortId(hash: unknown): { text: string; title?: string } {
  if (hash == null || hash === "") return { text: "Not reported" };
  const full = String(hash);
  return full.length > 8
    ? { text: full.slice(0, 8), title: full }
    : { text: full };
}

/** Model prose with snake_case code names spoken as words. Still plain text. */
export const spoken = (text: string) =>
  text.replace(/\b[a-z][a-z0-9]*(?:_[a-z0-9]+)+\b/g, (m) =>
    m.replaceAll("_", " "),
  );

/** A person-readable instrument name: the recorded record when known, else the key without its segment prefix. */
export function instrumentName(
  key: string | null | undefined,
  index?: Map<string, InstrumentRecord>,
): string {
  if (!key) return "Unknown instrument";
  const record = index?.get(key);
  if (record) return instrumentLabel(record).primary;
  const cut = key.indexOf("|");
  return cut >= 0 && cut < key.length - 1 ? key.slice(cut + 1) : key;
}

/** "No trade" or "2 trades proposed"; null when the plan does not say. */
export function tradesProposed(actions?: number | null): string | null {
  if (actions == null) return null;
  return actions
    ? `${actions} ${actions === 1 ? "trade" : "trades"} proposed`
    : "No trade";
}

/** One line for a lane turn: gate verdict, plan outcome or error. */
export function turnOutcome(t: AgentTurn): string {
  if (t.verdict) {
    const count = t.verdict.prospects?.length ?? 0;
    return [
      t.verdict.escalate ? "Escalated" : "Declined",
      count && `${count} ${count === 1 ? "prospect" : "prospects"}`,
      t.verdict.reason,
    ]
      .filter(Boolean)
      .join(" · ");
  }
  if (t.plan) {
    const { status, stance, actions } = t.plan;
    return [
      status === "validated" ? null : plain(status),
      stance && plain(stance),
      tradesProposed(actions),
    ]
      .filter(Boolean)
      .join(" · ");
  }
  return t.error
    ? plain(t.error, TURN_ERROR_LABELS)
    : t.status
      ? plain(t.status)
      : "—";
}

/** One requested plan action as a phrase: "buy 2 of NIFTY 25200 CE". */
export function requestedAction(action: RequestedAction): string {
  const name = instrumentName(action.instrument_key);
  const units = action.units != null ? ` ${action.units} of` : "";
  switch (action.side) {
    case "buy":
      return `Buy${units} ${name}`;
    case "sell":
      return `Sell${units} ${name}`;
    case "revise_exit":
      return `Revise the exit of ${name}`;
    default:
      return `Trade${units} ${name}`;
  }
}

/** What the model asked this turn, when the journal recorded the request:
 * the plan's actions or the strategy choice. Null when nothing was asked. */
export function requestedText(t: AgentTurn): string | null {
  if (t.plan?.requested) {
    if (!t.plan.requested.length) return "No trade proposed";
    return t.plan.requested.slice(0, 3).map(requestedAction).join("; ");
  }
  if (t.selection) {
    const asked = t.selection.strategy_id;
    return asked ? `Run ${asked}` : "Stand the cash sleeve down";
  }
  return null;
}

/** What the host did about the request: the recorded fate of a strategy
 * choice, or the paper desk's decision on a plan an older journal holds. A request whose outcome
 * the journal does not hold reads "Not reported"; it is never inferred. */
export function hostDecision(t: AgentTurn): string | null {
  if (t.selection) {
    const s = t.selection;
    const choice = s.strategy_id ? ` ${s.strategy_id}` : "";
    switch (s.status) {
      case "applied": {
        const applied = s.active ?? s.lane_selection?.strategy_id;
        if (applied && applied !== s.strategy_id)
          return `Kept ${applied}`;
        if (applied) return `Applied ${applied}`;
        if (s.lane_selection?.strategy_id === null) return "Stood down";
        return "Choice recorded";
      }
      case "discarded":
        return `Discarded${choice} — ${s.reason ?? "Not reported"}`;
      case "failed":
        return `Not applied${choice} — ${s.error ?? "Not reported"}`;
      default:
        return plain(s.status);
    }
  }
  if (t.lane === "fno" && t.plan) {
    const status = t.paper?.status;
    return status
      ? `Paper desk: ${plain(status, PAPER_DECISION_LABELS)}`
      : `Paper desk: ${STATE_TEXT.notReported}`;
  }
  return null;
}

/** The turn's recorded evidence as tooltip lines: the host's verdict on each
 * requested action, the recorded hashes and the restart count. */
export function turnEvidenceDetail(t: AgentTurn): string {
  const lines: string[] = [];
  for (const verdict of t.plan?.verdicts ?? []) {
    const target = verdict.instrument_key
      ? ` ${instrumentName(verdict.instrument_key)}`
      : "";
    lines.push(
      verdict.ok
        ? `Accepted${target}: ${verdict.units ?? 0} units`
        : `Refused${target}: ${verdict.reason ?? "Not reported"}`,
    );
  }
  if (t.artifact?.session_file)
    lines.push(`Session file: ${t.artifact.session_file}`);
  if (t.artifact?.prompt_sha256)
    lines.push(`Prompt SHA-256: ${t.artifact.prompt_sha256}`);
  if (t.artifact?.text_sha256)
    lines.push(`Answer SHA-256: ${t.artifact.text_sha256}`);
  if (t.restarts) lines.push(`Restarts: ${t.restarts}`);
  return lines.join("\n");
}

/** Market archive series labels, errors and range choices. */
export const ARCHIVE_LABELS: Record<string, string> = {
  archive_not_configured: "Market archive is not configured",
  archive_unavailable: "Market archive is unavailable",
  market_archive: "Market archive",
  archive_quote_minute: "Archive minute bars from quotes",
  archive_minute: "Archive minute bars",
  archive_daily: "Archive daily bars",
  archive_candle: "Archive candle",
  series_range_invalid: "Choose a valid date range",
  series_range_required: "Choose both start and end dates",
  series_range_too_large: "Selected date range is too wide",
  series_instrument_required: "Choose an instrument first",
  series_instrument_invalid: "Instrument selection is not valid",
};

export const ARCHIVE_RANGE_LABELS: Record<string, string> = {
  today: "Today (live)",
  "5d": "Past 5 days (1 min)",
  "7d": "Past 7 days (1 min)",
  "30d": "Past 30 days (daily)",
  "90d": "Past 90 days (daily)",
  custom: "Custom range",
};

/** State banner text for a controller whose loop stopped updating. */
export function stalledText(lastUpdateMs: number | null) {
  return {
    title: "The controller has stopped updating",
    body:
      lastUpdateMs === null
        ? "Its last update time is not reported."
        : `Its last update was at ${datetime(lastUpdateMs)}. The values below are from then.`,
  };
}

// ------------------------------------------------------------ workspace copy
// Every sentence the workspace shows the owner. Pages never inline prose.

/** Navigation: route → label, group and a one-line description for the palette. */
export const NAV = {
  progress:{label:"Progress & qualification",group:"Research",hint:"Overnight work and the path to paper trading"},scoreboard:{label:"Scoreboard",group:"Research",hint:"How each version performed in shadow sessions"},
  overview: {
    label: "Overview",
    group: "Trade",
    hint: "Equity, today's result and what is open",
  },
  "sleeve/options":{label:"Options",group:"Trade",hint:"Nifty options by trading window"},"sleeve/intraday":{label:"Intraday cash",group:"Trade",hint:"Cash positions for this session"},"sleeve/swing":{label:"Swing",group:"Trade",hint:"Delivery positions held across sessions"},
  portfolio: {
    label: "Portfolio & fills",
    group: "Trade",
    hint: "Positions, orders, fills and plans",
  },
  charts:{label:"Charts",group:"Look",hint:"Nifty, holdings and your watchlist"},
  instruments: {
    label: "Instruments",
    group: "Look",
    hint: "Catalog, option chains and price history",
  },
  lanes: {
    label: "Model lanes",
    group: "System",
    hint: "What the equity, review and research lanes did and said",
  },
  research: {
    label: "Research",
    group: "Research",
    hint: "Explore results, candidate families and workspace",
  },
  scanner: {
    label: "Scanner",
    group: "Look",
    hint: "Prospects, coverage and missing instruments",
  },
  strategies: {
    label: "Strategies",
    group: "Research",
    hint: "The running strategy, its forward test and research",
  },
  backtest: {
    label: "Backtest lab",
    group: "System",
    hint: "Replay a manifest and its quotes offline",
  },
  sessions: {
    label: "Sessions",
    group: "System",
    hint: "Current and archived paper sessions",
  },
  health: {
    label: "Health",
    group: "System",
    hint: "Readiness, feed, controller and alerts",
  },
} as const;
export const NAV_GROUPS = [
  "Trade",
  "Research",
  "Look",
  "System",
] as const;

export const SHELL = {
  brand: "Nivra",
  brandSub: "Paper desk",
  brandSubLive: "Live desk",
  menu: "Open navigation",
  closeMenu: "Close navigation",
  refresh: "Refresh everything",
  refreshing: "Refreshing",
  lock: "Lock",
  lockHint: "Lock the workspace and clear loaded data",
  evidence: "Evidence",
  evidenceHint: "Where every value on screen comes from",
  palette: "Search",
  paletteHint: "Jump to a page or run a command",
  paletteShortcut: "Ctrl K",
  palettePlaceholder: "Type a page, instrument or command",
  paletteEmpty: "Nothing matches.",
  paletteGroups: {
    pages: "Pages",
    actions: "Actions",
    sessions: "Sessions",
    instruments: "Instruments",
  },
  paletteSearching: "Searching the instrument catalog…",
  paletteCatalogHint: "Type two or more letters to search every instrument.",
  session: "Session",
  sessionCurrent: "current",
  feed: "Feed",
  tick: "Last tick",
  stream: "Stream",
  clock: "IST",
  broker: "Broker",
  ticker: "Watched prices",
  tickerEmpty: "No prices streamed yet",
  watching: "Watching",
  missing: "This page does not exist.",
  missingAction: "Go to the overview",
  themeLight: "Use light theme",
  themeDark: "Use dark theme",
  skip: "Skip to content",
  pages: "Pages",
  copy: "Copy",
};

export const CONNECTION_LABELS: Record<string, string> = {
  live: "Live stream",
  polling: "Polling",
  stale: "Connecting",
  locked: "Locked",
};

export const MODE_TEXT = {
  paper: "Paper",
  paperHint: "Simulated orders only. Nothing reaches a broker.",
  live: "Live trading",
  liveHint: (broker: string, account: string) =>
    `Live trading. Orders go to ${broker} for account ${account}.`,
  unknown: "Mode unknown",
  unknownHint: "The meta and summary reports do not agree on the trading mode.",
};

export const CONDITION_TEXT = {
  nominal: { chip: "Running", title: "", body: "" },
  starting: {
    chip: "Starting",
    title: "The controller is starting",
    body: "Values appear once its first summary is published.",
  },
  halted: {
    chip: "Halted",
    title: "Trading is halted",
    body: "The book accepts no new entries until the controller resumes.",
  },
  stopped: {
    chip: "Stopped",
    title: "The book is stopped",
    body: "No new entries are placed for the rest of this session.",
  },
  research: {
    chip: "Research only",
    title: "Research only",
    body: "No paper book is attached. Trading pages show no account data.",
  },
  closed: {
    chip: "Closed",
    title: "The session is closed",
    body: "These are the final values for the session.",
  },
  reducing: {
    chip: "Reducing only",
    title: "New entries are paused by the risk limit",
    body: "Protective stops and exits keep running; new buys stay blocked until review or session reset.",
  },
  degraded: {
    chip: "Partial data",
    title: "Some reports did not load",
    body: "Affected panels say so. Refresh to try again.",
  },
  stalled: { chip: "Stalled" },
  retry: "Refresh",
  reason: "Reason",
  missing: "Missing",
};

export const STATE_TEXT = {
  loading: "Loading",
  notReported: "Not reported",
  error: "This report did not load.",
  errorHint: "Refresh to try again.",
  unavailable: "Not available from this controller.",
  cached: "Showing the saved copy while the live read loads.",
  empty: "Nothing recorded yet.",
  stale: "Stale",
};

export const UNLOCK = {
  title: "Unlock the workspace",
  caption: "Paper desk · read only",
  helper: "Kept in this tab until you lock it.",
  label: "Dashboard token",
  placeholder: "Paste the token",
  show: "Show token",
  hide: "Hide token",
  submit: "Unlock",
  submitting: "Checking",
  errors: {
    authentication_required: "That token was not accepted.",
    rate_limited: "Too many attempts. Wait a minute and try again.",
    request_failed:
      "The dashboard did not answer. Check that the service is running.",
    empty: "Enter a dashboard token.",
  } as Record<string, string>,
};

/** A failure code as a sentence for the owner. */
export function failureText(code: unknown): string {
  const text = String(code ?? "");
  if (Object.hasOwn(UNLOCK.errors, text)) return UNLOCK.errors[text];
  if (text === "Enter a dashboard token.") return UNLOCK.errors.empty;
  return plain(text);
}

export const EVIDENCE = {
  title: "Evidence",
  body: "Where the values on screen come from, as the controller reported them.",
  identity: "Identity",
  broker: "Data broker",
  orders: "Order broker",
  account: "Account",
  session: "Session",
  version: "Controller version",
  asOf: "Reported at",
  received: "Received in this tab",
  connection: "Stream",
  projections: "Reports",
  revision: "Revision",
  issues: "Problems",
  noIssues: "Every report loaded.",
  catalog: "Instrument file",
  events: "Recent stream events",
  noEvents: "No stream events yet.",
  close: "Close",
  load: {
    ready: "Loaded",
    cached: "Saved copy",
    loading: "Loading",
    idle: "Not read",
    error: "Failed",
    unavailable: "Unavailable",
  },
};

export const CHART_TEXT = {
  empty: "No points recorded yet.",
  gap: "Shaded spans had no market data.",
  baseline: "Dashed line: starting capital.",
  staleValuation: "older valuation",
  staleNote: "Dashed marks used older held prices, not a fresh quote.",
};

export const LANE_LABELS: Record<string, string> = {
  desk: "Desk",
  research: "Research",
  review: "Review",
  // Only older journals name these. `equity` is the Desk lane's former name.
  equity: "Desk",
  fno: "F&O",
  gate: "Gate",
};
export const laneLabel = (lane: string) => LANE_LABELS[lane] ?? plain(lane);

export const SEVERITY_LABELS: Record<string, string> = {
  error: "Error",
  critical: "Critical",
  warning: "Warning",
  info: "Note",
};

export const OVERVIEW = {
  equity: "Equity",
  vsCapital: "vs capital",
  capital: "Capital",
  today: "Today's change",
  todayHint: "Change from opening equity, or the first checkpoint when opening equity is unavailable",
  cash: "Cash",
  exposure: "Exposure",
  fees: "Fees paid",
  fills: "fills",
  drawdown: "Deepest drawdown",
  drawdownHint: "Largest fall from a peak, from recorded checkpoints",
  spend: "Model spend today",
  spendHint: "Provider cost across all model lanes",
  equityChart: "Equity through the session",
  equitySummary: (points: number, first: string, last: string) =>
    `${points} recorded checkpoints, from ${first} to ${last}.`,
  staleValuation: (count: number) =>
    `${count} ${count === 1 ? "holding has" : "holdings have"} no fresh quote, so this equity uses an older price.`,
  staleValuationHint:
    "A held instrument has not ticked inside the freshness bound. The book keeps its last recorded mark and entries wait in that sleeve.",
  priceChart: "Watched instrument",
  priceSummary: (name: string, points: number) =>
    `${name}: ${points} minute bars from quote receipts.`,
  priceNote: "Minute bars from quote receipts, not exchange candles.",
  priceEmpty: "Choose an instrument in the price strip above.",
  sleeves: "Capital sleeves",
  sleeveCapital: "Allocated",
  sleeveEquity: "Equity",
  sleevePnl: "Result",
  sleeveOpen: "Open",
  sleeveShare: (part: number | null, whole: number | null) =>
    part !== null && whole
      ? `${Math.round((part / whole) * 100)}% of capital`
      : "",
  lastDecision: "Last selection decision",
  lastDecisionHint:
    "Why the host or the desk lane last chose what may take new risk in this sleeve.",
  positions: "Open positions",
  noPositions: "No open positions.",
  alerts: "Alerts",
  noAlerts: "No alerts for this session.",
  lanes: "Model lanes today",
  lanesLink: "Open the lanes",
  strategy: "Paper strategy",
  strategyLink: "Open strategies",
  noStrategy: "The strategy runner is not reported by this controller.",
  archived:
    "This is an archived session. Live charts show the current session only.",
  turns: "turns",
  failed: "failed",
};

export const POSITION_TEXT = {
  instrument: "Instrument",
  quantity: "Quantity",
  lots: (lots: number) => `${lots} ${lots === 1 ? "lot" : "lots"}`,
  entry: "Entry",
  mark: "Mark",
  unrealised: "Unrealised",
  target: "Target",
  stop: "Stop",
  marked: "Marked",
  margin: "Margin",
  greeks: "Greeks",
  decision: "Decision",
  openedBy: "Opened by",
  protection: "Protection",
};

export const FILL_TEXT = {
  title: "Fills",
  time: "Time",
  side: "Side",
  buy: "Buy",
  sell: "Sell",
  units: "Units",
  price: "Price",
  expected: "Expected",
  slippage: "Slippage",
  fee: "Fee",
  decision: "Decision",
  none: "No fills yet this session.",
};

export const PORTFOLIO = {
  capital: "Capital",
  cash: "Cash",
  equity: "Equity",
  highWater: "High-water mark",
  fees: "Recorded fees",
  fills: "Fills",
  book: "Book",
  stopped: "Stopped",
  halted: "Halted",
  closed: "Closed",
  open: "Open",
  modelLed: "Model-led entries",
  positions: "Positions",
  noPositions: "No open positions.",
  orders: "Order lifecycle",
  ordersHint:
    "Each order of the latest decision and each fill, through five stages. Only a fill record marks an order filled.",
  noOrders: "No orders in the latest decision.",
  plans: "Latest plan",
  planner: "Planner",
  decision: "Decision",
  pending: "Pending events",
  budget: "Decisions today",
  noPlan: "No plan recorded yet.",
  maxPrice: "limit",
  rationale: "Why",
  verdict: "Execution",
  allocations: "Capital allocations",
  allocationTime: "When",
  sleeve: "Sleeve",
  amount: "Amount",
  reason: "Reason",
  noAllocations: "No allocations recorded.",
  fillsTitle: "Fills this session",
  archivedFills: "Fills in this archived session",
};

export const STAGE_LABELS: Record<string, string> = {
  intent: "Intent",
  validated: "Validated",
  submitted: "Submitted",
  acknowledged: "Acknowledged",
  filled: "Filled",
};
export const STAGE_STATE_LABELS: Record<string, string> = {
  done: "done",
  failed: "failed",
  simulated: "simulated in paper",
  pending: "pending",
  absent: "not reached",
};
export const ALLOCATION_REASONS: Record<string, string> = {
  config_sleeves: "Set by the paper config",
};

export const INSTRUMENTS = {
  verified: "Verified cash",
  active: "Active today",
  derivatives: "Options & futures",
  all: "All captured",
  scopeLabel: "Catalog scope",
  search: "Search by symbol, key or underlying",
  segment: "Segment",
  kind: "Class",
  any: "Any",
  source: "Catalog source & files",
  fileDate: "File date",
  received: "Received",
  rows: "Rows read",
  rejected: "Rows rejected",
  hashes: "Source files",
  coverage: "Coverage",
  symbol: "Instrument",
  livePrice: "Price",
  sessionMove: "Move",
  status: "Desk status",
  lot: "Lot",
  tick: "Tick",
  expiry: "Expiry",
  strike: "Strike",
  margin: "Margin",
  cashVerified: "Verified",
  yes: "Yes",
  no: "No",
  held: "Held",
  shortlist: "Scanner",
  watching: "Watching",
  watch: "Watch",
  openChart: "Open in Charts",
  contractDetails: "Contract details",
  liveSnapshot: "Desk snapshot",
  instrumentKey: "Instrument key",
  screen: "Screen",
  entry: "Entry",
  qty: "Qty",
  unrealised: "Unrealised",
  statVerified: "Verified cash",
  statActive: "Active on desk",
  statDerivatives: "Options contracts",
  statWatchlist: "Chart watchlist",
  loadMore: "Load more",
  shown: (shown: number, total: number) => `${shown} of ${total} shown`,
  none: "No instruments match.",
  noneActive: "No open holdings, scanner picks or watched symbols yet.",
  history: "Price history",
  historyPick: "Choose an instrument in the catalog to see its history.",
  range: "Range",
  from: "From",
  to: "To",
  apply: "Show",
  chain: "Option chain",
  chainPick: "Choose a future or option to see its chain.",
  call: "Call",
  put: "Put",
  futures: "Futures",
  ambiguous: "Ambiguous",
  unavailableStrikes: (n: number) => `${n} strikes are not available.`,
  catalogCaption: "Instrument catalog",
  displayOnly: "Tradable universe, live desk status, option chains and archive history. Display only.",
  bars: (n: number) => `${n} bars`,
  dailyNote: "Daily bars from the market archive.",
  minuteNote: "Minute bars from the market archive.",
};

export const SCANNER = {
  coverage: "Coverage",
  universe: "Universe",
  fresh: "Fresh",
  stale: "Stale",
  unseen: "Not seen",
  eligible: "Eligible",
  presented: "Shown",
  oldestFresh: "Oldest fresh scan",
  maxAge: "Scan window",
  reasons: "Screen results",
  noReasons: "No screen results yet.",
  prospects: "Prospects",
  missing: "Missing or stale",
  noProspects: "No prospects in this scan.",
  noMissing: "Every instrument in the universe was seen.",
  symbol: "Instrument",
  price: "Price",
  change: "Change",
  samples: "Samples",
  age: "Age",
  screen: "Screen",
  lastSeen: "Last seen",
  diagnostic: "Detail",
  watchHint: "Choose a row to chart it on the overview.",
  displayOnly:
    "Display evidence only. Screening prices are not executable quotes.",
  truncated: "The missing list was cut short by the server.",
};

export const SCREEN_LABELS: Record<string, string> = {
  fresh: "Fresh",
  fresh_low_liquidity: "Fresh, thin liquidity",
  stale: "Stale receipt",
  unseen: "Not seen this session",
  spread_above_bound: "Spread too wide",
  no_valid_receipt: "No valid receipt",
};

export const SESSIONS = {
  list: "Sessions",
  date: "Date",
  status: "Status",
  phase: "Phase",
  capital: "Capital",
  cash: "Cash",
  equity: "Equity",
  result: "Result",
  positions: "Positions",
  fills: "Fills",
  current: "Current",
  stale: "Old snapshot",
  provenance: "Provenance",
  asOf: "Reported at",
  broker: "Broker",
  account: "Account",
  mode: "Mode",
  none: "No sessions recorded.",
  selected: "Selected session",
  selectHint:
    "Choose a session to see its book. The whole workspace follows your choice.",
  noPositions: "No positions held at this checkpoint.",
  noFills: "No fills recorded in this session.",
  tradingControls: "No trading controls exist for any session.",
};
export const SESSION_STATUS_LABELS: Record<string, string> = {
  open_snapshot: "Open",
  archived_snapshot: "Archived",
  closed: "Closed",
  stopped: "Stopped",
  halted: "Halted",
  declared_report_hash_checked: "Report hash checked",
};

export const STRATEGIES = {
  run: "Paper strategy",
  optionsRun: "Options strategy",
  optionsWatching: (contracts: number, affordable: number) =>
    `Watching ${contracts} contracts near the money; ${affordable} affordable`,
  optionsMinutes: "Minutes of Nifty prices",
  optionsEntries: "Buys today",
  notReported: "This controller does not report a strategy runner.",
  off: "The strategy runner is switched off in the paper config.",
  basis: "Basis",
  author: "Written by",
  registered: "Registered",
  tapes: "Tested on",
  trades: "Replay trades",
  net: "Replay result",
  winRate: "Win rate",
  worstDrawdown: "Worst drawdown",
  calls: "Calls today",
  failures: "Failed calls",
  skipped: "Skipped scans",
  lastCall: "Last call",
  lastFailure: "Last failure",
  fallbacks: "Fallback order",
  fallbackHint:
    "Shipped strategies that run while none is accepted, best first.",
  actions: "Recent actions",
  noActions: "No actions yet today.",
  refusals: "Refused actions",
  noRefusals: "Nothing refused today.",
  fills: "Strategy fills",
  noFills: "No strategy fills today.",
  outcome: "Outcome",
  time: "Time",
  side: "Side",
  units: "Units",
  instrument: "Instrument",
  by: "by",
  shadowNone: "No forward test is set up.",
  vs: "against",
  shadowStrategy: "Shadow",
  comparator: "Compared with",
  eligible: "Eligible scans",
  evaluated: "Evaluated",
  coveragePct: (bps: number) => `${(bps / 100).toFixed(1)}% of scans`,
  compare: "Side by side",
  loop: "Research loop",
  loopOff: "The research loop is off.",
  loopNone: "This controller does not report a research loop.",
  missingDays: (dates: string[]) => `Missing bars on ${dates.join(", ")}`,
  extraDays: (dates: string[]) => `Unexpected bars on ${dates.join(", ")}`,
  monthsCovered: (months: number) =>
    `The archive covers ${months} of 11 months`,
  tape: "Tape",
  nextStep: "Next step",
  nextWork: "Next work",
  loopAfterClose: (minutes: number) => {
    const hours = Math.floor(minutes / 60);
    const rest = minutes % 60;
    const span = [
      hours ? `${hours} hour${hours === 1 ? "" : "s"}` : null,
      rest ? `${rest} minute${rest === 1 ? "" : "s"}` : null,
    ]
      .filter(Boolean)
      .join(" ");
    return `It starts ${span} after the session close.`;
  },
  lastStep: "Last step",
  budget: "Today's budget",
  ideas: "Explore trials",
  turns: "Model turns",
  modelCalls: "Model calls left",
  spend: "Spend",
  campaign: "Campaign",
  arenas: "Research arenas",
  partition: "Partition",
  looks: "Validate looks",
  lifetimeTrials: "Lifetime trials",
  forwardCount: "Forward",
  eligibleCount: "Eligible",
  demotedCount: "Demoted",
  quota: "Tonight",
  replans: "Replans",
  trials: "Trials",
  window: "Development window",
  latest: "Latest experiment",
  verdict: "Verdict",
  experimentNet: "Net result",
  family: "Idea family",
  incumbents: "Strategies kept",
  night: (night: string) => `Research night · ${night}`,
  nightPlan: "Night plan",
  nightPlanNone: "No plan step",
  goalTurns: "Research turns",
  backtests: (bars: number, replay: number, minute: number, option: number) =>
    `${bars + replay + minute + option} (daily ${bars}, quote ${replay}, minute ${minute}, options ${option})`,
  backtestsLabel: "Backtests",
  verdicts: "Verdicts",
  registrations: "Added to library",
  runnable: (cash: number, options: number, swing: number) =>
    `intraday ${cash}, options ${options}, swing ${swing}`,
  runnableLabel: "Runnable versions",
  blocker: "First blocker",
  blockerNone: "None",
  noProgress: "No backtests ran this night",
  library: "Research library",
  libraryEmpty: "No candidates registered yet.",
  libraryTruncated: "Only the newest candidates are shown.",
  candidate: "Candidate",
  hypothesis: "Hypothesis",
  state: "State",
  evidence: "Evidence",
  source: "Source",
  result: "Result",
  session: "Session",
  left: (n: number | null | undefined, of: number | null | undefined) =>
    n == null
      ? "Not reported"
      : of == null
        ? `${n} left`
        : `${n} of ${of} left`,
};

export const BACKTEST = {
  input: "Replay input",
  manifest: "Manifest",
  manifestHint: "JSON: the instrument universe and settings. Up to 512 KiB.",
  events: "Quote events",
  eventsHint: "One JSON quote per line, in receipt order. Up to 4 MiB.",
  example: "Load the example",
  exampleLoading: "Loading example",
  run: "Run replay",
  running: "Replaying",
  clear: "Clear",
  synthetic: "Synthetic example",
  report: "Report",
  reports: "Recent reports",
  reportsHint: "Kept in this tab only, newest first, at most ten.",
  noReport: "Run a replay to see its report here.",
  pnl: "Result if flat",
  drawdown: "Maximum drawdown",
  fees: "Fees",
  eventCount: "Events replayed",
  session: "Session",
  clock: "Clock",
  limitations: "Limitations",
  curve: "Equity curve",
  curveSummary: (n: number) => `${n} equity points from the replay.`,
  hashes: "Reproducibility",
  hashesHint: "The same engine, manifest and data give the same report.",
  engine: "Engine",
  manifestHash: "Manifest",
  dataHash: "Data",
  download: "Download report",
  cli: "Reproduce on the command line",
  tooLarge: (what: string, limit: string) =>
    `The ${what} is larger than ${limit}.`,
  invalidJson: "The manifest is not valid JSON.",
  errors: {
    backtest_paused_for_trading:
      "Replays are paused while the paper session trades. Use the research-only dashboard.",
    replay_unavailable: "The replay did not run.",
    session_changed: "The workspace was locked during the replay.",
    authentication_required: "The token is no longer accepted.",
  } as Record<string, string>,
};

export const HEALTH = {
  readiness: "Readiness",
  status: "Status",
  reason: "Reason",
  lifecycle: "Lifecycle",
  checked: "Checked",
  models: "Model start-up",
  feed: "Market feed",
  feedState: "State",
  feedMode: "Connection",
  lastTick: "Last tick",
  cachedKeys: "Instruments cached",
  depthStream: "Depth stream",
  depthQuotes: "Fresh depth quotes",
  keyFreshness: "Key freshness",
  keyQuietFamilies: "Quiet families",
  keySilentSince: "Silent since",
  keyStaleSince: "Stale since",
  keyHealthBasis:
    "Silent means no tick since the subscription. Stale means the last tick is older than the 2-second executable window.",
  reconnects: "Reconnects",
  fallback: "Fallback",
  oldestScan: "Oldest scan",
  history: "History preparation",
  readyInstruments: "Instruments ready",
  target: "Target session",
  failure: "Failure",
  controller: "Controller loop",
  liveness: "Liveness",
  age: "Age of last loop",
  maxAge: "Allowed age",
  lastLoop: "Last completed loop",
  deadline: "Next expected by",
  generation: "Loop number",
  book: "Book",
  bookState: "Book state",
  readFailure: "Read failure",
  operational: "Operational health",
  opMissing: "This controller does not report operational health.",
  opUnsupported:
    "Operational health arrived in a format this workspace does not read.",
  capture: "Captured",
  calendar: "Exchange calendar",
  calendarSource: "Source",
  coveredRange: "Covers",
  today: "Operational date",
  coverage: "Today",
  requested: "Requested session",
  historical: "Last historical session",
  daysLeft: "Coverage left",
  expiring: "The calendar runs out soon. Load the next exchange calendar.",
  expired: "The calendar has run out. Load the next exchange calendar.",
  warningBasis: "Warning starts",
  warningDays: (n: number | null | undefined) =>
    n == null ? "Not reported" : `${n} days before the end`,
  alerts: "Alert delivery",
  store: "Store",
  queued: "Queued",
  retrying: "Retrying",
  accepted: "Accepted",
  dead: "Quarantined",
  dropped: "Dropped",
  inFlight: "In flight or failed",
  lastAccepted: "Last accepted",
  lastFailure: "Last failure",
  window: "Retained window",
  guarantee: "Delivery guaranteed",
  budgets: "Model budgets today",
  lane: "Lane",
  model: "Model",
  calls: "Calls",
  cost: "Spend",
  overBudget: "Over budget",
  noBudgets: "No model lanes are configured.",
  attribution: "Today's result, explained",
  realized: "Realised",
  marked: "Marked",
  gross: "Before costs",
  totalFees: "Fees",
  slippage: "Slippage",
  costDrag: "Total costs",
  net: "After costs",
  turnover: "Turnover",
  notional: "Traded value",
  turnoverRatio: "Turnover ratio",
  feeDrag: "Fee drag",
  slipDrag: "Slippage drag",
  drawdown: "Drawdown",
  highWater: "High-water mark",
  currentDd: "Current drawdown",
  maxDd: "Deepest drawdown",
  ddDuration: "Longest drawdown",
  ddIncomplete: "Drawdown is from recorded checkpoints only:",
  services: "Services",
  retention: "Archive retention",
  telemetry: "Independent telemetry",
  researchTasks: "Research tasks",
  alertList: "Alerts",
  noAlerts: "No alerts.",
  bp: (v: number | null | undefined) =>
    v == null ? "Not reported" : `${v.toFixed(1)} bp`,
  ratio: (v: number | null | undefined) =>
    v == null ? "Not reported" : `${v.toFixed(2)}×`,
};

export const LANES = {
  overview: "Lanes today",
  all: "All lanes",
  turns: "Turns",
  calls: "Calls",
  failed: "Failed",
  fallbacks: "Fallbacks",
  latency: "Typical time",
  slowest: "Slow turns",
  tokens: "Tokens",
  cost: "Spend",
  lastTurn: "Latest",
  usageLoaded: "From the turns loaded here",
  triggers: "Why lanes woke up",
  noTriggers: "No triggers recorded.",
  timeline: "Turns through the day",
  turnList: "Turns",
  noTurns: "No turns in this lane yet.",
  conversation: "Conversation",
  conversationHint:
    "What Nivra sent the model, and what the model did and said.",
  chooseLane: "Choose a lane to read its conversation.",
  noExchanges: "No conversation recorded for this lane yet.",
  older: "Load older",
  liveNow: "Working now",
  liveEnded: "Finished",
  worked: (d: string) => `Worked for ${d}`,
  working: "Working…",
  incomplete: "Cut off before it finished",
  showMore: "Show more",
  showLess: "Show less",
  brief: "Brief from Nivra",
  briefCut: (bytes: number) => `Shortened by the server from ${bytes} bytes.`,
  reasoning: "Reasoning",
  ranTools: (n: number) => `Ran ${n} ${n === 1 ? "tool" : "tools"}`,
  toolsFailed: (n: number) => `${n} failed`,
  args: "Input",
  result: "Result",
  noResult: "No result yet.",
  cut: "Shortened by the server",
  toolOk: "Succeeded",
  toolFailed: "Failed",
  model: "Model",
  tokensIn: "in",
  tokensOut: "out",
  cached: "cached",
  fallbackTo: "Fell back to",
  prospects: "Prospects for the F&O lane",
  journalTruncated: "Older turns are not loaded.",
  executionNote:
    "Lane output is evidence only. Orders come from the deterministic paper desk.",
  close: "Close the conversation",
  laneTitle: (lane: string) => `${lane} lane`,
  open: "Read the conversation",
  recent: "Recent turns",
  recentHint: "Choose a turn to read it in its lane's conversation.",
  switchLane: "Lane",
  budgetLeft: "Budget left",
  budgetAfterTurn: "Budget after turn",
  researchBudgetAfterTurn: "Research budget after turn",
  evidenceCutoff: "Evidence cutoff",
  book: (session: string) => `Book ${session}`,
  campaign: (id: number) => `Campaign #${id}`,
  review: (session: string) => `Review of ${session}`,
  budgetCalls: (left: string, cap: string) => `${left} of ${cap} calls`,
  budgetCost: (left: string, cap: string) => `${left} of ${cap} cost`,
  asked: "Asked",
  host: "Host",
  summary: (turns: number, failed: number, cost: string, typical: string) =>
    `${turns} turns · ${failed} failed · ${cost} · typically ${typical}`,
  briefRaw: "Raw JSON",
  briefStructured: "Readable view",
};

/** An identifier, date or alias exactly as recorded; missing reads "Not reported". */
export const reported = (value: unknown) =>
  value === null || value === undefined || value === ""
    ? STATE_TEXT.notReported
    : String(value);

/** The Research page. */
export const RESEARCH = {
  turns: "Research turns",
  turnsHint: "Choose a turn to read it in the research conversation.",
  noTurns: "No research turns yet.",
  record: "Idea lineage",
  recordHint:
    "Trace one idea from its hypothesis to the status its evidence earned.",
  recordUnavailable: "The research record is not available yet.",
  noIdeas: "No ideas recorded yet.",
  falsifier: "Wrong if",
  experiments: "Experiments",
  findings: "Findings",
  nextTest: "Next test",
  lineageUnavailable: "The lineage is not available yet.",
  qualifying: "Qualifying",
  qualifyingHint:
    "A graded backtest. It spends a trial and can keep or reject the idea.",
  diagnostic: "Diagnostic",
  diagnosticHint:
    "A comparison over the tape the book already traded. It grades nothing, spends no held-out date and registers nothing.",
  version: "Version",
  attempts: "Attempts",
  attempt: (no: number) => `Attempt ${no}`,
  frozen: "Frozen tape",
  evaluator: "Evaluator",
  review: "Review",
  selection: "Selection",
  incumbent: "Incumbent",
  nothingYet: "Nothing yet",
  campaign: "Campaign",
  arenas: "Research arenas",
  partition: "Partition",
  looks: "Validate looks",
  lifetimeTrials: "Lifetime trials",
  forwardCount: "Forward",
  eligibleCount: "Eligible",
  demotedCount: "Demoted",
  quota: "Tonight",
  replans: "Replans",
  trials: "Trials",
  trial: "Trial",
  holdout: "Holdout",
  holdoutWindow: (from: string, to: string) => `${from} to ${to}`,
  holdoutSealed:
    "These dates are sealed: research and comparisons cannot read them.",
  comparisons: "Diagnostic comparisons",
  promotions: "Arena promotions",
  noPromotions: "No arena promotions yet.",
  comparisonsHint:
    "How the strategies the book could run today compare on tape it already traded. Metadata only.",
  noComparisons: "No comparisons yet.",
  workspace: "Workspace",
  workspaceHint:
    "Notes, strategy documents and records the research lane keeps. Read only.",
  workspaceUnavailable: "The research workspace does not exist yet.",
  top: "Workspace",
  emptyFolder: "This folder is empty.",
  chooseFile: "Choose a file to read it.",
  notText: "This file is not text, so it is not shown.",
  cutShort: "Only the first part of this file is shown.",
  folderCut: "Only the first 500 entries are listed.",
  openLane: "Open research lane ↗",
  arenaBoard: "Five-arena board",
  arenaBoardHint: "Select an arena to inspect its Explore results, candidates and families.",
  workingOn: "Working on",
  bestExplore: "Best Explore",
  exploreProgress: "Explore",
  validateCol: "Validate",
  forwardCol: "Forward",
  idle: "Idle",
  lastScore: "Latest Explore result",
  openIdeaFile: "Open idea file",
  trajectoryTitle: "Explore Sharpe trajectory",
  trajectoryEmpty: "No scored Explore attempts on this partition yet.",
  trajectoryHint: "Running best passing Explore Sharpe with scored attempts.",
  ideaQueue: "Past ideas",
  candidatesTab: "Candidates",
  familiesTab: "Families",
  activityTab: "Activity",
  candidateCol: "Candidate",
  sharpeCol: "Sharpe",
  netPnlCol: "Net P&L",
  drawdownCol: "Drawdown",
  tradesCol: "Trades",
  exploreStatusCol: "Explore",
  validateStatusCol: "Validate",
  promotionCol: "Promotion",
  familyCol: "Family",
  scoredCol: "Scored",
  passedCol: "Passed",
  looksUsedCol: "Looks used",
  bestCandidateCol: "Best candidate",
  noCandidates: "No candidates evaluated on this partition yet.",
  noFamilies: "No clustered families on this partition yet.",
  noActivity: "No recent events for this arena.",
  looksRemaining: "Looks remaining",
  reservedCount: (n: number) => `${n} reserved`,
  exploreDates: "Explore window",
  validateDates: "Validate window",
  historicalChallenge: "Historical challenge",
  parentDelta: "vs parent",
  noParent: "Root candidate",
  admittedIdeas: "Admitted ideas",
  refusedIdeas: "Refused",
  planState: "Guidance",
  trajectories: "Arena trajectories",
  trajectoriesHint: "Best passing Explore Sharpe across partitions for each arena.",
  forwardBoard: "Forward tests & promotions",
  forwardSessions: "Forward sessions",
  confirmed: "Confirmed",
  nightBreakdown: "Night breakdown",
  selectNightHint: "Click any night bar to inspect its plan and per-arena breakdown.",
  explorePassed: "Passed",
  valQueued: "Val queued",
  valLooked: "Val looked",
  promotedForward: "Promoted",
  status: "Status",
  sourceFile: "Source",
  note: "Note",
  maxVariants: (n: number) => `up to ${n} variants`,
  parentLabel: (id: number) => `parent #${id}`,
  moveLabels: {
    new_family: "New family",
    mutate_parent: "Mutate parent",
    repair_failure: "Repair failure",
    revalidate: "Revalidate",
  } as Record<string, string>,
  ideaStatusLabels: {
    open: "Open",
    testing: "Testing",
    promising: "Promising",
    exhausted: "Exhausted",
    blocked: "Blocked",
  } as Record<string, string>,
  eventLabels: {
    explore_scored: "Explore scored",
    validation_queued: "Validation queued",
    validation_looked: "Validation looked",
    promoted_forward: "Promoted to forward",
    promotion_refused: "Promotion refused",
    partition_rolled: "Partition rolled",
    library_registered: "Registered in library",
    library_registration_failed: "Library registration failed",
    forward_transition: "Forward transition",
  } as Record<string, string>,
  journal: "Trigger journal",
  journalHint: "Why each lane woke up, newest first.",
  noTriggers: "No triggers recorded.",
  event: "Event",
  lane: "Lane",
  why: "Why",
  time: "Time",
};

/** How the lineage's own codes read in plain words. */
export const LINEAGE_LABELS: Record<string, string> = {
  bars: "Archive bars",
  quote_replay: "Quote tape replay",
  reserved: "Reserved",
  running: "Running",
  succeeded: "Succeeded",
  preempted: "Paused",
  active: "Active",
  exhausted: "Exhausted",
  closed: "Closed",
  unopened: "Not opened",
  opened: "Opened",
  retired: "Retired",
  pending: "Pending",
  completed: "Completed",
  refused: "Refused",
  queued: "Queued",
  finished: "Finished",
  forward: "Forward",
  eligible: "Eligible",
  probation: "Probation",
  demoted: "Demoted",
  abandoned: "Abandoned",
  incumbent_best: "The incumbent stayed ahead",
  challenger_ahead: "A challenger came out ahead",
  comparison_incomplete: "The comparison did not finish",
  comparison_pending: "The comparison is still running",
  trend: "trend",
  range: "range",
  unknown: "unknown",
};

export const RISK_MODE_LABELS: Record<RiskMode, string> = {
  active: "Active",
  reducing: "Reducing only",
  halted: "Halted",
};

export const RISK_COVERAGE_LABELS: Record<RiskCoverage, string> = {
  complete: "Complete marks",
  degraded: "Old marks held",
};

export function riskReasonLabel(
  reason: RiskReason | null | undefined,
): string {
  if (!reason) return STATE_TEXT.notReported;
  if (reason === "daily_loss") return "Daily loss limit reached";
  if (reason === "drawdown") return "Drawdown limit reached";
  return plain(String(reason));
}

/** The sleeve a latch pauses, or null for a book-wide latch. */
export const latchSleeve = (latch: RiskLatch): string | null =>
  typeof latch.scope === "object" ? latch.scope.sleeve : null;

/** One latch in the owner's words: what tripped, and where. */
export function riskLatchLabel(latch: RiskLatch | null | undefined): string {
  if (!latch) return STATE_TEXT.notReported;
  const sleeve = latchSleeve(latch);
  const reason = riskReasonLabel(latch.reason);
  return sleeve
    ? `${sleeveLabel(sleeve)}: ${reason.charAt(0).toLowerCase()}${reason.slice(1)}`
    : reason;
}

export const RISK_TEXT = {
  title: "Paper risk",
  mode: "Risk mode",
  coverage: "Mark coverage",
  dailyLoss: "Session loss",
  drawdown: "Drawdown",
  highWater: "Risk high-water mark",
  baseline: "Session baseline",
  latch: "Active latch",
  latchDetail: (loss: string, limit: string) =>
    `${loss} loss vs ${limit} limit`,
  noneLatch: "No limit breached",
  degradedNote:
    "At least one holding's price is older than the quote limit. Loss and drawdown use its last price; new buys count it at the lower of that price and its entry price.",
  disabled: "No risk policy attached for this run.",
};

export const desks={options:"Options",cash_intraday:"Intraday cash",cash_swing:"Swing"};
export const stages={candidate:"Trying out",eligible:"Qualified",running:"Running on paper",demoted:"Demoted",retired:"Retired"};
export const progressText={
plan:"Night plan", written:"Written", failed:"Failed", unavailable:"Model unavailable",jobs:"Lane jobs",night:"Research last night",history:"Backtests over 14 nights",board:"Qualification",near:"Closest to qualifying",pin:"Owner pin",disabled:"Disabled",version:"Version",clean:"Clean sessions",last:"Last result",waiting:"Days waiting",test:"Backtest",passed:"Passed",empty:"No results yet",error:"Could not load results",loading:"Loading…",all:"All sleeves",any:"All stages",sessions:"Sessions",next:"Next",prev:"Previous",details:"Session details",missing:"Not scored",notYet:"Not on the scoreboard yet",breach:"Broke a rule",unknown:"Inconclusive",registered:"Registered",holdout:"Passed holdout",turns:"Model turns",verdicts:"Verdicts",block:"First blocker",trades:"Trades",drawdown:"Drawdown",actions:"Actions",refusals:"Refusals",failures:"Failures",net:"After fees",tags:"Market conditions",sleeve:"Sleeve",
kinds:{bars:"Bars",minute:"Minute",quote_replay:"Quote replay",option:"Options"},states:{queued:"Queued",running:"Running",failed:"Failed",expired:"Expired"}
}
export const moneyText={tabs:{money:"Money",execution:"Execution",history:"History"},today:"Today after fees",five:"Five sessions",since:"Since start",rate:"Win rate",avgWin:"Average win",avgLoss:"Average loss",fees:"Fees",drawdown:"Deepest fall from a peak",trades:"Completed trades",room:"Loss room left",open:"Open positions",returns:"Return on allocated capital",curve:"Sleeve equity",limit:"Daily loss limit",stop:"Stop",capital:"Capital",windows:"Options windows",holdings:"Holdings",timeline:"Desk decisions",fills:"Today’s fills",history:"Daily results",needs:"Needs you",exit:"Protective exit",noLimit:"No daily limit",stand:"Stand down",plan:"Opening rebalance",pending:"Pending",filled:"Filled",abandoned:"Abandoned",grade:"Advantage",noTrades:"No fills today",clear:"No active latches",active:"Entries paused",days:["Sun","Mon","Tue","Wed","Thu","Fri","Sat"],fallback:"Fallback",waiting:"Awaiting grade",slotWindow:(from:string,until:string,flat:string)=>from+"–"+until+" · Close by "+flat,healthNotices:(n:number)=>n===1?"1 system notice on Health ↗":`${n} system notices on Health ↗`}
export const wallText={nifty:"Nifty 50",ranges:{day:"1D",week:"5D",month:"1M",year:"1Y",entry:"Since entry"},range:"Time range",relative:"% vs Nifty",price:"Price",watch:"Watchlist",search:"Add symbol to watchlist",remove:"Remove",add:"Add",indices:"Indices",portfolio:"Holdings",movers:"Scanner movers",entry:"Options entry",exit:"Options exit",buyFill:"Buy fill",sellFill:"Sell fill",open:"Open",high:"High",low:"Low",close:"Close",last:"Last",change:"Session",span:"Range",bars:"Bars",focus:"Focus",focused:"Focused",inspect:"Contract",watchAdd:"Watch",watching:"Watching",target:"Target",stop:"Stop",entryLine:"Entry",limited:"Showing the available part of this range",noEntry:"No open position",noStorage:"Watchlist changes will last for this visit",bar:"Prices",unknown:"Unnamed instrument",emptyWatch:"Pin symbols from search or Instruments to track them side by side."}

export function versionName(id:string){
 if (/^[a-f0-9]{32,}$/i.test(id)) return `Strategy ${shortId(id).text}`
 return plain(id.replace(/^fallback:/,""),REFERENCE_STRATEGY_LABELS)
}
