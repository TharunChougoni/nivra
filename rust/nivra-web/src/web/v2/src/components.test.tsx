import { win } from "./testing/setup";
import { afterEach, test } from "node:test";
import assert from "node:assert/strict";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
} from "@testing-library/react";
import { LazyMotion, domAnimation } from "motion/react";
import type { ReactNode } from "react";
import type { TranscriptExchange, TranscriptItem } from "./types";
import { Markdown } from "./ui/Markdown";
import { Exchange, stillWorking, triggerText } from "./pages/lanes/Transcript";
import { blocksOf, briefMarkdown, splitWork } from "./pages/lanes/blocks";
import { OperationalPanel } from "./pages/Health";
import { splitAttentionAlerts } from "./pages/Sleeve";
import { TimeChart } from "./charts/TimeChart";
import { MultiTimeChart, alignSeries } from "./charts/MultiTimeChart";
import {
  BarList,
  LaneTimeline,
  Sparkline,
  StepSparkline,
  TrajectoryChart,
} from "./charts/small";
import { rankCommands } from "./shell/rank";

afterEach(cleanup);
const wrap = (node: ReactNode) =>
  render(<LazyMotion features={domAnimation}>{node}</LazyMotion>);

test("model markdown renders as elements and never runs or links unsafely", () => {
  const { container } = wrap(
    <Markdown
      text={[
        "**bold** and `code`",
        "",
        "| a | b |\n|---|---|\n| 1 | 2 |",
        "",
        '<script>window.__x=1</script> <img src=x onerror="window.__x=1">',
        "",
        "[bad](javascript:alert(1)) [good](https://example.com) ![pic](https://example.com/a.png)",
      ].join("\n")}
    />,
  );
  assert.equal(container.querySelector("strong")?.textContent, "bold");
  assert.equal(container.querySelector("code")?.textContent, "code");
  assert.equal(container.querySelectorAll("table td").length, 2);
  assert.equal(!!container.querySelector("script, img"), false);
  assert.match(container.textContent ?? "", /<script>window.__x=1<\/script>/);
  assert.equal((win as unknown as { __x?: number }).__x, undefined);
  const links = [...container.querySelectorAll("a")];
  assert.deepEqual(
    links.map((a) => a.textContent),
    ["good"],
  );
  assert.equal(links[0].getAttribute("rel"), "noopener noreferrer");
  assert.ok(screen.getByText("bad"));
});

const tool = (name: string, ok: boolean): TranscriptItem => ({
  kind: "tool",
  id: name,
  name,
  args: { text: '{"x":1}', truncated: false },
  result: { text: "{}", truncated: !ok },
  is_error: !ok,
  duration_ms: 12,
});
const exchange = (
  complete: boolean,
  items: TranscriptItem[],
): TranscriptExchange => ({
  session: "s",
  at_ms: 1_000_000,
  ended_ms: complete ? 1_072_000 : null,
  complete,
  brief: {
    text: 'Brief:\n{\n  "lane": "desk"\n}',
    bytes: 40,
    truncated: false,
  },
  items,
  turn: null,
});

test("transcript blocks group tools and fold finished work under its answer", () => {
  const items: TranscriptItem[] = [
    { kind: "thinking", text: "look first" },
    tool("snapshot", true),
    tool("portfolio", false),
    { kind: "text", text: "middle" },
    tool("plan", true),
    { kind: "text", text: "final answer" },
  ];
  const blocks = blocksOf(items);
  assert.deepEqual(
    blocks.map((b) => b.kind),
    ["thinking", "tools", "text", "tools", "text"],
  );
  const split = splitWork(exchange(true, items));
  assert.equal(split.answer.length, 1);
  assert.equal(split.work.length, 4);
  assert.equal(splitWork(exchange(false, items)).answer.length, 0);
  assert.equal(
    briefMarkdown('Brief:\n{\n "a": 1\n}'),
    '```json\n{\n "a": 1\n}\n```',
  );
});

test("an exchange reads like a chat: brief bubble, worked-for fold, tool rows", async () => {
  wrap(
    <Exchange
      id="t"
      exchange={exchange(true, [
        { kind: "thinking", text: "check **book**" },
        tool("snapshot", true),
        tool("portfolio", false),
        { kind: "error", text: "quote feed timed out" },
        { kind: "note", text: "session resumed" },
        { kind: "text", text: "Hold. **No trade.**" },
      ])}
    />,
  );
  assert.ok(screen.getByText("Brief from Nivra"));
  assert.equal(screen.getByText("No trade.").tagName, "STRONG");
  const fold = screen.getByRole("button", { name: /Worked for 1 min 12 s/ });
  assert.equal(fold.getAttribute("aria-expanded"), "false");
  assert.equal(screen.queryByText(/Ran 2 tools/), null);
  await act(async () => fireEvent.click(fold));
  const tools = screen.getByRole("button", {
    name: /Ran 2 tools.*Quotes, Portfolio.*1 failed/,
  });
  await act(async () => fireEvent.click(tools));
  const failed = screen.getByRole("button", { name: /^Failed:\s*Portfolio/ });
  await act(async () => fireEvent.click(failed));
  assert.ok(screen.getByText("Shortened by the server", { exact: false }));
  assert.ok(screen.getByText("quote feed timed out"));
  assert.ok(screen.getByRole("note"));
  assert.ok(screen.getByRole("button", { name: "Reasoning" }));
});

test("an unfinished exchange shows its work as it streams", () => {
  const live = { ...exchange(false, [tool("snapshot", true)]), at_ms: Date.now() };
  wrap(
    <Exchange
      id="w"
      exchange={live}
      session={{ id: "s", provider: "openai-codex", model: "gpt-6.3-astra" }}
    />,
  );
  assert.ok(screen.getByText("Working…"));
  assert.ok(screen.getByText("gpt-6.3-astra"));
  assert.ok(screen.getByRole("button", { name: /Ran 1 tool/ }));
  assert.equal(screen.queryByRole("button", { name: /Worked for/ }), null);
  assert.equal(
    triggerText({
      turn_id: "p",
      lane: "research",
      trigger: { kind: "autoresearch", step: "plan" },
    }),
    "Night plan",
  );
  assert.equal(
    triggerText({
      turn_id: "g",
      lane: "research",
      trigger: { kind: "autoresearch", step: "goal" },
    }),
    "Research goal",
  );
  assert.equal(
    triggerText({
      turn_id: "sr",
      lane: "research",
      trigger: { kind: "autoresearch", step: "skill_review" },
    }),
    "Skill review",
  );
});

test("an unfinished exchange is working until its turn is journaled or it goes quiet", () => {
  const now = 1_000_000_000;
  const running = { at_ms: now - 600_000, ended_ms: now - 5_000, turn: null };
  assert.equal(stillWorking(running, now), true);
  assert.equal(stillWorking({ ...running, ended_ms: now - 16 * 60_000 }, now), false);
  assert.equal(
    stillWorking({ ...running, turn: { turn_id: "t", status: "error" } as never }, now),
    false,
  );
});

test("operational health explains missing, unsupported, stale and outside-calendar states", () => {
  const now = Date.UTC(2027, 0, 5);
  const show = (op: unknown) => {
    cleanup();
    return (
      wrap(
        <OperationalPanel
          summary={{ operational_health: op }}
          health={null}
          now={now}
        />,
      ).container.textContent ?? ""
    );
  };
  assert.match(show(undefined), /does not report operational health/);
  assert.match(show({ version: 1 }), /format this workspace does not read/);
  const old = show({
    version: 2,
    captured_at_ms: now - 600_000,
    calendar: {
      source: "someone",
      covered: false,
      current_operational_date: "2027-01-05",
      expired: true,
      days_remaining: -5,
    },
    alert_transport: { status: "unreadable", counts: null },
  });
  assert.match(old, /Old capture/);
  assert.match(old, /No 2027 data/);
  assert.match(old, /5 days past coverage/);
  assert.match(old, /The calendar has run out/);
  assert.match(old, /Not verified/);
  assert.match(old, /Unreadable/);
  assert.match(
    show({ version: 2, captured_at_ms: now + 60_000 }),
    /Clock anomaly/,
  );
});

test("chart wrappers show designed empty states, summaries and marks", () => {
  wrap(<TimeChart points={[]} label="Equity" summary="none" format={String} />);
  assert.ok(screen.getByText("No points recorded yet."));
  cleanup();
  const points = [1, 2, 3].map((v, i) => ({
    at: 1_000 + i * 60_000,
    value: v,
  }));
  const { container } = wrap(
    <TimeChart
      points={points}
      label="Equity"
      summary="3 checkpoints."
      format={String}
    />,
  );
  assert.equal(
    container.querySelector("figure")?.getAttribute("aria-label"),
    "Equity",
  );
  assert.equal(
    container.querySelector("figcaption")?.textContent,
    "3 checkpoints.",
  );
  cleanup();
  const spark = wrap(
    <Sparkline values={[1, null, 2, 3]} label="trend" />,
  ).container;
  assert.match(
    spark.querySelector("path")?.getAttribute("d") ?? "",
    /^M0\.00,.*M66/,
  );
  cleanup();
  wrap(
    <BarList
      label="Reasons"
      rows={[
        { key: "a", label: "Fresh", value: 9 },
        { key: "b", label: "Stale", value: 3 },
      ]}
    />,
  );
  assert.equal(
    screen.getByRole("list", { name: "Reasons" }).children.length,
    2,
  );
  cleanup();
  const timeline = wrap(
    <LaneTimeline
      label="Turns"
      laneLabel={(l) => l}
      turns={[
        {
          turn_id: "1",
          lane: "review",
          at_ms: 1,
          trigger: { kind: "entry_candidate" },
        },
        { turn_id: "2", lane: "desk", at_ms: 2, error: "turn_timeout" },
      ]}
    />,
  ).container;
  const dots = [...timeline.querySelectorAll("[title]")];
  assert.equal(dots.length, 2);
  assert.ok(dots.some((dot) => dot.getAttribute("title")?.includes("New pick")));
  assert.equal(timeline.querySelectorAll(".bg-loss").length, 1);
  cleanup();

  wrap(
    <MultiTimeChart
      series={[{ id: "a", label: "Options", color: 3, points: [] }]}
      label="Returns"
      summary="empty"
      format={(v) => (v == null ? "—" : `${v.toFixed(2)}%`)}
    />,
  );
  assert.ok(screen.getByText("No points recorded yet."));
  cleanup();

  const aligned = alignSeries([
    {
      id: "a",
      label: "Options",
      color: 3,
      points: [
        { at: 1_000, value: 0 },
        { at: 3_000, value: null },
        { at: 4_000, value: 0.5 },
      ],
    },
    {
      id: "b",
      label: "Swing",
      color: 4,
      points: [
        { at: 2_000, value: -0.2 },
        { at: 5_000, value: 0.1 },
      ],
    },
  ]);
  assert.deepEqual(aligned.stamps, [1_000, 2_000, 3_000, 4_000, 5_000]);
  assert.deepEqual(aligned.data[1], [0, 0, null, 0.5, null]);
  assert.deepEqual(aligned.data[2], [null, -0.2, -0.2, -0.2, 0.1]);
  assert.deepEqual(aligned.latest, [0.5, 0.1]);

  const multi = wrap(
    <MultiTimeChart
      series={[
        {
          id: "a",
          label: "Options",
          color: 3,
          points: [
            { at: 1_000, value: 0 },
            { at: 2_000, value: 0.25 },
          ],
        },
        {
          id: "b",
          label: "Swing",
          color: 4,
          points: [
            { at: 1_000, value: 0 },
            { at: 2_000, value: -0.1 },
          ],
        },
      ]}
      label="Return on allocated capital"
      summary="Options 0.25%, Swing -0.10%"
      format={(v) => (v == null ? "—" : `${v.toFixed(2)}%`)}
    />,
  ).container;
  assert.equal(
    multi.querySelector("figure")?.getAttribute("aria-label"),
    "Return on allocated capital",
  );
  assert.ok(screen.getByText("Options"));
  assert.ok(screen.getByText("0.25%"));
  assert.ok(screen.getByText("-0.10%"));

  const split = splitAttentionAlerts([
    { id: "history_partial", severity: "info", message: "History incomplete" },
    {
      id: "held_quote_stale:NSE_EQ|INE191H01014",
      severity: "warning",
      message: "No executable quote",
    },
    { id: "book_closed", severity: "info", message: "Book closed" },
    { id: "feed_stale", severity: "warning", message: "Feed stale" },
    { id: "book_halted", severity: "critical", message: "Book halted" },
  ]);
  assert.deepEqual(
    split.actionable.map((a) => a.id),
    ["feed_stale", "book_halted"],
  );
  assert.deepEqual(
    split.background.map((a) => a.id),
    ["history_partial", "held_quote_stale:NSE_EQ|INE191H01014", "book_closed"],
  );
});

test("step sparkline and trajectory chart handle empty, negative, flat and passing series", () => {
  const empty = wrap(
    <StepSparkline values={[]} label="Empty spark" />,
  ).container;
  assert.ok(empty.querySelector('svg[aria-label="Empty spark"] line'));
  cleanup();

  const neg = wrap(
    <StepSparkline values={[-0.4, -0.4, 0.25, 0.8]} label="Cash swing spark" />,
  ).container;
  assert.match(neg.querySelector("path")?.getAttribute("d") ?? "", /H.*V/);
  cleanup();

  const single = wrap(
    <StepSparkline values={[0.5]} label="Single spark" />,
  ).container;
  assert.ok(single.querySelector("circle"));
  cleanup();

  wrap(<TrajectoryChart points={[]} label="Empty traj" />);
  assert.ok(screen.getByText("No scored Explore attempts on this partition yet."));
  cleanup();

  let clicked: number | null = null;
  const traj = wrap(
    <TrajectoryChart
      label="Swing traj"
      selectedCandidateId={2}
      onSelectCandidate={(id) => {
        clicked = id;
      }}
      points={[
        {
          evaluation_id: 1,
          candidate_id: 1,
          updated_ms: 10,
          sharpe: -0.2,
          passed: false,
          best_passing_sharpe: null,
        },
        {
          evaluation_id: 2,
          candidate_id: 2,
          updated_ms: 20,
          sharpe: 1.35,
          passed: true,
          best_passing_sharpe: 1.35,
        },
        {
          evaluation_id: 3,
          candidate_id: 3,
          updated_ms: 30,
          sharpe: 1.1,
          passed: true,
          best_passing_sharpe: 1.35,
        },
      ]}
    />,
  ).container;
  assert.ok(traj.querySelector('svg[aria-label="Swing traj"] path'));
  const groups = traj.querySelectorAll("g.cursor-pointer");
  assert.equal(groups.length, 3);
  fireEvent.click(groups[1]);
  assert.equal(clicked, 2);
});

test("a JSON brief reads as labelled rows, with the raw JSON one toggle away", async () => {
  const brief = JSON.stringify(
    {
      session: "2026-11-23",
      lane: "desk",
      trigger: { kind: "scheduled", instruments: ["NSE_EQ|A", "NSE_EQ|B"] },
      book: { cash: 5000, positions: 0, stopped: false },
    },
    null,
    2,
  );
  const x = exchange(true, [{ kind: "text", text: "ok" }]);
  x.brief = { text: `Brief:\n${brief}`, bytes: brief.length, truncated: false };
  const { container } = wrap(<Exchange id="j" exchange={x} />);
  const terms = [...container.querySelectorAll("dt")].map((d) => d.textContent);
  assert.ok(
    terms.includes("Session") &&
      terms.includes("Cash") &&
      terms.includes("Instruments"),
  );
  assert.ok(screen.getByText("Trigger"));
  assert.ok(screen.getByText("No"));
  assert.match(container.textContent ?? "", /NSE_EQ\|A, NSE_EQ\|B/);
  assert.equal(!!container.querySelector("pre"), false);
  await act(async () =>
    fireEvent.click(screen.getByRole("button", { name: "Raw JSON" })),
  );
  assert.match(
    container.querySelector("pre")?.textContent ?? "",
    /"lane": "desk"/,
  );
  assert.ok(screen.getByRole("button", { name: "Readable view" }));

  cleanup();
  const prose = exchange(true, [{ kind: "text", text: "ok" }]);
  prose.brief = {
    text: "Review the **open book** now.",
    bytes: 30,
    truncated: false,
  };
  wrap(<Exchange id="p" exchange={prose} />);
  assert.equal(screen.getByText("open book").tagName, "STRONG");
  assert.equal(screen.queryByRole("button", { name: "Raw JSON" }), null);

  cleanup();
  const cut = exchange(true, [{ kind: "text", text: "ok" }]);
  cut.brief = {
    text: 'Brief:\n{\n  "lane": "dec',
    bytes: 900,
    truncated: true,
  };
  const shortened = wrap(<Exchange id="c" exchange={cut} />).container;
  assert.match(
    shortened.querySelector("pre")?.textContent ?? "",
    /"lane": "dec/,
  );
});

test("palette ranking prefers exact and prefix matches and caps each group", () => {
  const items = [
    { label: "Scanner", group: "Pages" },
    { label: "Instruments", group: "Pages" },
    ...Array.from({ length: 20 }, (_, i) => ({
      label: `SCANX ${i}`,
      group: "Instruments",
    })),
    { label: "Lock", hint: "Lock the workspace", group: "Actions" },
    { label: "RELIANCE", group: "Instruments", terms: "NSE_EQ|INE002A01018" },
  ];
  const ranked = rankCommands(
    items,
    "scan",
    ["Pages", "Actions", "Instruments"],
    { limit: 10, perGroup: 4 },
  );
  assert.equal(ranked[0].label, "Scanner");
  assert.equal(ranked.filter((c) => c.group === "Instruments").length, 4);
  assert.deepEqual(
    rankCommands(items, "ine002", ["Instruments"]).map((c) => c.label),
    ["RELIANCE"],
  );
  assert.equal(rankCommands(items, "zzz", ["Pages"]).length, 0);
});
