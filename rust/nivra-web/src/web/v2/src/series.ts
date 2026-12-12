// The equity chart's live tail and time frame. Pure functions over the recorded
// book and receipt prices.
import type { Point, PortfolioResponse, WorkspaceState } from "./types";
import { appendPoint, finance, istDayStartMs, numeric } from "./data";

const LIVE_SOURCE = "price_batch";
/** NSE opens at 09:15 IST. */
const MARKET_OPEN_MS = (9 * 60 + 15) * 60_000;

/** False for an equity point the browser derived from receipt prices. */
export const isCheckpoint = (point: Point) => point.source !== LIVE_SOURCE;

/**
 * The recorded cash and units at the newest receipt prices. A holding keeps its
 * recorded mark until a newer receipt arrives. Null when no holding has a newer
 * receipt, or when any holding has no price at all.
 */
export function liveEquityPoint(
  portfolio: PortfolioResponse | null,
  quotes: WorkspaceState["quotes"],
): Point | null {
  if (!portfolio) return null;
  const { cash, positions } = finance({ portfolio });
  if (cash === null) return null;
  let value = cash,
    at = 0;
  for (const position of positions) {
    const units = numeric(position.units);
    if (units === null) return null;
    if (units === 0) continue;
    const quote = quotes[position.instrument?.key ?? ""];
    const newer = quote && quote.at > (numeric(position.marked_at) ?? 0);
    const price = newer ? quote.price : numeric(position.mark);
    if (price === null) return null;
    value += units * price;
    if (newer) at = Math.max(at, quote.at);
  }
  return at > 0 ? { at, value, source: LIVE_SOURCE } : null;
}

/**
 * Extend the series with a live point. A second price for the same newest
 * receipt time revises the live tail; it never revises a checkpoint.
 */
export function withLivePoint(points: Point[], live: Point | null): Point[] {
  const last = points.at(-1);
  if (!live || !last || last.at !== live.at || isCheckpoint(last))
    return appendPoint(points, live);
  return last.value === live.value ? points : [...points.slice(0, -1), live];
}

/**
 * Start the session at its first value from 09:15 IST, so a book opened
 * overnight does not squeeze the trading day. Unchanged before the open.
 */
export function fromMarketOpen(
  points: Point[],
  session: string | null | undefined,
): Point[] {
  const day = istDayStartMs(session ?? "");
  if (day === null) return points;
  const first = points.findIndex(
    (point) => point.value !== null && point.at >= day + MARKET_OPEN_MS,
  );
  return first > 0 ? points.slice(first) : points;
}

/** Only the requested sleeve's marks. Keep transport gaps but never substitute
 * the account's equity or stale flag for a missing sleeve. */
export function sleeveCurve(series: Point[], sleeve: string): Point[] {
  const points: Point[] = [];
  for (const row of series) {
    if (!isCheckpoint(row)) continue;
    const sample = row.sleeves?.[sleeve];
    const value = numeric(sample?.equity);
    if (value === null && !points.length) continue;
    points.push({
      at: row.at,
      value,
      marksStale: (sample?.stale_marks ?? 0) > 0,
      gap: row.gap,
      gapTo: row.gapTo,
    });
  }
  return points;
}

/** Restrict bars to the open lot. Never replace its actual fill or final mark
 * with a bar sharing that timestamp. */
export function holdingCurve(
  first: Point,
  bars: Point[],
  last: Point,
  maxGap = 120_000,
): Point[] {
  if (last.at <= first.at) return [first];
  const points = [first];
  for (const next of [
    ...bars.filter((p) => p.at > first.at && p.at < last.at),
    last,
  ]) {
    const previous = points.at(-1)!;
    if (
      previous.value !== null &&
      next.value !== null &&
      next.at - previous.at > maxGap
    ) {
      points.push({
        at: previous.at + 1,
        value: null,
        gap: true,
        gapTo: next.at,
      });
    }
    points.push(next);
  }
  return points;
}

export function rebased(points: Point[], capital: number | null) {
  return points.map((p) => ({
    ...p,
    value:
      capital && p.value !== null
        ? (100 * (p.value - capital)) / capital
        : null,
  }));
}
