import { win } from "./testing/setup";
import { after, test } from "node:test";
import assert from "node:assert/strict";
import {
  act,
  fireEvent,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { go, mountWorkspace, unmountWorkspace } from "./testing/mount";

after(unmountWorkspace);

const text = () => win.document.body.textContent ?? "";
async function page(hash: string, heading: string) {
  await go(hash);
  await screen.findByRole("heading", { level: 1, name: heading });
}

test("every route shows its recorded data from the fixture day", async () => {
  await mountWorkspace();
  await screen.findByRole("heading", { level: 1, name: "Overview" });
  await waitFor(() => assert.match(text(), /₹24,9\d,\d{3}\.\d{2}/));
  assert.match(text(), /Intraday stocks/);
  assert.match(text(), /Opening range breakout with depth/);
  assert.match(text(), /The last market read failed/);
  assert.match(text(), /Paper risk/);
  assert.match(text(), /Complete marks/);

  await page("#/portfolio", "Portfolio & fills");
  await waitFor(() => assert.match(text(), /RELIANCE/));
  assert.match(text(), /Order lifecycle/);
  assert.match(text(), /Quote older than the freshness gate/);
  assert.match(text(), /Set by the paper config/);

  await page("#/scanner", "Scanner");
  await waitFor(() => assert.match(text(), /Fresh, thin liquidity/));
  assert.match(text(), /TCS/);

  await page("#/sessions", "Sessions");
  await waitFor(() => assert.match(text(), /2026-11-20/));
  assert.match(text(), /Archived/);

  await page("#/instruments", "Instruments");
  await waitFor(() => assert.match(text(), /RELIANCE/));
  assert.match(text(), /NSE security file/);

  await page("#/health", "Health");
  await waitFor(() => assert.match(text(), /Controller ready/));
  assert.match(text(), /NSE\/CMTR\/71775/);
  assert.match(text(), /Today's result, explained/);
  assert.match(text(), /3 h 24 min/);

  await page("#/lanes", "Model lanes");
  await waitFor(() => assert.match(text(), /Why lanes woke up/));
  // Three lanes, in order; research also has its own page for the loop.
  assert.deepEqual(
    screen
      .getAllByRole("link", { name: /^Read the conversation: / })
      .map((link) => link.getAttribute("aria-label")),
    ["Desk", "Review", "Research"].map(
      (lane) => `Read the conversation: ${lane}`,
    ),
  );
});

test("research shows the 5-arena hillclimb, idea queue, candidates, workspace and progress", async () => {
  const arenasPatch = [
    {
      arena: "cash_swing",
      partition: {
        id: 1,
        version: 2,
        opened_ms: 1_732_000_000_000,
        explore: { from: "2020-01-01", to: "2025-12-31" },
        validate: [
          { from: "2026-01-01", to: "2026-06-30", historical_challenge: false },
        ],
        looks_used: 3,
        look_budget: 20,
        looks_reserved: 1,
      },
      lifetime_trials: 42,
      prior_effective: 11.5,
      explore: {
        scored: 8,
        passed: 3,
        rejected: 5,
        invalid: 0,
        failed: 0,
        pending: 1,
        best: {
          candidate_id: 12,
          sharpe: 1.65,
          net_pnl: "4200.00",
          max_drawdown_bps: 110,
          trades: 34,
          updated_ms: 1_732_074_000_000,
        },
        best_passing: {
          candidate_id: 12,
          sharpe: 1.65,
          net_pnl: "4200.00",
          max_drawdown_bps: 110,
          trades: 34,
          updated_ms: 1_732_074_000_000,
        },
        trajectory: [
          {
            evaluation_id: 1,
            candidate_id: 11,
            updated_ms: 1_732_070_000_000,
            sharpe: 1.1,
            passed: true,
            best_passing_sharpe: 1.1,
          },
          {
            evaluation_id: 2,
            candidate_id: 12,
            updated_ms: 1_732_074_000_000,
            sharpe: 1.65,
            passed: true,
            best_passing_sharpe: 1.65,
          },
        ],
      },
      candidates: [
        {
          id: 12,
          parent_id: 11,
          idea_id: 7,
          family: 11,
          family_hint: "vwap_trend",
          source_path: "strategies/vwap_trend/STRATEGY.md",
          frozen_ms: 1_732_073_000_000,
          explore: {
            state: "scored",
            created_ms: 1_732_073_000_000,
            updated_ms: 1_732_074_000_000,
            verdict: "pass",
            reason: "passed",
            score: {
              sharpe: 1.65,
              net_pnl: "4200.00",
              max_drawdown_bps: 110,
              trades: 34,
            },
          },
          validate: {
            state: "passed",
            passed: true,
            reason: "passed",
            at_ms: 1_732_074_500_000,
          },
          promotion: "forward",
        },
        {
          id: 11,
          parent_id: null,
          idea_id: 7,
          family: 11,
          family_hint: "vwap_trend",
          source_path: "strategies/vwap_trend/STRATEGY.md",
          frozen_ms: 1_732_069_000_000,
          explore: {
            state: "scored",
            created_ms: 1_732_069_000_000,
            updated_ms: 1_732_070_000_000,
            verdict: "pass",
            reason: "passed",
            score: {
              sharpe: 1.1,
              net_pnl: "2500.00",
              max_drawdown_bps: 150,
              trades: 28,
            },
          },
          validate: null,
          promotion: null,
        },
      ],
      families: [
        {
          family: 11,
          scored: 2,
          passed: 2,
          looks_used: 1,
          best_candidate_id: 12,
          best_sharpe: 1.65,
        },
      ],
      promotion_counts: {
        forward: 1,
        eligible: 0,
        probation: 0,
        demoted: 0,
        retired: 0,
      },
      ideas: [
        {
          id: 7,
          arena: "cash_swing",
          move: "mutate_parent",
          path: "strategies/vwap_trend/STRATEGY.md",
          family_hint: "vwap_trend",
          hypothesis: "Tighten pullback entry on strong volume",
          falsifier: "Fails if Sharpe drops below 1.2",
          parent_candidate: 11,
          max_variants: 3,
          status: "testing",
          note: "Testing variant 2",
          night: "2026-11-23",
          created_ms: 1_732_060_000_000,
          updated_ms: 1_732_070_000_000,
        },
      ],
    },
  ];
  await mountWorkspace({
    hash: "#/research",
    patch: {
      summary: (b) => ({
        ...b,
        research_loop: {
          ...(b.research_loop as object),
          night: { night: "2026-11-23", plan_state: "written", replans: 1 },
          plan_model: { provider: "openai-codex", id: "gpt-6.3-astra" },
          arenas: [
            {
              arena: "cash_swing",
              enabled: true,
              quota: 6,
              explore_spent: 2,
              forward: 1,
              eligible: 0,
              probation: 0,
              demoted: 0,
              retired: 0,
              forward_capacity: 6,
              min_forward_sessions: 20,
              partition: { version: 2, looks_used: 3, look_budget: 20 },
              trials: { n: 42 },
            },
          ],
        },
      }),
      research: (b) => ({
        ...b,
        arenas: arenasPatch,
        plan: {
          night: "2026-11-23",
          kind: "after_session",
          plan_state: "written",
          replans: 1,
          idea_ids: [7],
          refused: [{ arena: "options:open", reason: "arena_quota_spent" }],
        },
        memory: {
          ...(b.memory as object),
          events: [
            {
              id: 101,
              night: "2026-11-23",
              arena: "cash_swing",
              entity_kind: "candidate",
              entity_id: "12",
              event: "explore_scored",
              reason: "passed",
              at_ms: 1_732_074_000_000,
            },
          ],
        },
      }),
      "research/progress": () => ({
        v: 1,
        nights: [
          {
            night: "2026-11-23",
            kind: "after_session",
            plan_state: "written",
            replans: 1,
            goal_turns: 4,
            backtests: { total: 5 },
            progressed: true,
            plan: {
              night: "2026-11-23",
              kind: "after_session",
              plan_state: "written",
              replans: 1,
              idea_ids: [7],
              refused: [{ arena: "options:open", reason: "arena_quota_spent" }],
            },
            arenas: [
              {
                arena: "cash_swing",
                quota: 6,
                explore_spent: 5,
                explore_scored: 5,
                explore_passed: 2,
                validation_queued: 1,
                validation_looked: 1,
                promoted_forward: 1,
                blocked: null,
              },
            ],
          },
        ],
        trajectories: [
          {
            arena: "cash_swing",
            partitions: [
              {
                partition_id: 1,
                partition_version: 2,
                opened_ms: 1_732_000_000_000,
                retired_ms: null,
                looks_used: 3,
                look_budget: 20,
                scored: 8,
                passed: 3,
                points: arenasPatch[0].explore.trajectory,
              },
            ],
          },
        ],
        forward_tests: [
          {
            candidate_id: 12,
            arena: "cash_swing",
            strategy_id: "strat-swing-12",
            state: "forward",
            reason: "validated",
            since_ms: 1_732_075_000_000,
            sessions: 6,
            trades: 9,
            forward_net: 1450,
            forward_mean: 241.67,
            expected_daily_net: "200.00",
            expected_sd: "120.00",
            worst_drawdown_bps: 95,
            statistically_confirmed: false,
          },
        ],
      }),
    },
  });
  await screen.findByRole("heading", { level: 1, name: "Research" });
  await waitFor(() => assert.match(text(), /Waiting for the session to close/));
  assert.match(text(), /gpt-6\.3-astra/);
  // All 5 arenas appear on the board.
  for (const label of [
    "Cash swing",
    "Cash intraday",
    "Options · Open",
    "Options · Midday",
    "Options · Afternoon",
  ]) {
    assert.ok(text().includes(label), `missing arena ${label}`);
  }
  assert.match(text(), /Tighten pullback entry on strong volume/);
  assert.match(text(), /Fails if Sharpe drops below 1\.2/);
  // Expanding a candidate shows parent-relative delta.
  await act(async () => fireEvent.click(screen.getByText("#12")));
  assert.match(text(), /vs parent/);
  assert.match(text(), /\+0\.55/);
  // Clicking "Open idea file" jumps the workspace viewer straight to the file.
  await act(async () =>
    fireEvent.click(screen.getByRole("button", { name: /Open idea file/ })),
  );
  await screen.findByRole("heading", { name: "VWAP trend" });
  assert.match(text(), /Status: fallback/);
  assert.ok(
    screen
      .getAllByRole("link")
      .some((l) => (l.getAttribute("href") ?? "").startsWith("#/lanes/research")),
  );
  const [journal] = await screen.findAllByRole("region", {
    name: "Trigger journal",
  });
  assert.match(journal.textContent ?? "", /Triggers fired/);

  // Progress page renders 14-night 5-arena breakdown, trajectories and forward board.
  await page("#/progress", "Progress & qualification");
  await waitFor(() => assert.match(text(), /Arena trajectories/));
  assert.match(text(), /Admitted ideas: 1/);
  assert.match(text(), /Forward tests & promotions/);
  assert.match(text(), /6 \/ 20/);
});

test("strategies show the run with its forward test beside it", async () => {
  await mountWorkspace({ hash: "#/strategies" });
  await screen.findByRole("heading", { level: 1, name: "Strategies" });
  const forward = await screen.findByRole("region", { name: "Forward test" });
  const body = forward.textContent ?? "";
  assert.match(body, /Collecting evidence/);
  assert.match(body, /strat-vwap-v1-ea2cc5b8/);
  assert.match(body, /Active paper strategy/);
  assert.match(body, /Shadow strategy/);
  assert.match(body, /\+₹2,210\.40/);
  assert.match(body, /Both books covered the same scans\./);
  assert.match(body, /The strategy ran past its time limit/);
  assert.match(text(), /Refused: no fresh quote/);
  const options = screen.getByRole("region", { name: "Options strategy" });
  assert.match(
    options.textContent ?? "",
    /Nifty option opening range breakout/,
  );
  assert.match(
    options.textContent ?? "",
    /Watching 14 contracts near the money; 9 affordable/,
  );

  await mountWorkspace({
    hash: "#/strategies",
    patch: {
      summary: (b) => ({
        ...b,
        strategy_execution: {
          ...(b.strategy_execution as object),
          forward_shadow: {
            state: "inconclusive",
            reason: "strategy_shadow_receipt_gap",
          },
        },
      }),
    },
  });
  const inconclusive = await screen.findByRole("region", {
    name: "Forward test",
  });
  await waitFor(() =>
    assert.match(inconclusive.textContent ?? "", /Inconclusive/),
  );
  assert.match(
    inconclusive.textContent ?? "",
    /The shadow missed market data\./,
  );
});

test("backtest loads the example, replays it and keeps the hashes", async () => {
  await mountWorkspace({ hash: "#/backtest" });
  await screen.findByRole("heading", { level: 1, name: "Backtest lab" });
  await act(async () =>
    fireEvent.click(screen.getByRole("button", { name: "Load the example" })),
  );
  await waitFor(() =>
    assert.match(
      (screen.getByLabelText("Quote events") as HTMLTextAreaElement).value,
      /SYNTHETIC\|A/,
    ),
  );
  await act(async () =>
    fireEvent.click(screen.getByRole("button", { name: "Run replay" })),
  );
  const hashes = await screen.findByRole("region", { name: "Reproducibility" });
  assert.equal(
    within(hashes).getAllByRole("button", { name: /^Copy / }).length,
    3,
  );
  assert.match(text(), /\+₹480\.00/);
  assert.ok(screen.getByRole("button", { name: "Download report" }));
});

test("a lane opens in the full reader and closes back to the lanes", async () => {
  await mountWorkspace({ hash: "#/lanes/desk" });
  const reader = await screen.findByRole("region", { name: "Desk lane" });
  await waitFor(() =>
    assert.ok(within(reader).getAllByText("Brief from Nivra").length > 0),
  );
  assert.equal(
    win.document
      .querySelector("#content")
      ?.textContent?.includes("Why lanes woke up"),
    false,
  );
  await act(async () =>
    fireEvent.click(
      within(reader).getByRole("button", { name: "Close the conversation" }),
    ),
  );
  await waitFor(() => assert.equal(win.location.hash, "#/lanes"));
  await screen.findByText("Why lanes woke up");

  await go("#/lanes/review");
  await screen.findByRole("region", { name: "Review lane" });
  await act(async () => {
    win.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Escape" }));
  });
  await waitFor(() => assert.equal(win.location.hash, "#/lanes"));
});

test("risk reducing mode and degraded coverage render in plain language", async () => {
  await mountWorkspace({
    patch: {
      summary: (b) => ({
        ...b,
        risk: {
          enabled: true,
          mode: "reducing",
          coverage: "degraded",
          baseline: { realised: "25000.00", marked: "25000.00" },
          high_water: "25000.00",
          daily_loss: "3200.00",
          drawdown: "0.00",
          latches: [
            {
              scope: { sleeve: "options" },
              reason: "daily_loss",
              at_ms: 1732074000000,
              loss: "3200.00",
              limit: "3000.00",
            },
          ],
        },
      }),
    },
  });
  await screen.findByRole("heading", { level: 1, name: "Overview" });
  const riskPanel = await screen.findByRole("region", { name: "Paper risk" });
  await waitFor(() =>
    assert.match(riskPanel.textContent ?? "", /Reducing only/),
  );
  assert.match(riskPanel.textContent ?? "", /Old marks held/);
  assert.match(
    riskPanel.textContent ?? "",
    /Nifty options: daily loss limit reached/,
  );
  assert.match(text(), /New entries are paused by the risk limit/);
});

/** One selection history row with the fixture's own ids. */
const selectionRow = (over: Record<string, unknown> = {}) => ({
  sleeve: "cash_intraday",
  authority: "host",
  session: "2026-11-20",
  cutoff_ms: 1_792_122_300_000,
  incumbent: "strat-orb-v3-2faedb3a",
  incumbent_eligible: true,
  challenger: null,
  cash_baseline: { new_risk: "none", net_pnl_after_costs: "0" },
  owner_pinned: false,
  next_review: "2026-11-21",
  at_ms: 1_792_122_300_000,
  decision: { decision: "keep", reason: "selection_incumbent_retained" },
  ...over,
});
const selectionBody = (history: unknown[]) => ({
  v: 1,
  latest: history.slice(0, 1),
  history,
  total: history.length,
  next: null,
  execution_authorized: false,
});

test("strategies render the selection record: decision, evidence, statuses", async () => {
  await mountWorkspace({ hash: "#/strategies" });
  await screen.findByRole("heading", { level: 1, name: "Strategies" });
  const panel = await screen.findByRole("region", { name: "Sleeve selection" });
  await waitFor(() => assert.match(panel.textContent ?? "", /Switched/));
  const body = panel.textContent ?? "";
  // The switch names its challenger and the paired result on common dates.
  assert.match(body, /fallback:vwap_reversion/);
  assert.match(body, /The challenger led the incumbent after costs/);
  assert.match(body, /3 common dates/);
  // The paired result carries each leg's drawdown and fees.
  assert.match(body, /Drawdown ₹180\.00/);
  assert.match(body, /Fees ₹12\.40/);
  assert.match(body, /Drawdown ₹45\.00/);
  // Both records read, newest first: the switch, then the deferral.
  assert.match(body, /Kept the incumbent/);
  assert.match(body, /A comparison for this session has not finished/);
  assert.match(body, /Waiting for compare-1/);
  // A configured fallback is a distinct status from the active strategy.
  assert.match(body, /Configured fallback/);
  // The lane-authored record links to the turn that made it.
  assert.ok(screen.getByRole("link", { name: "Read the turn that decided" }));
});

test("selection history keeps no-history, deferred, rejected, zero and identity statuses distinct", async () => {
  const history = [
    selectionRow({
      authority: "lane",
      turn_id: "equity-1792122300000-1-1",
      challenger: "strat-vwap-v1-ea2cc5b8",
      evidence: { status: "completed" },
      comparable: {
        incumbent: {
          run_id: "strat-orb-v3-2faedb3a",
          net_pnl_after_costs: "0",
        },
        challenger: {
          run_id: "strat-vwap-v1-ea2cc5b8",
          net_pnl_after_costs: "0",
        },
        common_dates: 0,
      },
      decision: {
        decision: "switch",
        to: "strat-orb-v3-2faedb3a",
        reason: "selection_challenger_ahead",
      },
    }),
    selectionRow({
      evidence: { status: "pending", awaiting: ["compare-2"] },
      decision: {
        decision: "keep",
        reason: "comparison_pending",
        awaiting: ["compare-2"],
      },
    }),
    selectionRow({
      incumbent: "strat-vwap-v1-ea2cc5b8",
      evidence: { status: "refused", reason: "comparison_window_protected" },
      decision: { decision: "keep", reason: "comparison_window_protected" },
    }),
    selectionRow({
      incumbent: "strat-orb-v3-2faedb3a",
      decision: { decision: "keep", reason: "selection_incumbent_retained" },
    }),
  ];
  await mountWorkspace({
    hash: "#/strategies",
    patch: { selection: () => selectionBody(history) },
  });
  const panel = await screen.findByRole("region", { name: "Sleeve selection" });
  await waitFor(() => assert.match(panel.textContent ?? "", /Switched/));
  const body = panel.textContent ?? "";
  // The running id is active; the shadow candidate reads as shadow; another
  // accepted id reads as approved by research.
  assert.match(body, /Active now/);
  assert.match(body, /Shadow/);
  // A measured zero stays distinct from no observations.
  assert.match(body, /Measured zero after costs/);
  assert.match(body, /Rejected: the comparison refused to run/);
  assert.match(body, /The comparison window is protected/);
  assert.match(body, /The incumbent stays: nothing proposed a change/);

  // A sleeve with no record reads as the configured fallback, not an error.
  await mountWorkspace({
    hash: "#/strategies",
    patch: { selection: () => selectionBody([]) },
  });
  const empty = await screen.findByRole("region", { name: "Sleeve selection" });
  await waitFor(() =>
    assert.match(
      empty.textContent ?? "",
      /No decision has been journalled for this session yet/,
    ),
  );
  assert.doesNotMatch(empty.textContent ?? "", /No observations/);
});

test("the overview sleeve row carries the last decision reason", async () => {
  await mountWorkspace();
  await screen.findByRole("heading", { level: 1, name: "Overview" });
  await waitFor(() =>
    assert.match(
      text(),
      /Last selection decision: The challenger led the incumbent after costs/,
    ),
  );
  // The same read feeds both pages; a refresh re-reads the record only.
  await page("#/strategies", "Strategies");
  const panel = await screen.findByRole("region", { name: "Sleeve selection" });
  assert.match(panel.textContent ?? "", /Switched/);
});

test("the sleeve row names its writer, risk, marks and inherited lots", async () => {
  await mountWorkspace({
    patch: {
      portfolio: (b) => ({
        ...b,
        sleeves: [
          {
            sleeve: "cash_intraday",
            capital: "12000.00",
            cash: "4000.00",
            equity: "12100.00",
            pnl: "100.00",
            exposure: "8100.00",
            open_positions: 2,
            evidence: {
              sleeve: "cash_intraday",
              open_positions: 2,
              oldest_mark_age_ms: 1200,
              stale_marks: 1,
              max_age_ms: 2000,
            },
            risk: {
              enabled: true,
              mode: "reducing",
              latches: [
                {
                  scope: { sleeve: "cash_intraday" },
                  reason: "daily_loss",
                  at_ms: 1732074000000,
                  loss: "3200.00",
                  limit: "3000.00",
                },
              ],
            },
            entries: {
              status: "active",
              reason: null,
              assignment: {
                sleeve: "cash_intraday",
                writer: "strat-abc",
                generation: 4,
              },
              writers: [
                { kind: "strategy_run", id: "strat-abc", basis: "accepted" },
              ],
            },
            inherited_positions: 1,
          },
          {
            sleeve: "options",
            capital: "6000.00",
            cash: "6000.00",
            equity: "6000.00",
            pnl: "0.00",
            exposure: "0.00",
            open_positions: 0,
            evidence: {
              sleeve: "options",
              open_positions: 0,
              oldest_mark_age_ms: null,
              stale_marks: 0,
              max_age_ms: 2000,
            },
            risk: { enabled: true, mode: "reducing", latches: [] },
            entries: {
              status: "standing_down",
              reason: "plan_has_no_action_here",
              writers: [],
            },
            inherited_positions: null,
          },
        ],
      }),
    },
  });
  await screen.findByRole("heading", { level: 1, name: "Overview" });
  await waitFor(() => assert.match(text(), /Who can open new risk/));
  assert.match(text(), /Strategy runner, accepted version strat-ab/);
  assert.match(text(), /Entry writer strat-ab · generation 4/);
  assert.match(text(), /Reducing only · this sleeve tripped the latch/);
  assert.match(text(), /oldest 1\.2 s old/);
  assert.match(text(), /1 mark is older than the executable bound/);
  assert.match(text(), /1 lot was opened by an earlier version/);
  assert.match(text(), /Last selection decision/);
  assert.match(
    text(),
    /Standing down — The current plan names nothing in this sleeve/,
  );
  assert.match(text(), /Marks: Nothing held/);
});

test("lanes group turns by role and show requested versus host decisions", async () => {
  await mountWorkspace();
  await page("#/lanes", "Model lanes");
  await waitFor(() => assert.match(text(), /Why lanes woke up/));
  // Each role's card carries the budget left today, from the readiness
  // roles. A dashboard without roles reports the budget as not reported.
  await waitFor(() => assert.match(text(), /Budget left: \d+ of \d+ calls/));
  // Recent turns are grouped under the role that made them, each group
  // headed by the lane and its budget left.
  assert.match(text(), /Budget left:/);
  assert.match(text(), /Book 2026-11-23/);
  assert.match(text(), /Evidence cutoff/);
  assert.match(text(), /Budget after turn 8 calls/);
  // The desk lane's recorded choice, applied by the host.
  assert.match(text(), /Asked: Run vwap_trend · Host: Applied vwap_trend/);
  // A choice whose turn did not finish is discarded, never applied.
  assert.match(text(), /Host: Discarded vwap_reclaim/);
});

test("the equity chart starts at the open for a book opened overnight", async () => {
  await mountWorkspace({
    patch: {
      series: (b) => ({
        ...b,
        points: [
          ["00:28:00", "25000"],
          ["09:14:00", "25000"],
          ["09:15:00", "25000"],
          ["09:15:15", "25010"],
        ].map(([time, equity]) => ({
          at: Date.parse(`${b.session}T${time}+05:30`),
          equity,
        })),
      }),
    },
  });
  const chart = await screen.findByRole("figure", {
    name: "Equity through the session",
  });
  await waitFor(() =>
    assert.match(
      chart.textContent ?? "",
      /^2 recorded checkpoints, from 09:15 to 09:15\./,
    ),
  );
});

test("Overview separates sleeve curves, holdings and desk outcomes", async () => {
  await mountWorkspace({
    patch: {
      portfolio: (b) => ({
        ...b,
        positions: [
          {
            instrument: { key: "NSE_EQ|SYN", symbol: "SYN" },
            sleeve: "cash_intraday",
            units: 3,
            opening_fill: { at: 1732074000000, price: "100" },
            mark: "105",
            marked_at: 1732074090000,
          },
        ],
      }),
      series: (b) =>
        b.kind === "account-equity"
          ? {
              ...b,
              points: [
                {
                  at: 1732074000000,
                  equity: 400,
                  sleeves: {
                    cash_intraday: { equity: 300 },
                    options: { equity: 100 },
                  },
                },
              ],
            }
          : b,
      selection: (b) => ({
        ...b,
        desk: [
          {
            sleeve: "cash_intraday",
            choice: null,
            state: "refused",
            refusal: "desk_decision_risk_latched",
            at_ms: 1732074050000,
          },
        ],
      }),
    },
  });
  const stocks = await screen.findByRole("listitem", {
    name: "Intraday stocks",
  });
  const options = await screen.findByRole("listitem", {
    name: "Nifty options",
  });
  await within(stocks).findByRole("figure", { name: "Intraday stocks equity" });
  await within(options).findByRole("figure", { name: "Nifty options equity" });
  assert.match(
    stocks.textContent ?? "",
    /Last desk decision: Stand down · Refused · A risk limit paused new entries/,
  );
  assert.match(options.textContent ?? "", /Last desk decision: Not reported/);
  assert.doesNotMatch(options.textContent ?? "", /SYN/);
  fireEvent.click(within(stocks).getByText("Price since entry"));
  await within(stocks).findByRole("figure", { name: "SYN price since entry" });
});

test("a shadow score opens its evidence and sleeve tabs stay scoped", async () => {
  await mountWorkspace({
    hash: "#/scoreboard",
    patch: {
      scoreboard: () => ({
        sessions: ["2026-10-29", "2026-10-28"],
        rows: [
          {
            sleeve: "options",
            slot: "midday",
            version: "breakout",
            stage: "candidate",
            first_session: "2026-10-29",
            scores: [
              {
                session: "2026-10-29",
                inconclusive: "option_chain_missing",
                net_pnl: "0",
                trades: 0,
                regime_tags: ["range_bound"],
              },
            ],
          },
        ],
      }),
    },
  });
  // Each cell is named by its session and what it shows; the session
  // before the version's first score is not called unscored.
  await screen.findByRole("button", {
    name: "2026-10-28 · Not on the scoreboard yet",
  });
  fireEvent.click(
    await screen.findByRole("button", {
      name: "2026-10-29 · Option chain missing",
    }),
  );
  await screen.findByText("Option chain missing");
  assert.match(text(), /Range bound/);
  await page("#/sleeve/options", "Options");
  fireEvent.mouseDown(screen.getByRole("tab", { name: "Execution" }), {
    button: 0,
  });
  await screen.findByText(/Watching 14 contracts near the money/);
  assert.doesNotMatch(text(), /strat-vwap-v1-ea2cc5b8/);
  fireEvent.mouseDown(screen.getByRole("tab", { name: "History" }), {
    button: 0,
  });
  await screen.findByText("Daily results");
});

test("the lazy chart wall renders the configured index candles", async () => {
  await mountWorkspace({
    hash: "#/charts",
    patch: {
      summary: (b) => ({
        ...b,
        chart_indices: { nifty: "NSE_INDEX|Nifty 50", indices: [] },
      }),
      series: (b) =>
        b.kind === "account-equity"
          ? b
          : {
              ...b,
              unavailable: false,
              points: [
                { at: 1761729300000, open: 10, high: 12, low: 9, close: 11 },
              ],
            },
    },
  });
  await screen.findByRole("img", { name: "Nifty 50" });
  fireEvent.click(screen.getByRole("button", { name: "1Y" }));
  await screen.findByRole("img", { name: "Nifty 50" });
});

test("charts focus a deep-linked symbol and instruments auto-select with verified cash", async () => {
  await mountWorkspace({
    hash: "#/charts/NSE_EQ%7CINE002A01018/RELIANCE",
    patch: {
      summary: (b) => ({
        ...b,
        chart_indices: { nifty: "NSE_INDEX|Nifty 50", indices: [] },
      }),
      series: (b) =>
        b.kind === "account-equity"
          ? b
          : {
              ...b,
              unavailable: false,
              points: [
                { at: 1761729300000, open: 2800, high: 2840, low: 2790, close: 2830 },
              ],
            },
    },
  });
  const plots = await screen.findAllByRole("img", { name: "RELIANCE" });
  assert.ok(plots.length >= 1);
  assert.ok(screen.getByRole("link", { name: /Contract/ }));

  await page("#/instruments", "Instruments");
  await waitFor(() => assert.match(text(), /Open in Charts/));
  assert.match(text(), /Active today/);
  assert.match(text(), /Options & futures/);
});
