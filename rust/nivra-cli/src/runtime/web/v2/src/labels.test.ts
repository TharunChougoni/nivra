import assert from "node:assert/strict";
import test from "node:test";
import {
  RISK_COVERAGE_LABELS,
  RISK_MODE_LABELS,
  SLEEVE_TEXT,
  TOOL_LABELS,
  TRIGGER_LABELS,
  TURN_ERROR_LABELS,
  instrumentName,
  plain,
  prospectTitle,
  riskReasonLabel,
  shortId,
  spoken,
  triggerSummary,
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
  assert.equal(
    RISK_COVERAGE_LABELS.degraded,
    "Degraded (settled ledger)",
  );
  assert.equal(riskReasonLabel("daily_loss"), "Daily loss limit reached");
  assert.equal(
    riskReasonLabel({ sleeve_loss: "options" }),
    "Nifty options loss limit reached",
  );
  assert.equal(
    refusalLabels.risk_order_notional,
    "the order exceeds the per-order limit",
  );
  assert.equal(
    plain("risk_reducing"),
    "Risk latch active; new entries wait while protective exits run",
  );
});

test("a sleeve writer reads in plain language and unknown states stay honest", () => {
  assert.equal(
    writerLabel({ kind: "strategy_run", id: "a".repeat(64), basis: "accepted" }),
    "Strategy runner, accepted version aaaaaaaa",
  );
  assert.equal(
    writerLabel({
      kind: "strategy_run",
      id: "fallback:opening_range_breakout",
      basis: "fallback",
      version: "opening_range_breakout",
    }),
    "Strategy runner, configured fallback opening_range_breakout",
  );
  assert.equal(
    writerLabel({ kind: "model_plan", id: "plan-7f21" }),
    "Model plan plan-7f2",
  );
  assert.equal(writerLabel(null), SLEEVE_TEXT.noWriter);
  assert.equal(SLEEVE_TEXT.inherited(1), "1 lot was opened by an earlier version");
  assert.equal(
    SLEEVE_TEXT.inherited(2),
    "2 lots were opened by an earlier version",
  );
  assert.equal(
    SLEEVE_TEXT.stale(1),
    "1 mark is older than the executable bound",
  );
  assert.equal(SLEEVE_TEXT.markAge("1.2 s"), "oldest 1.2 s old");
  assert.equal(plain("plan_has_no_action_here"), "The current plan names nothing in this sleeve");
});
