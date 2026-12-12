import assert from "node:assert/strict";
import test from "node:test";
import {
  RISK_COVERAGE_LABELS,
  RISK_MODE_LABELS,
  SLEEVE_TEXT,
  TOOL_LABELS,
  TRIGGER_LABELS,
  TURN_ERROR_LABELS,
  deskLabel,
  hostDecision,
  instrumentName,
  plain,
  prospectTitle,
  requestedAction,
  requestedText,
  riskLatchLabel,
  riskReasonLabel,
  sleeveLabel,
  shortId,
  spoken,
  strategyOutcome,
  triggerSummary,
  turnEvidenceDetail,
  turnOutcome,
  writerLabel,
} from "./labels";
import { refusalLabels } from "./data";
import { triggerWhy } from "./pages/research/Research";

test("labels humanize codes, shorten ids and drop instrument segment prefixes", () => {
  assert.equal(plain("paper_only"), "Paper only");
  assert.equal(plain("turn_timeout", TURN_ERROR_LABELS), "Timed out");
  assert.equal(plain("web_fetch", TOOL_LABELS), "Read page");
  assert.equal(plain("turn_timeout"), "Turn timeout");
  assert.equal(plain("PARTIAL"), "Partial");
  assert.equal(plain("opening-range-breakout"), "Opening range breakout");
  assert.equal(spoken("Stance take_profit; hold"), "Stance take profit; hold");
  assert.equal(plain(null), "Not reported");
  assert.equal(plain(""), "Not reported");
  assert.equal(
    turnOutcome({
      turn_id: "t",
      lane: "fno",
      plan: { status: "validated", actions: 0 },
    }),
    "No trade",
  );

  const prospect = {
    rank: 1,
    instrument_key: "NSE_FO|58743",
    idea: "buy_call",
    strike: "26000",
    expiry: "2026-10-20",
    lot_size: 65,
    evidence: "premium +20%",
    why: "momentum",
  };
  assert.equal(
    turnOutcome({
      turn_id: "g",
      lane: "gate",
      verdict: {
        escalate: true,
        reason: "ATM call jumped",
        prospects: [prospect],
      },
    }),
    "Escalated · 1 prospect · ATM call jumped",
  );
  assert.equal(
    prospectTitle(
      prospect,
      new Map([
        ["NSE_FO|58743", { key: "NSE_FO|58743", symbol: "NIFTY 26000 CE" }],
      ]),
    ),
    "NIFTY 26000 CE · Buy call · strike 26000 · expiry 2026-10-20 · lot 65",
  );
  assert.equal(plain("premium_move", TRIGGER_LABELS), "option premium moved");

  const hash = "a".repeat(64);
  assert.deepEqual(shortId(hash), { text: "aaaaaaaa", title: hash });
  assert.deepEqual(shortId("scan-1"), { text: "scan-1" });
  assert.deepEqual(shortId(null), { text: "Not reported" });
  assert.equal(instrumentName("NSE_EQ|INE397D01024"), "INE397D01024");
  assert.equal(instrumentName("RELIANCE"), "RELIANCE");
  const index = new Map([
    ["NSE_EQ|INE002A01018", { key: "NSE_EQ|INE002A01018", symbol: "RELIANCE" }],
  ]);
  assert.equal(instrumentName("NSE_EQ|INE002A01018", index), "RELIANCE");
  assert.equal(instrumentName(null), "Unknown instrument");

  assert.equal(triggerSummary("scheduled", "scheduled"), "Scheduled");
  assert.equal(
    triggerSummary("entry_candidate", "entered_top_k"),
    "New pick · entered the top picks",
  );
  assert.equal(triggerSummary(null, null), null);
  assert.equal(
    triggerWhy({
      event: "fired",
      triggers: [{ kind: "scheduled", reason: "scheduled" }],
      count: 3,
    }),
    "Scheduled, +2",
  );
  assert.equal(
    triggerWhy({
      event: "fired",
      triggers: [{ kind: null, reason: null }],
      reason: "lane_request",
    }),
    "a lane asked research",
  );

  assert.equal(RISK_MODE_LABELS.reducing, "Reducing only");
  assert.equal(RISK_COVERAGE_LABELS.degraded, "Old marks held");
  assert.equal(riskReasonLabel("daily_loss"), "Daily loss limit reached");
  const latch = {
    reason: "daily_loss" as const,
    at_ms: 1,
    loss: "1",
    limit: "1",
  };
  assert.equal(
    riskLatchLabel({ ...latch, scope: { sleeve: "options" } }),
    "Nifty options: daily loss limit reached",
  );
  assert.equal(
    riskLatchLabel({ ...latch, scope: "book" }),
    "Daily loss limit reached",
  );
  assert.equal(sleeveLabel("cash_intraday"), "Intraday stocks");
  assert.equal(sleeveLabel("cash_swing"), "Swing stocks");
  assert.equal(
    refusalLabels.risk_order_notional,
    "the order exceeds the per-order limit",
  );
  assert.equal(
    plain("risk_reducing"),
    "Risk latch active; new entries wait while protective exits run",
  );
  // A buy the daily loss limit has no room left for, and a sleeve set to
  // risk more on one trade than its daily loss limit.
  assert.equal(
    strategyOutcome("sleeve_loss_room_insufficient"),
    "Refused: not enough of today's loss limit is left for one lot",
  );
  assert.equal(
    plain("sleeve_trade_risk_above_loss_limit"),
    "One trade is set to risk more than the sleeve's daily loss limit; each buy is held to what the limit has left",
  );
});

test("a sleeve writer reads in plain language and unknown states stay honest", () => {
  assert.equal(
    writerLabel({
      kind: "strategy_run",
      id: "a".repeat(64),
      basis: "accepted",
    }),
    "Strategy runner, accepted version aaaaaaaa",
  );
  assert.equal(
    writerLabel({
      kind: "strategy_run",
      id: "fallback:opening_range_breakout",
      basis: "fallback",
      version: "opening_range_breakout",
    }),
    "Strategy runner, configured fallback Opening range breakout",
  );
  assert.equal(
    writerLabel({ kind: "model_plan", id: "plan-7f21" }),
    "Model plan plan-7f2",
  );
  assert.equal(writerLabel(null), SLEEVE_TEXT.noWriter);
  assert.equal(
    SLEEVE_TEXT.inherited(1),
    "1 lot was opened by an earlier version",
  );
  assert.equal(
    SLEEVE_TEXT.inherited(2),
    "2 lots were opened by an earlier version",
  );
  assert.equal(
    SLEEVE_TEXT.stale(1),
    "1 mark is older than the executable bound",
  );
  assert.equal(SLEEVE_TEXT.markAge("1.2 s"), "oldest 1.2 s old");
  assert.equal(
    plain("strategy_execution_active"),
    "Strategy execution is active",
  );
  assert.equal(
    plain("strategy_execution_off"),
    "Strategy execution is off; no new entries open",
  );
  assert.equal(
    plain("no_strategy_run_here"),
    "No strategy runner is configured for this sleeve",
  );
  assert.equal(
    plain("plan_has_no_action_here"),
    "The current plan names nothing in this sleeve",
  );
  assert.equal(
    plain("no_swing_plan_today"),
    "No swing plan for today, so no new swing entries open",
  );
  assert.equal(
    plain("swing_protective_exits"),
    "No swing version may run today, so the held swing shares are sold at the open",
  );
});

test("lane turns show the request beside the host's recorded decision", () => {
  // The plan the model asked for, action by action.
  assert.equal(
    requestedAction({
      side: "buy",
      instrument_key: "NSE_FO|58743",
      units: 2,
      max_price: "12.00",
    }),
    "Buy 2 of 58743",
  );
  assert.equal(
    requestedAction({ side: "revise_exit", instrument_key: "NSE_FO|58743" }),
    "Revise the exit of 58743",
  );
  const plan = {
    turn_id: "t",
    lane: "fno",
    plan: {
      status: "validated",
      actions: 2,
      requested: [
        { side: "buy", instrument_key: "NSE_FO|58743", units: 2 },
        { side: "buy", instrument_key: "NSE_FO|58744" },
      ],
      verdicts: [
        {
          index: 0,
          ok: true,
          reason: "accepted",
          units: 2,
          instrument_key: "NSE_FO|58743",
          side: "buy",
        },
        {
          index: 1,
          ok: false,
          reason: "sleeve_cash_insufficient",
          units: 0,
          instrument_key: null,
          side: "buy",
        },
      ],
    },
  };
  assert.equal(requestedText(plan), "Buy 2 of 58743; Buy 58744");
  // The paper desk's decision for the plan.
  assert.equal(
    hostDecision({
      ...plan,
      paper: { status: "committed_for_paper_execution" },
    }),
    "Paper desk: Queued for paper execution",
  );
  assert.equal(
    hostDecision({
      ...plan,
      paper: { status: "agent_paper_portfolio_changed" },
    }),
    "Paper desk: Refused: the portfolio changed",
  );
  // A validated request whose outcome the journal does not hold is reported
  // as missing, never treated as applied.
  assert.equal(hostDecision(plan), "Paper desk: Not reported");
  assert.equal(
    turnEvidenceDetail(plan),
    "Accepted 58743: 2 units\nRefused: sleeve_cash_insufficient",
  );
  // The gate keeps its verdict as its outcome; no host line is invented.
  assert.equal(
    hostDecision({
      turn_id: "g",
      lane: "gate",
      verdict: { escalate: false, reason: "depth" },
    }),
    null,
  );
  // The desk lane's recorded choice.
  assert.equal(
    hostDecision({
      turn_id: "e",
      lane: "desk",
      selection: {
        status: "applied",
        strategy_id: "vwap_trend",
        previous: "mean_reversion",
        active: "vwap_trend",
      },
    }),
    "Applied vwap_trend",
  );
  assert.equal(
    hostDecision({
      turn_id: "e",
      lane: "desk",
      selection: {
        status: "applied",
        strategy_id: "challenger",
        active: "pinned",
      },
    }),
    "Kept pinned",
  );
  assert.equal(
    hostDecision({
      turn_id: "e",
      lane: "desk",
      selection: {
        status: "discarded",
        strategy_id: "vwap_reclaim",
        previous: "vwap_trend",
        reason: "turn_not_ok",
      },
    }),
    "Discarded vwap_reclaim — turn_not_ok",
  );
  // An equity request with no recorded selection reports nothing was asked.
  assert.equal(requestedText({ turn_id: "e", lane: "desk" }), null);
});

test("desk refusals read as sentences, not codes", () => {
  for (const refusal of [
    "desk_decision_policy_unavailable",
    "desk_decision_session_ended",
    "strategy_not_found",
  ]) {
    const text = deskLabel({
      sleeve: "options",
      choice: null,
      state: "refused",
      refusal,
    });
    assert.doesNotMatch(text, /_|Policy unavailable|Strategy not found/);
  }
  assert.equal(
    deskLabel({
      sleeve: "options",
      choice: null,
      state: "refused",
      refusal: "desk_decision_policy_unavailable",
    }),
    "Stand down · Refused · This sleeve has no strategy policy",
  );
});

import { desks, stages } from "./labels";
import { heat, colour } from "./pages/Progress";
test("qualification and chart keys use the desk vocabulary and theme", () => {
  assert.equal(stages.eligible, "Qualified");
  assert.equal(desks.cash_swing, "Swing");
  assert.equal(colour("options"), "var(--c-series-4)");
  assert.match(heat(-1, 3), /loss/);
  assert.match(heat(1, 3), /gain/);
});
