import { test } from "node:test";
import assert from "node:assert/strict";
import type {
  AgentTurn,
  Fill,
  MetaResponse,
  PlansResponse,
  SummaryResponse,
} from "./types";
import {
  conditionOf,
  equityStats,
  instrumentLabel,
  journalCoverage,
  laneStats,
  modeOf,
  orderTracks,
  stalledController,
} from "./model";
import type { Mode } from "./model";

const paper: Mode = { kind: "paper" };
test("modeOf is paper only when every source says paper, live only when every source says live", () => {
  const paperMeta: MetaResponse = { mode: "paper", paper_only: true };
  assert.deepEqual(modeOf(paperMeta, null), { kind: "paper" });
  assert.deepEqual(modeOf(paperMeta, { mode: "paper" }), { kind: "paper" });
  assert.deepEqual(
    modeOf(
      {
        mode: "live",
        live_enabled: true,
        broker: { orders: "kotak" },
        account: "acct-1",
      },
      { mode: "live", live_enabled: true },
    ),
    { kind: "live", orderBroker: "kotak", account: "acct-1" },
  );
});
test("modeOf is unknown when evidence is missing or contradictory, never paper by default", () => {
  assert.deepEqual(modeOf(null, null), { kind: "unknown" });
  assert.deepEqual(modeOf({}, {}), { kind: "unknown" });
  // meta and summary disagree
  const live: SummaryResponse = { mode: "live", live_enabled: true };
  assert.deepEqual(modeOf({ mode: "paper", paper_only: true }, live), {
    kind: "unknown",
  });
  // one source contradicts itself
  assert.deepEqual(modeOf({ mode: "paper", live_enabled: true }, null), {
    kind: "unknown",
  });
  assert.deepEqual(modeOf({ mode: "live", paper_only: true }, null), {
    kind: "unknown",
  });
});

test("instrumentLabel builds derivative labels only from recorded parts", () => {
  assert.deepEqual(
    instrumentLabel({
      symbol: "NIFTY 24500 CE NOV",
      kind: "call",
      underlying_symbol: "NIFTY",
      expiry: "2026-11-25",
      strike: "24500.00",
    }),
    {
      primary: "NIFTY 25NOV 24500 CE",
      kind: "call",
      expiry: "25NOV",
      strike: "24500",
    },
  );
  assert.equal(
    instrumentLabel({
      kind: "future",
      underlying_symbol: "NIFTY",
      expiry_ms: Date.parse("2026-11-25T15:30:00+05:30"),
    }).primary,
    "NIFTY 25NOV FUT",
  );
  // a missing strike stays out; nothing is guessed
  assert.equal(
    instrumentLabel({
      kind: "put",
      underlying_symbol: "BANKNIFTY",
      expiry: "2026-12-30",
    }).primary,
    "BANKNIFTY 30DEC PE",
  );
  // no recorded underlying: the recorded symbol is the label
  assert.deepEqual(
    instrumentLabel({ symbol: "RELIANCE", key: "NSE_EQ|X", kind: "cash" }),
    { primary: "RELIANCE", kind: "cash" },
  );
  assert.equal(
    instrumentLabel({
      kind: "future",
      symbol: "NIFTY FUT",
      expiry: "2026-11-25",
    }).primary,
    "NIFTY FUT",
  );
  assert.equal(
    instrumentLabel({ key: "K|1", kind: "mystery" }).kind,
    "unknown",
  );
  assert.equal(instrumentLabel(null).primary, "Unknown instrument");
});

const plans = (
  actions: PlansResponse["actions"],
  execution: PlansResponse["execution"] = [],
): PlansResponse => ({
  planner: { decision_id: "d1" },
  actions,
  execution,
});
const fill = (over: Partial<Fill> = {}): Fill => ({
  instrument: { key: "A|1" },
  buy: true,
  at: 5000,
  decision_id: "d1",
  ...over,
});
test("orderTracks marks filled only from a fill record and simulates submit/ack in paper", () => {
  const tracks = orderTracks(
    plans(
      [
        {
          index: 0,
          reason: "accepted",
          action: { instrument_key: "A|1", side: "buy" },
        },
        {
          index: 1,
          reason: "accepted",
          action: { instrument_key: "B|2", side: "sell" },
        },
        {
          index: 2,
          reason: "tick_invalid",
          action: { instrument_key: "C|3", side: "buy" },
        },
      ],
      [
        {
          decision_id: "d1",
          index: 1,
          verdict: "execution_gate_rejected",
          reason: "stale_quote",
        },
      ],
    ),
    [fill()],
    paper,
  );
  const by = (key: string) => tracks.find((t) => t.instrument === key)!;
  assert.deepEqual(by("A|1").stages, {
    intent: "done",
    validated: "done",
    submitted: "simulated",
    acknowledged: "simulated",
    filled: "done",
  });
  // accepted and executed without a fill: never filled, never submitted
  assert.deepEqual(by("B|2").stages, {
    intent: "done",
    validated: "done",
    submitted: "absent",
    acknowledged: "absent",
    filled: "pending",
  });
  assert.equal(by("B|2").outcome, "refused: the quote was too old");
  // a rejected validation ends the track
  assert.deepEqual(by("C|3").stages, {
    intent: "done",
    validated: "failed",
    submitted: "absent",
    acknowledged: "absent",
    filled: "absent",
  });
  assert.match(by("C|3").outcome, /rejected · tick invalid/);
});
test("orderTracks keeps fills no plan explains, newest first, and never invents a time", () => {
  const tracks = orderTracks(
    plans([
      {
        index: 0,
        reason: "accepted",
        action: { instrument_key: "A|1", side: "buy" },
      },
    ]),
    [
      fill({ instrument: { key: "Z|9" }, decision_id: "old", at: 1000 }),
      fill({
        instrument: { key: "Y|8" },
        decision_id: "old2",
        at: 3000,
        buy: false,
      }),
    ],
    paper,
  );
  // the unfilled current action has no time and leads
  assert.deepEqual(
    tracks.map((t) => [t.instrument, t.at_ms]),
    [
      ["A|1", null],
      ["Y|8", 3000],
      ["Z|9", 1000],
    ],
  );
  assert.equal(tracks[1].side, "sell");
  assert.equal(tracks[1].stages.filled, "done");
  assert.equal(orderTracks(null, null, paper).length, 0);
});
test("in live mode submit/ack are never simulated and wait for real records", () => {
  const live: Mode = { kind: "live", orderBroker: "b", account: "a" };
  const [open] = orderTracks(
    plans([
      {
        index: 0,
        reason: "accepted",
        action: { instrument_key: "A|1", side: "buy" },
      },
    ]),
    [],
    live,
  );
  assert.equal(open.stages.submitted, "pending");
  assert.equal(open.stages.acknowledged, "pending");
  assert.equal(open.stages.filled, "pending");
  const [filled] = orderTracks(
    plans([
      {
        index: 0,
        reason: "accepted",
        action: { instrument_key: "A|1", side: "buy" },
      },
    ]),
    [fill()],
    live,
  );
  assert.equal(filled.stages.submitted, "done");
  assert.equal(filled.stages.filled, "done");
});

const turn = (lane: string, over: Partial<AgentTurn> = {}): AgentTurn => ({
  turn_id: `${lane}-${over.at_ms ?? 0}`,
  lane,
  at_ms: 1,
  status: "ok",
  elapsed_ms: 1000,
  usage: { input: 10, output: 5, cache_read: 2, cost_usd: 0.5, calls: 1 },
  ...over,
});
test("laneStats orders lanes, counts failures and fallbacks, and takes totals from the API", () => {
  const stats = laneStats(
    [
      turn("review", { at_ms: 9 }),
      turn("fno", { at_ms: 1, elapsed_ms: 100 }),
      turn("fno", { at_ms: 2, elapsed_ms: 300, status: "failed" }),
      turn("fno", {
        at_ms: 3,
        elapsed_ms: 200,
        fallback: { reason: "timeout" },
      }),
      turn("fno", { at_ms: 4, elapsed_ms: 900, error: "boom" }),
      turn("custom", { at_ms: 5 }),
    ],
    {
      lanes: {
        fno: {
          input: 1000,
          output: 500,
          cache_read: 7,
          cost_usd: 2.25,
          calls: 8,
        },
      },
    },
  );
  assert.deepEqual(
    stats.map((s) => s.lane),
    ["desk", "review", "research", "custom", "fno"],
  );
  // A lane only an older journal names keeps its turns, after the three lanes.
  const fno = stats[4];
  assert.equal(fno.turns, 4);
  assert.equal(fno.failed, 2);
  assert.equal(fno.fallbacks, 1);
  assert.equal(fno.p50_ms, 200);
  assert.equal(fno.p95_ms, 900);
  // API totals win over the loaded page
  assert.equal(fno.cost_usd, 2.25);
  assert.equal(fno.input, 1000);
  assert.equal(fno.usage_basis, "api");
  assert.equal(fno.last?.at_ms, 4);
  // no API row: sum what was loaded and say so
  assert.equal(stats[1].cost_usd, 0.5);
  assert.equal(stats[1].usage_basis, "loaded");

  // Astra night-planner turns are excluded from Research lane fallback usage sums.
  const researchOnly = laneStats(
    [
      turn("research", {
        at_ms: 10,
        trigger: { kind: "autoresearch", step: "plan" },
        usage: { input: 500, output: 100, cost_usd: 3.5, calls: 2 },
      }),
      turn("research", {
        at_ms: 11,
        trigger: { kind: "autoresearch", step: "goal" },
        usage: { input: 20, output: 10, cost_usd: 0.25, calls: 1 },
      }),
    ],
    null,
  );
  const research = researchOnly.find((s) => s.lane === "research")!;
  assert.equal(research.turns, 2);
  assert.equal(research.cost_usd, 0.25);
  assert.equal(research.input, 20);
  assert.equal(research.output, 10);
});
test("laneStats keeps unknown usage unknown instead of zero", () => {
  const [equity, review] = laneStats(
    [turn("desk", { usage: null, elapsed_ms: undefined })],
    null,
  );
  assert.equal(equity.cost_usd, null);
  assert.equal(equity.p50_ms, null);
  assert.equal(equity.usage_basis, null);
  assert.equal(review.turns, 0);
  assert.equal(review.last, undefined);
});
test("equityStats reads drawdown and day net only from recorded checkpoints", () => {
  const pts = [100, 110, 99, 105].map((value, i) => ({ at: i * 1000, value }));
  const stats = equityStats(pts);
  assert.equal(stats.dayNet, 5);
  assert.equal(stats.maxDrawdownPct, -10);
  assert.equal(stats.troughAt, 2000);
  // one checkpoint is not a day
  assert.equal(equityStats([{ at: 1, value: 5 }]).dayNet, null);
  assert.equal(equityStats([{ at: 1, value: 5 }]).maxDrawdownPct, null);
  // carried and gap points are not observations
  assert.equal(
    equityStats([
      { at: 1, value: 100 },
      { at: 2, value: 50, carried: true },
      { at: 3, value: null, gap: true },
      { at: 4, value: 102 },
    ]).maxDrawdownPct,
    0,
  );
  // neither is a live point between checkpoints
  const live = { at: 4000, value: 50, source: "price_batch" };
  assert.deepEqual(equityStats([...pts, live]), stats);
});
test("a truncated journal is reported as newest N with the rest not loaded, never as a total", () => {
  const rows = [turn("desk"), turn("desk")];
  assert.equal(journalCoverage({ turns: rows, total: 2 }).label, null);
  const cut = journalCoverage({
    turns: rows,
    total: 500,
    truncated: true,
    rows_not_loaded: { turns: 498, triggers: 0 },
  });
  assert.equal(cut.label, "showing newest 2; 498 older not loaded");
  assert.equal(
    journalCoverage({ turns: rows, truncated: true }).label,
    "showing newest 2; older turns not loaded",
  );
});

test("workspace condition: a halted book outranks research mode, which outranks missing sources", () => {
  const missing = [
    {
      source: "portfolio",
      state: "unavailable" as const,
      reason: "portfolio_not_reported",
    },
  ];
  const at = (
    summary: SummaryResponse | null,
    stalled: { lastUpdateMs: number | null } | null = null,
  ) =>
    conditionOf({
      summary,
      issues: missing,
      snapshotState: "unavailable",
      stalled,
    }).kind;
  // A stalled controller outranks everything the last summary said.
  assert.equal(at({ state: { halted: true } }, { lastUpdateMs: 1 }), "stalled");
  // Only the server's verdict decides; a skewed browser clock never does.
  const liveness = { status: "healthy", max_age_ms: 62_000 };
  assert.equal(stalledController({ as_of_ms: 1_000 }, liveness), null);
  assert.deepEqual(
    stalledController({ as_of_ms: 1_000 }, { status: "stale" }),
    { lastUpdateMs: 1_000 },
  );
  assert.deepEqual(
    stalledController(
      { as_of_ms: 1_000 },
      { status: "stale", last_completed_at_ms: 900 },
    ),
    { lastUpdateMs: 900 },
  );
  assert.equal(stalledController({ as_of_ms: 1_000 }, null), null);
  assert.equal(at({ status: "starting" }), "starting");
  assert.equal(
    at({ status: "research_only", state: { halted: true } }),
    "halted",
  );
  assert.equal(at({ status: "research_only" }), "research");
  assert.equal(at({ state: { closed: true } }), "closed");
  assert.equal(
    at({
      risk: {
        enabled: true,
        mode: "reducing",
        latches: [
          {
            scope: "book",
            reason: "daily_loss",
            at_ms: 1000,
            loss: "1300",
            limit: "1200",
          },
        ],
      },
    }),
    "reducing",
  );
  assert.equal(
    at({
      state: { closed: true },
      risk: { enabled: true, mode: "reducing", latches: [] },
    }),
    "closed",
  );
  assert.equal(
    at({
      state: { stopped: false, halted: false },
      risk: { enabled: true, mode: "halted", latches: [] },
    }),
    "halted",
  );
  assert.equal(at({ status: "running" }), "degraded");
  assert.equal(
    conditionOf({
      summary: { status: "running" },
      issues: [],
      snapshotState: "ready",
      stalled: null,
    }).kind,
    "nominal",
  );
});
