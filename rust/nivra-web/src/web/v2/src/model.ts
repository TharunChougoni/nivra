// Domain models for the redesigned workspace. Pure functions over recorded
// projections: nothing here fetches, guesses or fills in a missing value.
import type {
  AgentResponse,
  ControllerLiveness,
  AgentTurn,
  Fill,
  Instrument,
  MetaResponse,
  PlansResponse,
  Point,
  Position,
  RiskLatch,
  ScannerRow,
  SummaryResponse,
  WorkspaceState,
} from "./types";
import { count, executionText, numeric } from "./data";
import { isCheckpoint } from "./series";
import { validTimestampMs } from "./operational";

// ----------------------------------------------------------- condition
type Issue = WorkspaceState["issues"][number];
/** The one workspace-wide state the chrome explains, highest precedence first. */
export type Condition =
  | { kind: "stalled"; lastUpdateMs: number | null }
  | { kind: "starting" }
  | { kind: "halted"; stopped: boolean; reason: string | null }
  | { kind: "research"; detached: Issue[] }
  | { kind: "closed" }
  | { kind: "reducing"; latch: RiskLatch | null }
  | { kind: "degraded"; missing: Issue[] }
  | { kind: "nominal" };
export function conditionOf(
  state: Pick<
    WorkspaceState,
    "summary" | "issues" | "snapshotState" | "stalled"
  >,
): Condition {
  const s = state.summary,
    phase = s?.state?.phase;
  // A stalled controller makes every other state on the page a past one.
  if (state.stalled) return { kind: "stalled", ...state.stalled };
  if (s?.status === "starting" || phase === "starting")
    return { kind: "starting" };
  if (s?.state?.halted || s?.state?.stopped || s?.risk?.mode === "halted")
    return {
      kind: "halted",
      stopped: !s.state?.halted && s?.risk?.mode !== "halted",
      reason: s.state?.stop_classification ?? null,
    };
  if (s?.status === "research_only" || phase === "research_only")
    return { kind: "research", detached: state.issues };
  if (s?.state?.closed) return { kind: "closed" };
  if (s?.risk?.mode === "reducing")
    return { kind: "reducing", latch: s.risk.latches?.[0] ?? null };
  if (state.snapshotState === "unavailable")
    return { kind: "degraded", missing: state.issues };
  return { kind: "nominal" };
}

/**
 * Whether a direct read shows the controller loop has stopped updating. Only
 * the server's liveness verdict decides it; the browser clock never does.
 */
export function stalledController(
  summary: Pick<SummaryResponse, "as_of_ms"> | null,
  liveness: ControllerLiveness | null,
): WorkspaceState["stalled"] {
  if (liveness?.status !== "stale") return null;
  return {
    lastUpdateMs:
      validTimestampMs(liveness.last_completed_at_ms) ??
      validTimestampMs(summary?.as_of_ms),
  };
}

// ---------------------------------------------------------------- mode
export type Mode =
  | { kind: "paper" }
  | { kind: "live"; orderBroker: string; account: string }
  | { kind: "unknown" };

type ModeClaim = "paper" | "live" | "none" | "conflict";
function claimOf(
  source?: Pick<MetaResponse, "mode" | "paper_only" | "live_enabled"> | null,
): ModeClaim {
  if (!source) return "none";
  const live = source.mode === "live" || source.live_enabled === true;
  const paper = source.mode === "paper" || source.paper_only === true;
  if (live && paper) return "conflict";
  if (live) return "live";
  if (paper) return "paper";
  return "none";
}
/** The one source for mode chrome. Missing or contradictory evidence is `unknown`. */
export function modeOf(
  meta: MetaResponse | null | undefined,
  summary?: SummaryResponse | null,
): Mode {
  const claims = [claimOf(meta), claimOf(summary)].filter((v) => v !== "none");
  if (!claims.length || claims.includes("conflict")) return { kind: "unknown" };
  if (claims.some((v) => v !== claims[0])) return { kind: "unknown" };
  if (claims[0] === "paper") return { kind: "paper" };
  return {
    kind: "live",
    orderBroker:
      meta?.broker?.orders || summary?.broker?.orders || "Not reported",
    account: meta?.account || summary?.account || "Not reported",
  };
}

// ------------------------------------------------------- instrument label
export type InstrumentKind =
  "index" | "cash" | "etf" | "future" | "call" | "put" | "unknown";
const KIND_ALIASES: Record<string, InstrumentKind> = {
  index: "index",
  cash: "cash",
  etf: "etf",
  future: "future",
  fut: "future",
  call: "call",
  ce: "call",
  put: "put",
  pe: "put",
};
const MONTHS = [
  "JAN",
  "FEB",
  "MAR",
  "APR",
  "MAY",
  "JUN",
  "JUL",
  "AUG",
  "SEP",
  "OCT",
  "NOV",
  "DEC",
];
export interface InstrumentRecord extends Pick<
  Instrument,
  "key" | "symbol" | "kind" | "underlying" | "expiry" | "strike"
> {
  // Catalog rows record these under other names.
  instrument_key?: string | null;
  underlying_symbol?: string | null;
  expiry_ms?: number | null;
  instrument_type?: string | null;
}
function expiryLabel(rec: InstrumentRecord): string | undefined {
  const text = typeof rec.expiry === "string" ? rec.expiry.trim() : "";
  const iso = /^(\d{4})-(\d{2})-(\d{2})/.exec(text);
  if (iso) return iso[3] + MONTHS[Number(iso[2]) - 1];
  const ms = numeric(rec.expiry_ms);
  if (ms !== null && ms > 0) {
    // Exchange dates are IST calendar dates.
    const d = new Date(ms + 5.5 * 3_600_000);
    return String(d.getUTCDate()).padStart(2, "0") + MONTHS[d.getUTCMonth()];
  }
  return text || undefined;
}
function strikeLabel(rec: InstrumentRecord): string | undefined {
  const value = numeric(rec.strike);
  if (value === null) return undefined;
  return Number.isInteger(value) ? String(value) : String(rec.strike);
}
export function instrumentLabel(rec?: InstrumentRecord | null): {
  primary: string;
  kind: InstrumentKind;
  expiry?: string;
  strike?: string;
} {
  const rawKind = String(rec?.kind ?? rec?.instrument_type ?? "")
    .trim()
    .toLowerCase();
  const kind = KIND_ALIASES[rawKind] ?? "unknown";
  const fallback =
    rec?.symbol || rec?.key || rec?.instrument_key || "Unknown instrument";
  const expiry = expiryLabel(rec ?? {});
  const strike = strikeLabel(rec ?? {});
  const derivative = kind === "future" || kind === "call" || kind === "put";
  const underlying = rec?.underlying_symbol?.trim();
  if (!derivative || !underlying)
    return {
      primary: fallback,
      kind,
      ...(derivative && expiry ? { expiry } : {}),
      ...(derivative && strike ? { strike } : {}),
    };
  const suffix = kind === "future" ? "FUT" : kind === "call" ? "CE" : "PE";
  return {
    primary: [
      underlying,
      expiry,
      kind === "future" ? undefined : strike,
      suffix,
    ]
      .filter(Boolean)
      .join(" "),
    kind,
    ...(expiry ? { expiry } : {}),
    ...(strike ? { strike } : {}),
  };
}

// -------------------------------------------------------- order tracks
export type Stage =
  "intent" | "validated" | "submitted" | "acknowledged" | "filled";
export type StageState = "done" | "failed" | "simulated" | "pending" | "absent";
export const STAGES: Stage[] = [
  "intent",
  "validated",
  "submitted",
  "acknowledged",
  "filled",
];
export interface OrderTrack {
  decisionId: string | null;
  instrument: string | null;
  side: "buy" | "sell" | null;
  at_ms: number | null;
  stages: Record<Stage, StageState>;
  outcome: string;
}
const sideOf = (v?: string | null) => {
  const s = String(v ?? "").toLowerCase();
  return s === "buy" || s === "sell" ? s : null;
};
const fillAt = (f: Fill) => numeric(f.at) ?? (Date.parse(String(f.at)) || null);
function track(
  base: Pick<OrderTrack, "decisionId" | "instrument" | "side" | "at_ms">,
  validated: StageState,
  filled: boolean,
  mode: Mode,
  outcome: string,
): OrderTrack {
  const refused = validated === "failed";
  // Submission and ACK are never inferred from the book alone. In paper the
  // deterministic ledger simulates them; live will read real order records.
  const orderStage: StageState = refused
    ? "absent"
    : mode.kind === "paper"
      ? filled
        ? "simulated"
        : "absent"
      : filled
        ? "done"
        : validated === "done"
          ? "pending"
          : "absent";
  return {
    ...base,
    stages: {
      intent: "done",
      validated,
      submitted: orderStage,
      acknowledged: orderStage,
      filled: filled ? "done" : refused ? "absent" : "pending",
    },
    outcome,
  };
}
const ACCEPTED = /^accepted$/i;
/**
 * One track per recorded plan action of the current decision, plus one per
 * fill that no plan action explains. `filled` comes from a fill record only.
 * Newest first; actions without a time lead.
 */
export function orderTracks(
  plans: PlansResponse | null | undefined,
  fills: Fill[] | null | undefined,
  mode: Mode,
): OrderTrack[] {
  const decision = plans?.planner?.decision_id ?? null;
  const execution = Array.isArray(plans?.execution) ? plans.execution : [];
  const pool = [...(fills ?? [])];
  const out: OrderTrack[] = [];
  for (const row of Array.isArray(plans?.actions) ? plans.actions : []) {
    const key = row.action?.instrument_key ?? null;
    const side = sideOf(row.action?.side);
    const reason = row.reason ?? null;
    const validated: StageState = !reason
      ? "pending"
      : ACCEPTED.test(reason)
        ? "done"
        : "failed";
    const at = pool.findIndex(
      (f) =>
        decision !== null &&
        String(f.decision_id) === String(decision) &&
        f.instrument?.key === key &&
        (side === null || f.buy === (side === "buy")),
    );
    const fill = at >= 0 ? pool.splice(at, 1)[0] : null;
    const verdict = executionText(
      execution.find(
        (e) => e.decision_id === decision && e.index === row.index,
      ),
    )?.replace(/^./, (c) => c.toLowerCase());
    out.push(
      track(
        {
          decisionId: decision,
          instrument: key,
          side,
          at_ms: fill ? fillAt(fill) : null,
        },
        validated,
        !!fill,
        mode,
        fill
          ? "filled"
          : validated === "failed"
            ? `rejected · ${reason!.replaceAll("_", " ")}`
            : verdict
              ? verdict
              : validated === "done"
                ? "awaiting execution"
                : "not validated yet",
      ),
    );
  }
  for (const f of pool)
    out.push(
      track(
        {
          decisionId: f.decision_id ?? null,
          instrument: f.instrument?.key ?? null,
          side: f.buy === undefined ? null : f.buy ? "buy" : "sell",
          at_ms: fillAt(f),
        },
        // A fill only exists for an action the deterministic validator passed.
        "done",
        true,
        mode,
        "filled",
      ),
    );
  return out.sort((a, b) => (b.at_ms ?? Infinity) - (a.at_ms ?? Infinity));
}

// ---------------------------------------------------------- lane stats
/** The model lanes, in page order. A lane only an older journal names sorts
 * after them and shows when it has turns. */
export const LANE_ORDER = ["desk", "review", "research"];
export interface LaneStats {
  lane: string;
  /** Turns in the loaded page. Failed, fallbacks and latency come from these. */
  turns: number;
  /** Provider calls from the API usage totals, when reported. */
  calls: number | null;
  failed: number;
  fallbacks: number;
  p50_ms: number | null;
  p95_ms: number | null;
  input: number | null;
  output: number | null;
  cache_read: number | null;
  cost_usd: number | null;
  usage_basis: "api" | "loaded" | null;
  last?: AgentTurn;
}
const FAILED = /fail|error|abort|timeout/i;
export const turnFailed = (t: AgentTurn) =>
  !!t.error || (!!t.status && FAILED.test(t.status));
function percentile(sorted: number[], p: number): number | null {
  if (!sorted.length) return null;
  return sorted[Math.min(sorted.length - 1, Math.ceil(p * sorted.length) - 1)];
}
export function laneStats(
  turns: AgentTurn[] | null | undefined,
  usage?: AgentResponse["usage"],
): LaneStats[] {
  const byLane = new Map<string, AgentTurn[]>(LANE_ORDER.map((l) => [l, []]));
  for (const t of turns ?? []) {
    const list = byLane.get(t.lane) ?? [];
    list.push(t);
    byLane.set(t.lane, list);
  }
  for (const lane of Object.keys(usage?.lanes ?? {}))
    if (!byLane.has(lane)) byLane.set(lane, []);
  const lanes = [...byLane.keys()].sort((a, b) => {
    const left = LANE_ORDER.indexOf(a),
      right = LANE_ORDER.indexOf(b);
    return (
      (left < 0 ? LANE_ORDER.length : left) -
        (right < 0 ? LANE_ORDER.length : right) || a.localeCompare(b)
    );
  });
  return lanes.map((lane) => {
    const rows = byLane.get(lane)!;
    const latencies = rows
      .map((t) => numeric(t.elapsed_ms))
      .filter((v): v is number => v !== null)
      .sort((a, b) => a - b);
    const api = usage?.lanes?.[lane];
    const loadedUsage = rows.filter(
      (t) =>
        t.usage &&
        !(t.trigger?.kind === "autoresearch" && t.trigger?.step === "plan"),
    );
    const sum = (pick: (u: NonNullable<AgentTurn["usage"]>) => unknown) => {
      const values = loadedUsage
        .map((t) => numeric(pick(t.usage!)))
        .filter((v): v is number => v !== null);
      return values.length ? values.reduce((a, b) => a + b, 0) : null;
    };
    const total = (
      pick: (u: NonNullable<AgentTurn["usage"]>) => unknown,
    ): number | null => (api ? numeric(pick(api)) : sum(pick));
    return {
      lane,
      turns: rows.length,
      calls: numeric(api?.calls),
      failed: rows.filter(turnFailed).length,
      fallbacks: rows.filter((t) => !!t.fallback).length,
      p50_ms: percentile(latencies, 0.5),
      p95_ms: percentile(latencies, 0.95),
      input: total((u) => u.input),
      output: total((u) => u.output),
      cache_read: total((u) => u.cache_read),
      cost_usd: total((u) => u.cost_usd),
      usage_basis: api ? "api" : loadedUsage.length ? "loaded" : null,
      last: rows.reduce<AgentTurn | undefined>(
        (best, t) => (!best || (t.at_ms ?? 0) >= (best.at_ms ?? 0) ? t : best),
        undefined,
      ),
    };
  });
}

// ---------------------------------------------------- equity statistics
export interface EquityStats {
  count: number;
  first: Point | null;
  last: Point | null;
  /** Last recorded checkpoint minus the first, both from the plotted series. */
  dayNet: number | null;
  /** Deepest peak-to-trough fall in percent (negative), from recorded points only. */
  maxDrawdownPct: number | null;
  troughAt: number | null;
}
export function equityStats(points: Point[] | null | undefined): EquityStats {
  const valid = (points ?? []).filter(
    (p) => p.value !== null && !p.carried && !p.gap && isCheckpoint(p),
  );
  const first = valid[0] ?? null,
    last = valid.at(-1) ?? null;
  let peak = -Infinity,
    worst = 0,
    trough: number | null = null;
  for (const p of valid) {
    peak = Math.max(peak, p.value!);
    const fall = peak > 0 ? ((p.value! - peak) / peak) * 100 : 0;
    if (fall < worst) {
      worst = fall;
      trough = p.at;
    }
  }
  return {
    count: valid.length,
    first,
    last,
    dayNet: valid.length >= 2 ? last!.value! - first!.value! : null,
    maxDrawdownPct: valid.length >= 2 ? worst : null,
    troughAt: trough,
  };
}

// --------------------------------------------------- instrument index
/** Recorded instrument metadata by key, from every projection that carries it. */
export function instrumentIndex(sources: {
  positions?: Position[];
  fills?: Fill[] | null;
  scanner?: ScannerRow[] | null;
}): Map<string, InstrumentRecord> {
  const index = new Map<string, InstrumentRecord>();
  const add = (key: string | undefined, rec: InstrumentRecord | undefined) => {
    if (key && rec && !index.has(key)) index.set(key, rec);
  };
  for (const p of sources.positions ?? []) add(p.instrument?.key, p.instrument);
  for (const f of sources.fills ?? []) add(f.instrument?.key, f.instrument);
  for (const r of sources.scanner ?? [])
    add(r.instrument_key, {
      ...r.instrument,
      symbol: r.instrument?.symbol ?? r.symbol,
    });
  return index;
}

/** What the loaded lane journal covers. A truncated journal never yields a total. */
export function journalCoverage(agent: AgentResponse | null | undefined) {
  const loaded = agent?.turns?.length ?? 0;
  const truncated = agent?.truncated === true;
  const total = numeric(agent?.total);
  const notLoaded = truncated
    ? (numeric(agent?.rows_not_loaded?.turns) ??
      (total !== null && total > loaded ? total - loaded : null))
    : 0;
  return {
    loaded,
    truncated,
    notLoaded,
    label: truncated
      ? `showing newest ${count(loaded)}; ${notLoaded === null ? "older turns" : count(notLoaded) + " older"} not loaded`
      : null,
  };
}
