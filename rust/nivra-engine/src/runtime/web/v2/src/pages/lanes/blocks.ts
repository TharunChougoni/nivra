// Pure shaping of a lane transcript for the chat view. No rendering here.
import type {
  StreamEvent,
  TranscriptExchange,
  TranscriptItem,
} from "../../types";
import { numeric } from "../../data";

type Tool = Extract<TranscriptItem, { kind: "tool" }>;
export type Block =
  | { kind: "tools"; calls: Tool[] }
  | { kind: "thinking"; text: string }
  | { kind: "text"; text: string }
  | { kind: "error"; text: string }
  | { kind: "note"; text: string };

/** Consecutive tool calls fold into one block; everything else stays in order. */
export function blocksOf(items: TranscriptItem[]): Block[] {
  const out: Block[] = [];
  for (const item of items) {
    if (item.kind === "tool") {
      const last = out.at(-1);
      if (last?.kind === "tools") last.calls.push(item);
      else out.push({ kind: "tools", calls: [item] });
    } else out.push({ kind: item.kind, text: item.text } as Block);
  }
  return out;
}

/**
 * A finished exchange shows its last answer and folds the work before it
 * under "Worked for"; an unfinished one shows everything.
 */
export function splitWork(
  exchange: Pick<TranscriptExchange, "complete" | "items">,
) {
  const blocks = blocksOf(exchange.items ?? []);
  if (!exchange.complete) return { work: blocks, answer: [] as Block[] };
  let last = -1;
  blocks.forEach((b, i) => {
    if (b.kind === "text") last = i;
  });
  if (last < 0) return { work: blocks, answer: [] as Block[] };
  return { work: blocks.slice(0, last), answer: blocks.slice(last) };
}

/** The brief as prose plus a fenced code block from its first JSON line. */
export function briefMarkdown(text: string): string {
  const lines = text.replace(/^\s*Brief:\s*\n?/i, "").split("\n");
  const at = lines.findIndex((l) => /^\s*[{[]/.test(l));
  if (at < 0) return text;
  const prose = lines.slice(0, at).join("\n").trim();
  const code = lines.slice(at).join("\n").replace(/```/g, "'''");
  return `${prose ? prose + "\n\n" : ""}\`\`\`json\n${code}\n\`\`\``;
}

export interface LiveRun {
  run: string;
  lane: string | null;
  model: string | null;
  startedAt: number | null;
  ended: boolean;
  outcome: string | null;
  steps: (
    | { kind: "text"; text: string }
    | {
        kind: "tool";
        tool: string;
        status: string | null;
        duration: number | null;
      }
  )[];
}

/** Runs announced on the event stream, newest first. Display evidence only. */
export function liveRuns(events: StreamEvent[]): LiveRun[] {
  const runs = new Map<string, LiveRun>();
  for (const event of events) {
    const e = event as StreamEvent & Record<string, unknown>;
    const id = String(e.run ?? e.archive_run ?? "");
    if (!id) continue;
    const run =
      runs.get(id) ??
      ({
        run: id,
        lane: null,
        model: null,
        startedAt: null,
        ended: false,
        outcome: null,
        steps: [],
      } as LiveRun);
    if (e.kind === "run_started") {
      run.lane = typeof e.role === "string" ? e.role : null;
      run.model = typeof e.model === "string" ? e.model : null;
      run.startedAt = numeric(e.at_ms);
    } else if (e.kind === "run_ended") {
      run.ended = true;
      run.outcome = typeof e.outcome === "string" ? e.outcome : null;
    } else if (typeof e.text === "string") {
      if (e.text) run.steps.push({ kind: "text", text: String(e.text) });
    } else if (typeof e.tool === "string") {
      const status = typeof e.status === "string" ? e.status : null;
      const existing = [...run.steps]
        .reverse()
        .find(
          (s) =>
            s.kind === "tool" && s.tool === e.tool && s.status === "running",
        );
      if (existing && existing.kind === "tool") {
        existing.status = status;
        existing.duration = numeric(e.duration_ms);
      } else
        run.steps.push({
          kind: "tool",
          tool: e.tool,
          status,
          duration: numeric(e.duration_ms),
        });
    }
    runs.set(id, run);
  }
  return [...runs.values()].reverse();
}

export type JsonValue =
  null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

/**
 * A brief split into any prose before it and its JSON body. `json` is null
 * when the body does not parse, for example when the server shortened it.
 */
export function parseBrief(text: string): {
  prose: string;
  json: JsonValue[] | { [key: string]: JsonValue } | null;
  raw: string;
} {
  const lines = text.replace(/^\s*Brief:\s*\n?/i, "").split("\n");
  const at = lines.findIndex((l) => /^\s*[{[]/.test(l));
  if (at < 0) return { prose: text, json: null, raw: "" };
  const prose = lines.slice(0, at).join("\n").trim();
  const raw = lines.slice(at).join("\n").trim();
  try {
    const value = JSON.parse(raw) as JsonValue;
    return value !== null && typeof value === "object"
      ? { prose, json: value, raw }
      : { prose, json: null, raw };
  } catch {
    return { prose, json: null, raw };
  }
}
