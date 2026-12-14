import type {
  Fetch,
  Query,
  MetaResponse,
  SummaryResponse,
  PortfolioResponse,
  FillsResponse,
  PlansResponse,
  ScannerResponse,
  InstrumentCatalogResponse,
  ContractChainResponse,
  SessionsResponse,
  HealthResponse,
  AlertsResponse,
  ResearchFile,
  ResearchResponse,
  SeriesResponse,
  ReplayExample,
  ReplayInput,
  ReplayResponse,
  AgentResponse,
  AgentTranscript,
  SelectionResponse,
} from "./types";
// Authenticated JSON/text reads with ETag revalidation. No mutations exist here.
export class ApiError extends Error {
  code: string;
  status: number;
  constructor(code: string, status: number) {
    super(code);
    this.name = "ApiError";
    this.code = code;
    this.status = status;
  }
}

function query(parameters?: Query) {
  const parts = [];
  for (const [key, value] of Object.entries(parameters || {})) {
    if (value === null || value === undefined || value === "") continue;
    parts.push(
      `${encodeURIComponent(key)}=${encodeURIComponent(String(value))}`,
    );
  }
  return parts.length ? `?${parts.join("&")}` : "";
}

export interface ApiOptions {
  fetchImpl: Fetch;
  getToken: () => string;
  onUnauthorized?: () => void;
}
const MAX_CACHE_ENTRIES = 64;

export function createApi({ fetchImpl, getToken, onUnauthorized }: ApiOptions) {
  const cache = new Map<string, { etag: string | null; body: unknown }>();
  let generation = 0;

  function cacheSet(
    path: string,
    entry: { etag: string | null; body: unknown },
  ) {
    if (cache.has(path)) cache.delete(path);
    else if (cache.size >= MAX_CACHE_ENTRIES) {
      const oldest = cache.keys().next().value;
      if (oldest !== undefined) cache.delete(oldest);
    }
    cache.set(path, entry);
  }

  async function get<T>(path: string): Promise<T> {
    const requestGeneration = generation;
    const headers: Record<string, string> = {};
    const token = getToken();
    if (token) headers.Authorization = `Bearer ${token}`;
    const cached = cache.get(path);
    if (cached?.etag) headers["If-None-Match"] = cached.etag;
    const response = await fetchImpl(path, {
      method: "GET",
      headers,
      cache: "no-store",
    });
    if (token !== getToken() || requestGeneration !== generation)
      throw new ApiError("session_changed", 0);
    if (response.status === 401) {
      onUnauthorized?.();
      throw new ApiError("authentication_required", 401);
    }
    let body = cached?.body;
    if (response.status !== 304) {
      body = await response.json();
    }
    if (!response.ok && response.status !== 304) {
      throw new ApiError(
        responseError(body, "request_failed"),
        response.status,
      );
    }
    if (token !== getToken() || requestGeneration !== generation)
      throw new ApiError("session_changed", 0);
    const etag = response.headers?.get?.("etag") || cached?.etag || null;
    if (response.status !== 304 || !cached) cacheSet(path, { etag, body });
    else cacheSet(path, cached);
    return body as T;
  }

  return {
    meta: () => get<MetaResponse>("/api/v1/meta"),
    summary: () => get<SummaryResponse>("/api/v1/summary"),
    portfolio: () => get<PortfolioResponse>("/api/v1/portfolio"),
    fills: (parameters?: Query) =>
      get<FillsResponse>("/api/v1/fills" + query(parameters)),
    plans: (parameters?: Query) =>
      get<PlansResponse>("/api/v1/plans" + query(parameters)),
    scanner: (parameters?: Query) =>
      get<ScannerResponse>("/api/v1/scanner" + query(parameters)),
    instruments: (parameters?: Query) =>
      get<InstrumentCatalogResponse>("/api/v1/instruments" + query(parameters)),
    instrumentChain: (parameters: Query) =>
      get<ContractChainResponse>(
        "/api/v1/instruments/chain" + query(parameters),
      ),
    sessions: (parameters?: Query) =>
      get<SessionsResponse>("/api/v1/sessions" + query(parameters)),
    health: () => get<HealthResponse>("/api/v1/health"),
    alerts: (parameters?: Query) =>
      get<AlertsResponse>("/api/v1/alerts" + query(parameters)),
    agent: (parameters?: Query) =>
      get<AgentResponse>("/api/v1/agent" + query(parameters)),
    agentTranscriptPath: (parameters: Query) =>
      "/api/v1/agent/transcript" + query(parameters),
    agentTranscript: (parameters: Query) =>
      get<AgentTranscript>("/api/v1/agent/transcript" + query(parameters)),
    peek: <T>(path: string): { etag: string | null; body: T } | null => {
      const entry = cache.get(path);
      return entry ? { etag: entry.etag, body: entry.body as T } : null;
    },
    prime: (path: string, etag: string | null, body: unknown) => {
      if (!cache.has(path) && getToken()) cacheSet(path, { etag, body });
    },
    performance: () =>
      get<import("./types").ResultRows<import("./types").PerformanceRow>>(
        "/api/v1/sleeves/performance",
      ),
    decisions: () =>
      get<import("./types").ResultRows<import("./types").DeskResult>>(
        "/api/v1/desk-decisions",
      ),
    progress: () =>
      get<import("./types").Progress>("/api/v1/research/progress"),
    qualification: () => get<import("./types").Board>("/api/v1/qualification"),
    scoreboard: (q: Query) =>
      get<import("./types").Board>("/api/v1/scoreboard" + query(q)),
    research: () => get<ResearchResponse>("/api/v1/research"),
    selection: (parameters?: Query) =>
      get<SelectionResponse>("/api/v1/selection" + query(parameters)),
    researchFiles: (path: string) =>
      get<ResearchFile>("/api/v1/research/files" + query({ path })),
    series: (parameters?: Query) =>
      get<SeriesResponse>("/api/v1/series" + query(parameters)),
    example: () => get<ReplayExample>("/api/v1/backtest/example"),
    replay: async (input: ReplayInput): Promise<ReplayResponse> => {
      const requestGeneration = generation;
      const token = getToken();
      const response = await fetchImpl("/api/v1/backtest", {
        method: "POST",
        cache: "no-store",
        headers: {
          Authorization: `Bearer ${token}`,
          "Content-Type": "application/json",
        },
        body: JSON.stringify(input),
      });
      if (token !== getToken() || requestGeneration !== generation)
        throw new ApiError("session_changed", 0);
      if (response.status === 401) onUnauthorized?.();
      const body: unknown = await response.json();
      if (token !== getToken() || requestGeneration !== generation)
        throw new ApiError("session_changed", 0);
      if (!response.ok)
        throw new ApiError(
          responseError(body, "replay_unavailable"),
          response.status,
        );
      return body as ReplayResponse;
    },
    clear: () => {
      generation++;
      cache.clear();
    },
  };
}

function responseError(body: unknown, fallback: string): string {
  return body !== null &&
    typeof body === "object" &&
    "error" in body &&
    typeof body.error === "string"
    ? body.error
    : fallback;
}
export type Api = ReturnType<typeof createApi>;
