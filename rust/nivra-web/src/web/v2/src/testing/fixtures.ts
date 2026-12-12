// Test-only: the dev server's deterministic trading day as an in-memory fetch.
import {
  agentAt,
  alertsAt,
  chainAt,
  createMockData,
  healthAt,
  instrumentsAt,
  metaFor,
  projections,
  replayExampleResult,
  researchAt,
  researchFilesAt,
  selectionAt,
  seriesAt,
  sessionsAt,
  transcriptAt,
} from "../../scripts/mock-data";
import type { Fetch } from "../types";

export const TOKEN = "a".repeat(64);
type Body = Record<string, unknown>;
export interface FixtureOptions {
  /** Replace or extend a route's body before it is served. */
  patch?: Partial<Record<string, (body: Body) => Body>>;
  /** Answer every request with this status, such as 401. */
  status?: number;
}

export function fixtureFetch(options: FixtureOptions = {}): Fetch {
  const data = createMockData();
  const now = data.startNowMs;
  const wall = now;
  return async (input: string, init?: RequestInit) => {
    const url = new URL(input, "http://localhost");
    const route = url.pathname.replace(/^\/api\/v1\//, "");
    const q = url.searchParams;
    const num = (k: string) => (q.has(k) ? Number(q.get(k)) : undefined);
    if (options.status)
      return new Response(
        JSON.stringify({ v: 1, error: "authentication_required" }),
        { status: options.status },
      );
    let body: unknown;
    switch (route) {
      case "meta":
        body = metaFor(data);
        break;
      case "summary":
        body = projections.summary(data, now, wall);
        break;
      case "portfolio":
        body = projections.portfolio(data, now);
        break;
      case "fills":
        body = projections.fills(data, now, 0, num("limit"));
        break;
      case "plans":
        body = projections.plans(data, now);
        break;
      case "scanner":
        body = projections.scanner(data, now, q.get("segment") ?? "prospects");
        break;
      case "sessions":
        body = sessionsAt(data, now);
        break;
      case "health":
        body = healthAt(data, now, wall);
        break;
      case "alerts":
        body = alertsAt(data, now);
        break;
      case "agent":
        body = agentAt(data, now, num("limit") ?? 50, 0);
        break;
      case "agent/transcript":
        body = transcriptAt(data, now, {
          lane: q.get("lane") ?? "",
          cursor: 0,
          limit: num("limit") ?? 20,
        });
        break;
      case "series":
        body = seriesAt(data, now, {
          kind: q.get("kind") ?? undefined,
          instrument: q.get("instrument") ?? undefined,
          from: num("from"),
          to: num("to"),
          limit: num("limit"),
        });
        break;
      case "instruments":
        body = instrumentsAt(data, now, {
          scope: q.get("scope") ?? undefined,
          market_segment: q.get("market_segment") ?? undefined,
          kind: q.get("kind") ?? undefined,
          q: q.get("q") ?? undefined,
          limit: num("limit"),
        });
        break;
      case "instruments/chain":
        body = chainAt(data, now, {
          underlying_key: q.get("underlying_key") ?? undefined,
          expiry_ms: num("expiry_ms"),
        });
        break;
      case "backtest/example":
        body = data.example;
        break;
      case "research/progress":
        body = { nights: [], jobs: {} };
        break;
      case "qualification":
      case "scoreboard":
      case "desk-decisions":
      case "sleeves/performance":
        body = { rows: [], sessions: [], next: null };
        break;
      case "research":
        body = researchAt(data, now);
        break;
      case "selection":
        body = selectionAt(data, now, num("limit") ?? 50, num("cursor") ?? 0);
        break;
      case "research/files":
        body = researchFilesAt(q.get("path") ?? "");
        if (!body)
          return new Response(
            JSON.stringify({ v: 1, error: "research_path_not_found" }),
            { status: 404 },
          );
        break;
      case "backtest":
        body = init?.method === "POST" ? replayExampleResult(data) : null;
        break;
      default:
        return new Response(JSON.stringify({ v: 1, error: "not_found" }), {
          status: 404,
        });
    }
    const patched = options.patch?.[route]?.(body as Body) ?? body;
    return new Response(JSON.stringify(patched), {
      headers: { "Content-Type": "application/json" },
    });
  };
}

/** Make meta and summary agree on live mode. Display fixture only. */
export const LIVE_PATCH: FixtureOptions["patch"] = {
  meta: (b) => ({
    ...b,
    mode: "live",
    paper_only: false,
    live_enabled: true,
    broker: { data: "upstox", orders: "upstox" },
  }),
  summary: (b) => ({
    ...b,
    mode: "live",
    paper_only: false,
    live_enabled: true,
    broker: { data: "upstox", orders: "upstox" },
  }),
};
