import { test } from "node:test";
import assert from "node:assert/strict";
import {
  fromMarketOpen,
  liveEquityPoint,
  withLivePoint,
  sleeveCurve,
  holdingCurve,
} from "./series";

const SESSION = "2026-12-04";
const ist = (time: string) => Date.parse(`${SESSION}T${time}+05:30`);
const held = (key: string, units: string, mark: string | null, at = 1000) => ({
  instrument: { key },
  units,
  mark,
  marked_at: at,
});

test("live equity is recorded cash plus units at the newest receipt prices", () => {
  const portfolio = {
    cash: "1000",
    positions: [held("A", "10", "100"), held("B", "5", "40")],
  };
  // B has no receipt, so it keeps its recorded mark.
  assert.deepEqual(
    liveEquityPoint(portfolio, { A: { at: 2000, price: 101 } }),
    { at: 2000, value: 2210, source: "price_batch" },
  );
  // Both moved: the point carries the newest receipt time.
  const both = liveEquityPoint(portfolio, {
    A: { at: 2000, price: 101 },
    B: { at: 2500, price: 42 },
  });
  assert.equal(both?.at, 2500);
  assert.equal(both?.value, 2220);
});

test("live equity is unknown without a newer receipt for a fully priced book", () => {
  const quotes = { A: { at: 2000, price: 101 } };
  const flat = { cash: "1000", positions: [] };
  const point = (positions: object[], cash: string | null = "1000") =>
    liveEquityPoint({ cash, positions }, quotes);
  assert.ok(point([held("A", "10", "100")]));
  assert.equal(liveEquityPoint(null, quotes), null);
  assert.equal(liveEquityPoint(flat, quotes), null);
  assert.equal(point([held("A", "0", "100")]), null);
  assert.equal(point([held("B", "10", "100")]), null);
  assert.equal(point([held("A", "10", "100", 2000)]), null);
  assert.equal(point([held("A", "10", "100"), held("B", "5", null)]), null);
  assert.equal(point([held("A", "NaN", "100")]), null);
  assert.equal(point([held("A", "10", "100")], null), null);
});

test("a live point revises only the live tail at its own receipt time", () => {
  const live = (at: number, value: number) => ({
    at,
    value,
    source: "price_batch",
  });
  const checkpoint = { at: 2000, value: 50, source: "snapshot_checkpoint" };
  assert.deepEqual(withLivePoint([checkpoint], live(2000, 60)), [checkpoint]);
  assert.deepEqual(withLivePoint([checkpoint], live(1500, 60)), [checkpoint]);
  const tail = withLivePoint([checkpoint], live(3000, 60));
  assert.deepEqual(withLivePoint(tail, live(3000, 61)), [
    checkpoint,
    live(3000, 61),
  ]);
});

test("the session chart starts at the open once it has market-hours values", () => {
  const night = ["00:28:00", "04:00:00", "09:14:59"].map((time) => ({
    at: ist(time),
    value: 100,
  }));
  const day = [
    { at: ist("09:15:00"), value: 100 },
    { at: ist("09:15:15"), value: 102 },
  ];
  assert.deepEqual(fromMarketOpen([...night, ...day], SESSION), day);
  assert.deepEqual(fromMarketOpen([...night, day[1]], SESSION), [day[1]]);
  assert.deepEqual(fromMarketOpen(night, SESSION), night);
  // A gap marker after the open is not a value to start from.
  const gap = { at: ist("09:15:05"), value: null, gap: true };
  assert.deepEqual(fromMarketOpen([...night, gap], SESSION), [...night, gap]);
  // Without a session date there is no open to frame on.
  assert.deepEqual(fromMarketOpen([...night, ...day], null), [
    ...night,
    ...day,
  ]);
});

test("sleeve checkpoints preserve their own freshness and gaps", () => {
  const points = sleeveCurve(
    [
      { at: 1, value: 900 },
      {
        at: 2,
        value: 930,
        marksStale: true,
        sleeves: {
          options: { equity: "310.50", stale_marks: 0 },
          cash_swing: { equity: 20, stale_marks: 1 },
        },
      },
      { at: 3, value: null, gap: true },
      {
        at: 4,
        value: 960,
        sleeves: { options: { equity: 0, stale_marks: 1 } },
      },
      { at: 5, value: 970, source: "price_batch" },
    ],
    "options",
  );
  assert.deepEqual(
    points.map((p) => [p.at, p.value, p.marksStale]),
    [
      [2, 310.5, false],
      [3, null, false],
      [4, 0, true],
    ],
  );
});

test("the holding chart starts at the opening fill and ends at the recorded mark", () => {
  const first = { at: 100, value: 10 },
    last = { at: 300, value: 12 };
  const bars = [50, 100, 200, 300, 400].map((at) => ({ at, value: 11 }));
  assert.deepEqual(holdingCurve(first, bars, last), [first, bars[2], last]);
  assert.equal(holdingCurve(first, [], last, 120)[1].gap, true);
});

import { rebased } from "./series";
test("sleeve returns use allocation and retain missing marks", () => {
  const p = [
    { at: 1, value: 120 },
    { at: 2, value: null },
  ];
  assert.deepEqual(
    rebased(p, 100).map((x) => x.value),
    [20, null],
  );
  assert.equal(rebased(p, 0)[0].value, null);
});

import {
  relative,
  windowFor,
  parallelReads,
  day,
  mergeTail,
  plan,
  stamp,
} from "./wall";
test("charts only compare shared bars and bound archive ranges and concurrent reads", async () => {
  const points = [
    { at: 1, value: 10 },
    { at: 2, value: 11 },
    { at: 3, value: 12 },
  ];
  const compared = relative(points, [
    { at: 1, value: 20 },
    { at: 3, value: 22 },
  ]);
  assert.equal(compared[1].value, null);
  assert.equal(compared[2].value?.toFixed(1), "10.0");
  assert.equal(windowFor("entry", 400 * day, 1).from, 34 * day);
  assert.equal(windowFor("week", 400 * day).kind, "archive-minute-bar");
  assert.equal(windowFor("month", 400 * day).kind, "archive-daily-bar");
  const run = parallelReads(3);
  let active = 0,
    peak = 0;
  await Promise.all(
    points.concat(points).map(() =>
      run(async () => {
        peak = Math.max(peak, ++active);
        await Promise.resolve();
        active--;
      }),
    ),
  );
  assert.equal(peak, 3);
});

test("a chart refresh keeps its bars and reads only the tail", () => {
  const old = [
    { at: 60000, value: 1 },
    { at: 120000, value: 2 },
  ];
  // The last bar was still forming: the tail read replaces it.
  assert.deepEqual(
    mergeTail(old, [
      { at: 120000, value: 3 },
      { at: 180000, value: 4 },
    ]).map((p) => p.value),
    [1, 3, 4],
  );
  assert.deepEqual(mergeTail(old, []), old);
  const to = 120000 + 60000;
  const kept = {
    points: old,
    partial: false,
    kind: "receipt-minute-bar" as const,
  };
  assert.deepEqual(plan(kept, "day", to), {
    from: 120000,
    to,
    kind: "receipt-minute-bar",
    tail: true,
  });
  const full = plan({ ...kept, failed: true }, "day", to);
  assert.equal(full.tail, false);
  assert.equal(full.from, Math.max(to - day, to - 366 * day));
  assert.equal(plan(undefined, "week", to).kind, "archive-minute-bar");
  // Daily ranges are read once a session; minute ranges every minute.
  assert.equal(stamp("year", to), stamp("year", to + 60000));
  assert.notEqual(stamp("day", to), stamp("day", to + 60000));
});
