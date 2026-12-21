import type { Point, SeriesKind } from "./types";
import { istDateString } from "./data";
export const day = 86400000;
export function windowFor(range: string, to: number, entry?: number) {
  const days =
    range === "day" ? 1 : range === "week" ? 5 : range === "month" ? 30 : 365;
  const start = range === "entry" && entry != null ? entry : to - days * day;
  const from = Math.max(start, to - 366 * day);
  return {
    from,
    to,
    kind:
      to - from <= 14 * day
        ? ("archive-minute-bar" as const)
        : ("archive-daily-bar" as const),
  };
}

// Compare only simultaneous observations. Missing benchmark bars remain gaps.
export function relative(points: Point[], benchmark: Point[]) {
  const marks = new Map(benchmark.map((p) => [p.at, p.value]));
  let base: number | undefined, index: number | undefined;
  return points.map((p) => {
    const n = marks.get(p.at);
    if (!n || !p.value) return { ...p, value: null };
    base ??= p.value;
    index ??= n;
    return { ...p, value: 100 * (p.value / base - n / index) };
  });
}

export function parallelReads(limit: number) {
  const queue: (() => void)[] = [];
  let active = 0;
  return async function run<T>(work: () => Promise<T>) {
    if (active >= limit)
      await new Promise<void>((resolve) => queue.push(resolve));
    else active++;
    try {
      return await work();
    } finally {
      const next = queue.shift();
      if (next) next();
      else active--;
    }
  };
}

/** One instrument's bars on the wall, with the kind they were read as. */
export type Bars = {
  points: Point[];
  partial: boolean;
  failed?: boolean;
  kind?: SeriesKind;
};

/** Keep the bars before the tail read and take the tail as read. */
export function mergeTail(old: Point[], fresh: Point[]) {
  if (!fresh.length) return old;
  return [...old.filter((p) => p.at < fresh[0].at), ...fresh];
}

/**
 * What a refresh reads: only the tail from the last bar, which may still
 * be forming, when bars of the same kind are already shown; otherwise the
 * whole window.
 */
export function plan(
  prev: Bars | undefined,
  range: string,
  to: number,
  entry?: number,
) {
  const q = windowFor(range, to, entry);
  const kind = prev?.kind ?? (range === "day" ? "receipt-minute-bar" : q.kind);
  const last = prev?.points.at(-1)?.at;
  return !prev?.failed && last !== undefined && q.kind === "archive-minute-bar"
    ? { from: Math.max(q.from, last), to, kind, tail: true }
    : { from: q.from, to, kind, tail: false };
}

/** When the wall reads again: daily bars once a session, minute bars each minute. */
export function stamp(range: string, to: number, entry?: number) {
  return windowFor(range, to, entry).kind === "archive-daily-bar"
    ? istDateString(to)
    : String(to);
}

export interface WatchItem {
  key: string;
  name: string;
}

export const WATCH_STORAGE_KEY = "nivra-charts-watch";
export const MAX_WATCH_ITEMS = 12;

export function readWatchlist(win: Window): WatchItem[] {
  try {
    const rows: unknown = JSON.parse(
      win.localStorage.getItem(WATCH_STORAGE_KEY) ?? "[]",
    );
    return Array.isArray(rows)
      ? rows
          .filter(
            (r): r is WatchItem =>
              typeof r?.key === "string" && typeof r?.name === "string",
          )
          .slice(0, MAX_WATCH_ITEMS)
      : [];
  } catch {
    return [];
  }
}

export function writeWatchlist(win: Window, rows: WatchItem[]): boolean {
  try {
    win.localStorage.setItem(
      WATCH_STORAGE_KEY,
      JSON.stringify(rows.slice(0, MAX_WATCH_ITEMS)),
    );
    return true;
  } catch {
    return false;
  }
}

export function toggleWatchItem(
  rows: WatchItem[],
  item: WatchItem,
): WatchItem[] {
  const exists = rows.some((r) => r.key === item.key);
  if (exists) return rows.filter((r) => r.key !== item.key);
  return [...rows.filter((r) => r.key !== item.key), item].slice(
    -MAX_WATCH_ITEMS,
  );
}
