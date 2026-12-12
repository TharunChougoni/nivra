import type { Point } from "./types";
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
