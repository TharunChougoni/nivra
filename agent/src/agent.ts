import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import type { Model } from "@earendil-works/pi-ai";
import {
  type AgentSession,
  type AgentSessionEvent,
  type BashSpawnContext,
  type CompactionSettings,
  createAgentSession,
  createBashToolDefinition,
  createExtensionRuntime,
  type ModelRuntime,
  type ResourceDiagnostic,
  type ResourceLoader,
  SessionManager,
  SettingsManager,
  type Skill,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { fallbackReason } from "./fallback.js";
import {
  type Fallback,
  type Inbound,
  type JsonObject,
  type JsonValue,
  type Lane,
  type ModelSpec,
  NATIVE_TOOLS,
  type Outbound,
  PROTOCOL_VERSION,
  type ToolSpec,
  type TurnRequest,
  type TurnStatus,
  type Usage,
} from "./protocol.js";
import { type LoadedLaneSkills, loadLaneSkills } from "./skills.js";

export interface AgentOptions {
  runtime: ModelRuntime;
  promptsDir: string;
  skillsDir?: string;
  workspaceSkillsDir?: string;
  send: (message: Outbound) => void;
  /** Test and fake-provider hook, called before a turn prompts the model. */
  beforeTurn?: (turn: TurnRequest) => void;
}

interface LaneSession {
  date: string;
  dir: string;
  toolsKey: string;
  promptSha256: string;
  session: AgentSession;
  skillsState: { current: LoadedLaneSkills };
  loadSkills: () => LoadedLaneSkills;
}

interface PendingCall {
  resolve: (output: JsonValue) => void;
  reject: (error: Error) => void;
}

interface ActiveTurn {
  request: TurnRequest;
  usage: Usage;
  callIds: Set<string>;
  pending: Map<string, PendingCall>;
  abortReason?: string;
  /** Set once the model returned anything or a tool started; a fallback would then replay work. */
  produced: boolean;
}

/** How the turn's latest attempt failed; `providerAnswered` is false when pi threw before a response. */
interface Failure {
  error: string;
  providerAnswered: boolean;
}

const LANE_PLAYBOOKS: Record<Lane, readonly string[]> = {
  desk: ["pre_open", "schedule", "strategy_health_losing"],
  research: ["request", "after_close", "agenda"],
  review: ["seal"],
};

const MAX_FALLBACK_ERROR_CHARS = 300;

function emptyUsage(): Usage {
  return { input: 0, output: 0, cache_read: 0, cache_write: 0, cost_usd: 0, calls: 0 };
}

function addUsage(total: Usage, usage: { input: number; output: number; cacheRead: number; cacheWrite: number; cost: { total: number } }): void {
  total.input += usage.input;
  total.output += usage.output;
  total.cache_read += usage.cacheRead;
  total.cache_write += usage.cacheWrite;
  total.cost_usd += usage.cost.total;
  total.calls += 1;
}

function toolsKey(turn: TurnRequest): string {
  return createHash("sha256").update(JSON.stringify([turn.tools, turn.native_tools ?? null])).digest("hex");
}

const SHELL_ENV = /^(PATH|LANG|LC_\w+|TZ|TMPDIR|SSL_CERT_(FILE|DIR)|\w*_PROXY|PI_\w+)$/i;

/**
 * The research shell's environment. The agent's own HOME holds pi's auth.json
 * and `pass_env` may name provider keys, so neither reaches a command: HOME is
 * the workspace, where package managers then keep their caches and installs.
 */
function shellContext(context: BashSpawnContext): BashSpawnContext {
  const env = Object.fromEntries(Object.entries(context.env).filter(([name]) => SHELL_ENV.test(name)));
  return { ...context, env: { ...env, HOME: context.cwd } };
}

/** Rust accepts call ids of [A-Za-z0-9_-]{1,128}; provider ids are mapped into that shape. */
function bridgeCallId(raw: string, seen: Set<string>): string {
  const base = raw.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 120) || "call";
  let id = base;
  for (let n = 2; seen.has(id); n++) id = `${base}-${n}`;
  seen.add(id);
  return id;
}

/** pi's built-in reserve: it compacts this many tokens short of the window. */
const PI_RESERVE_TOKENS = 16_384;

/**
 * pi compacts when context exceeds `contextWindow - reserveTokens`. Its default
 * reserve lets a 1M-token model grow to ~1M before compacting, so every call
 * pays for a near-full context. A lane threshold becomes a per-model reserve,
 * so the primary and the fallback both compact at the same size, and the kept
 * recent tail stays a fraction of it.
 */
export function compactionSettings(compactAt: number | undefined, models: Model<string>[]): CompactionSettings {
  const settings: CompactionSettings = { enabled: true };
  if (compactAt === undefined) return settings;
  const keepRecentTokens = Math.max(20_000, Math.floor(compactAt / 5));
  settings.modelOverrides = Object.fromEntries(
    models.map((model) => [
      `${model.provider}/${model.id}`,
      { reserveTokens: Math.max(PI_RESERVE_TOKENS, model.contextWindow - compactAt), keepRecentTokens },
    ]),
  );
  return settings;
}

/**
 * Stable facts first and the trigger last, so a cached prefix survives the most turns.
 * An autonomous research turn's brief is already the whole Markdown prompt, which
 * names its step, so it goes to the model as written.
 */
export function briefText(turn: Pick<TurnRequest, "brief" | "trigger">): string {
  if (turn.trigger.kind === "autoresearch" && typeof turn.brief === "string") return turn.brief;
  const brief = typeof turn.brief === "string" ? turn.brief : JSON.stringify(turn.brief, null, 1);
  return `Brief:\n${brief}\n\nTrigger: ${JSON.stringify(turn.trigger)}`;
}

function usageFields(usage: { input: number; output: number; cacheRead: number; cacheWrite: number; cost: { total: number } }): JsonObject {
  return { input: usage.input, output: usage.output, cache_read: usage.cacheRead, cache_write: usage.cacheWrite, cost_usd: usage.cost.total };
}

interface AgentsFile {
  path: string;
  content: string;
}

function resourceLoader(
  systemPrompt: string,
  agentsFiles: AgentsFile[],
  skillsState: { current: LoadedLaneSkills },
  reloadSkills: () => LoadedLaneSkills,
): ResourceLoader {
  return {
    getExtensions: () => ({ extensions: [], errors: [], runtime: createExtensionRuntime() }),
    getSkills: () => ({ skills: skillsState.current.skills, diagnostics: skillsState.current.diagnostics }),
    getPrompts: () => ({ prompts: [], diagnostics: [] }),
    getThemes: () => ({ themes: [], diagnostics: [] }),
    getAgentsFiles: () => ({ agentsFiles }),
    getSystemPrompt: () => systemPrompt,
    getSystemPromptSource: () => undefined,
    getAppendSystemPrompt: () => [],
    getAppendSystemPromptSources: () => [],
    extendResources: () => {},
    reload: async () => {
      skillsState.current = reloadSkills();
    },
  };
}

/**
 * Runs one lane turn at a time on pi. A bridged tool is a Rust tool: the agent
 * only forwards the call and returns Rust's answer. pi's own coding tools are
 * enabled only for a research turn that carries `native_tools`.
 */
export class LaneAgent {
  private readonly sessions = new Map<Lane, LaneSession>();
  private active: ActiveTurn | undefined;

  constructor(private readonly options: AgentOptions) {}

  handle(message: Inbound): void {
    switch (message.type) {
      case "turn":
        void this.runTurn(message);
        return;
      case "tool_result": {
        const pending = this.active?.request.id === message.turn_id ? this.active.pending.get(message.call_id) : undefined;
        if (!pending) {
          this.send({ v: PROTOCOL_VERSION, type: "error", error: `agent_tool_result_unknown:${message.call_id}` });
          return;
        }
        this.active?.pending.delete(message.call_id);
        if (message.ok) pending.resolve(message.output ?? null);
        else pending.reject(new Error(message.error ?? "tool_failed"));
        return;
      }
      case "abort":
        if (this.active?.request.id === message.turn_id) {
          this.active.abortReason = message.reason;
          for (const pending of this.active.pending.values()) pending.reject(new Error(`aborted:${message.reason}`));
          this.active.pending.clear();
          void this.sessions.get(this.active.request.lane)?.session.abort();
        }
        return;
      case "shutdown":
        this.dispose();
        return;
    }
  }

  dispose(): void {
    for (const lane of this.sessions.values()) lane.session.dispose();
    this.sessions.clear();
  }

  /** Session file of a lane, for tests and diagnostics. */
  sessionFile(lane: Lane): string | undefined {
    return this.sessions.get(lane)?.session.sessionFile;
  }

  activeToolNames(lane: Lane): string[] {
    return this.sessions.get(lane)?.session.getActiveToolNames() ?? [];
  }

  /** The lane's current model context, for tests and diagnostics. */
  contextMessages(lane: Lane): AgentSession["messages"] {
    return this.sessions.get(lane)?.session.messages ?? [];
  }

  /** Loaded skills for a lane, for tests and diagnostics. */
  loadedSkills(lane: Lane): Skill[] {
    return this.sessions.get(lane)?.skillsState.current.skills ?? [];
  }

  /** Skill validation diagnostics for a lane, for tests and diagnostics. */
  skillDiagnostics(lane: Lane): ResourceDiagnostic[] {
    return this.sessions.get(lane)?.skillsState.current.diagnostics ?? [];
  }

  /** Effective system prompt of a lane's active session, for tests. */
  systemPrompt(lane: Lane): string | undefined {
    return this.sessions.get(lane)?.session.systemPrompt;
  }

  private send(message: Outbound): void {
    this.options.send(message);
  }

  private agentsFiles(lane: Lane, cwd: string | undefined): AgentsFile[] {
    if (lane !== "research") return [];
    const candidates = [join(this.options.promptsDir, "AGENTS.md")];
    if (cwd) {
      const local = join(cwd, "AGENTS.md");
      if (!candidates.includes(local)) candidates.push(local);
    }
    const files: AgentsFile[] = [];
    for (const file of candidates) {
      if (!existsSync(file)) continue;
      const content = readFileSync(file, "utf8").trim();
      if (content.length > 0) files.push({ path: file, content });
    }
    return files;
  }

  private prompt(lane: Lane, cwd?: string): { text: string; agentsFiles: AgentsFile[]; sha256: string } {
    const sections = [readFileSync(join(this.options.promptsDir, `${lane}.md`), "utf8").trim()];
    const tasksDir = join(this.options.promptsDir, "tasks");
    const loaded: string[] = [];
    for (const name of LANE_PLAYBOOKS[lane]) {
      const file = join(tasksDir, `${name}.md`);
      if (existsSync(file)) {
        loaded.push(`### Playbook: ${name}\n\n${readFileSync(file, "utf8").trim()}`);
      }
    }
    if (loaded.length > 0) {
      sections.push(
        `## Trigger playbooks\n\nEach turn brief lists \`playbooks\` by name. Follow the matching section(s) below.\n\n${loaded.join("\n\n---\n\n")}`,
      );
    }
    const text = `${sections.join("\n\n")}\n`;
    const agentsFiles = this.agentsFiles(lane, cwd);
    const hash = createHash("sha256").update(text);
    for (const file of agentsFiles) {
      hash.update("\0agents\0").update(file.path).update("\0").update(file.content);
    }
    return { text, agentsFiles, sha256: hash.digest("hex") };
  }

  private bridgeTool(spec: ToolSpec): ToolDefinition {
    return {
      name: spec.name,
      label: spec.name,
      description: spec.description,
      // Rust publishes JSON Schema; TypeBox schemas are JSON Schema, so pi validates it as is.
      parameters: spec.parameters as unknown as ToolDefinition["parameters"],
      executionMode: "sequential",
      execute: async (toolCallId, params) => {
        const turn = this.active;
        if (!turn) throw new Error("agent_turn_missing");
        // Rust resolves every read, absolute skill locations included.
        const args = (params ?? {}) as JsonValue;
        const callId = bridgeCallId(toolCallId, turn.callIds);
        const output = await new Promise<JsonValue>((resolve, reject) => {
          turn.pending.set(callId, { resolve, reject });
          this.send({
            v: PROTOCOL_VERSION,
            type: "tool_call",
            turn_id: turn.request.id,
            call_id: callId,
            name: spec.name,
            args,
          });
        });
        return { content: [{ type: "text", text: JSON.stringify(output) }], details: undefined };
      },
    };
  }

  private async laneSession(
    turn: TurnRequest,
    model: Model<string>,
    fallback: Model<string> | undefined,
    prompt: { text: string; agentsFiles: AgentsFile[]; sha256: string },
  ): Promise<LaneSession> {
    const key = toolsKey(turn);
    const current = this.sessions.get(turn.lane);
    // A lane's slot is its session date and directory. Rust passes a date-scoped
    // directory, so a restarted agent resumes this slot's session below.
    const slot = current !== undefined && current.date === turn.session.date && current.dir === turn.session.dir;
    if (slot && current.toolsKey === key && current.promptSha256 === prompt.sha256) {
      const nextSkills = current.loadSkills();
      const changed = nextSkills.signature !== current.skillsState.current.signature;
      current.skillsState.current = nextSkills;
      if (changed) await current.session.reload();
      return current;
    }
    // A changed tool set or edited prompt reopens the slot's file. A new date in
    // a shared directory starts fresh; a different directory (plan vs goal)
    // resumes that directory's existing session, if any.
    const file = slot ? current.session.sessionFile : undefined;
    const sharedDirNewDate = current !== undefined && current.dir === turn.session.dir && current.date !== turn.session.date;
    current?.session.dispose();
    this.sessions.delete(turn.lane);
    mkdirSync(turn.session.dir, { recursive: true, mode: 0o700 });
    const cwd = turn.native_tools?.cwd ?? turn.session.dir;
    const sessionManager = file
      ? SessionManager.open(file, turn.session.dir, cwd)
      : sharedDirNewDate
        ? SessionManager.create(cwd, turn.session.dir)
        : SessionManager.continueRecent(cwd, turn.session.dir);
    // Rust names the lane's workspace skills: the persistent research workspace
    // for research, the book's workspace for every other lane.
    const workspaceSkillsDir = turn.session.skills_dir ?? this.options.workspaceSkillsDir;
    const reloadSkills = () =>
      loadLaneSkills({
        ...(this.options.skillsDir ? { defaultSkillsDir: this.options.skillsDir } : {}),
        ...(workspaceSkillsDir ? { workspaceSkillsDir } : {}),
      });
    const skillsState = { current: reloadSkills() };
    // The enable list and the bridged definitions come from the turn's one tool
    // list; `parseInbound` refused any bridged name that a native tool owns.
    const bridged = turn.tools.map((tool) => this.bridgeTool(tool));
    const native = turn.native_tools ? NATIVE_TOOLS : [];
    const customTools = turn.native_tools
      ? [...bridged, createBashToolDefinition(cwd, { spawnHook: shellContext }) as unknown as ToolDefinition]
      : bridged;
    const { session } = await createAgentSession({
      cwd,
      agentDir: turn.session.dir,
      model,
      thinkingLevel: turn.model.thinking ?? "medium",
      modelRuntime: this.options.runtime,
      resourceLoader: resourceLoader(prompt.text, prompt.agentsFiles, skillsState, reloadSkills),
      tools: [...native, ...turn.tools.map((tool) => tool.name)],
      customTools,
      sessionManager,
      settingsManager: SettingsManager.inMemory({
        compaction: compactionSettings(turn.compact_at_tokens, fallback ? [model, fallback] : [model]),
        retry: { enabled: true, maxRetries: 2 },
      }),
    });
    const laneSession: LaneSession = {
      date: turn.session.date,
      dir: turn.session.dir,
      toolsKey: key,
      promptSha256: prompt.sha256,
      session,
      skillsState,
      loadSkills: reloadSkills,
    };
    this.sessions.set(turn.lane, laneSession);
    return laneSession;
  }

  private event(turn: ActiveTurn, event: AgentSessionEvent): void {
    const emit = (fields: JsonObject) => this.send({ v: PROTOCOL_VERSION, type: "event", turn_id: turn.request.id, event: fields });
    switch (event.type) {
      case "message_end": {
        const message = event.message;
        if (message.role !== "assistant") return;
        addUsage(turn.usage, message.usage);
        if (message.stopReason !== "error" || message.content.length > 0) turn.produced = true;
        const text = message.content.flatMap((part) => (part.type === "text" ? [part.text] : [])).join("");
        const toolCalls = message.content.flatMap((part) => (part.type === "toolCall" ? [{ id: part.id, name: part.name }] : []));
        emit({
          kind: "message",
          stop_reason: message.stopReason,
          text,
          tool_calls: toolCalls,
          provider: message.provider,
          model: message.model,
          usage: { ...usageFields(message.usage), reasoning: message.usage.reasoning ?? null },
          error: message.errorMessage ?? null,
        });
        return;
      }
      case "tool_execution_start":
        turn.produced = true;
        emit({ kind: "tool_start", pi_call_id: event.toolCallId, name: event.toolName, args: (event.args ?? null) as JsonValue });
        return;
      case "tool_execution_end":
        emit({
          kind: "tool_end",
          pi_call_id: event.toolCallId,
          name: event.toolName,
          is_error: event.isError,
          duration_ms: event.durationMs ?? null,
          // Rust never sees a native call, so it journals the call from this event.
          native: turn.request.native_tools !== undefined && NATIVE_TOOLS.includes(event.toolName),
        });
        return;
      case "compaction_start":
        emit({ kind: "compaction_start", reason: event.reason });
        return;
      case "compaction_end":
        if (event.result?.usage) addUsage(turn.usage, event.result.usage);
        emit({
          kind: "compaction_end",
          reason: event.reason,
          aborted: event.aborted,
          will_retry: event.willRetry,
          tokens_before: event.result?.tokensBefore ?? null,
          tokens_after: event.result?.estimatedTokensAfter ?? null,
          // Rust charges this to the lane even if the agent dies before turn_result.
          usage: event.result?.usage ? usageFields(event.result.usage) : null,
          error: event.errorMessage ?? null,
        });
        return;
      case "auto_retry_start":
        emit({ kind: "retry_start", attempt: event.attempt, max_attempts: event.maxAttempts, delay_ms: event.delayMs, error: event.errorMessage });
        return;
      case "auto_retry_end":
        emit({ kind: "retry_end", success: event.success, attempt: event.attempt, error: event.finalError ?? null });
        return;
      default:
        return;
    }
  }

  /** One prompt of the brief; the failure, if the turn ended in a provider error or pi threw. */
  private async attempt(session: AgentSession, request: TurnRequest): Promise<Failure | undefined> {
    try {
      await session.prompt(briefText(request));
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error), providerAnswered: false };
    }
    const last = session.messages.findLast((message) => message.role === "assistant");
    return last?.role === "assistant" && last.stopReason === "error"
      ? { error: last.errorMessage ?? "provider_error", providerAnswered: true }
      : undefined;
  }

  /**
   * Return the lane's context to where it stood before this turn's brief. The
   * failed attempt stays in the session file as an abandoned branch.
   */
  private async rewind(session: AgentSession, leaf: string | null): Promise<void> {
    const branch = session.sessionManager.getBranch();
    const start = leaf === null ? 0 : branch.findIndex((entry) => entry.id === leaf) + 1;
    if (start === 0 && leaf !== null) throw new Error("agent_fallback_rewind_failed");
    const brief = branch.slice(start).find((entry) => entry.type === "message" && entry.message.role === "user");
    if (brief) await session.navigateTree(brief.id);
  }

  private async runTurn(request: TurnRequest): Promise<void> {
    const prompt = (() => {
      try {
        return this.prompt(request.lane, request.native_tools?.cwd);
      } catch {
        return undefined;
      }
    })();
    let used: ModelSpec = request.model;
    let fallback: Fallback | undefined;
    const result = (status: TurnStatus, text: string, usage: Usage, error?: string, session?: AgentSession) =>
      this.send({
        v: PROTOCOL_VERSION,
        type: "turn_result",
        id: request.id,
        status,
        ...(error === undefined ? {} : { error }),
        output: { text },
        usage,
        model: used.id,
        provider: used.provider,
        session_file: session?.sessionFile ?? null,
        prompt_sha256: prompt?.sha256 ?? "",
        ...(fallback ? { fallback } : {}),
      });
    if (this.active) {
      result("error", "", emptyUsage(), "agent_turn_busy");
      return;
    }
    if (!prompt) {
      result("error", "", emptyUsage(), "agent_prompt_missing");
      return;
    }
    const model = this.options.runtime.getModel(request.model.provider, request.model.id);
    if (!model) {
      result("error", "", emptyUsage(), "agent_model_unknown");
      return;
    }
    const fallbackModel = request.fallback && this.options.runtime.getModel(request.fallback.provider, request.fallback.id);
    if (request.fallback && !fallbackModel) {
      result("error", "", emptyUsage(), "agent_fallback_model_unknown");
      return;
    }
    const turn: ActiveTurn = { request, usage: emptyUsage(), callIds: new Set(), pending: new Map(), produced: false };
    this.active = turn;
    let session: AgentSession | undefined;
    let unsubscribe = () => {};
    try {
      const laneState = await this.laneSession(request, model, fallbackModel || undefined, prompt);
      session = laneState.session;
      await useModel(session, model, request.model.thinking);
      // An abort that arrived while the session was being opened has no
      // running prompt to cancel; honour it before any model call.
      if (turn.abortReason !== undefined) {
        result("aborted", "", turn.usage, turn.abortReason, session);
        return;
      }
      const active = session;
      unsubscribe = active.subscribe((event) => this.event(turn, event));
      for (const diagnostic of laneState.skillsState.current.diagnostics) {
        console.error(`[skills] ${diagnostic.type}: ${diagnostic.message}${diagnostic.path ? ` (${diagnostic.path})` : ""}`);
        this.send({
          v: PROTOCOL_VERSION,
          type: "event",
          turn_id: request.id,
          event: {
            kind: "skill_diagnostic",
            level: diagnostic.type,
            message: diagnostic.message,
            path: diagnostic.path ?? null,
          },
        });
      }
      this.options.beforeTurn?.(request);
      const leaf = active.sessionManager.getLeafId();
      let failure = await this.attempt(active, request);
      const reason =
        failure && request.fallback && turn.abortReason === undefined && !turn.produced
          ? fallbackReason(failure.error, failure.providerAnswered)
          : undefined;
      if (failure && reason && request.fallback && fallbackModel) {
        const to = request.fallback;
        fallback = {
          from: { provider: request.model.provider, id: request.model.id },
          to: { provider: to.provider, id: to.id },
          reason,
          error: failure.error.slice(0, MAX_FALLBACK_ERROR_CHARS),
        };
        // Rust refuses the switch if it already served a tool call this turn.
        this.send({ v: PROTOCOL_VERSION, type: "event", turn_id: request.id, event: { kind: "fallback", ...fallback } });
        await this.rewind(active, leaf);
        await useModel(active, fallbackModel, to.thinking);
        used = to;
        failure = turn.abortReason === undefined ? await this.attempt(active, request) : undefined;
      }
      const last = active.messages.findLast((message) => message.role === "assistant");
      const text = active.getLastAssistantText() ?? "";
      if (turn.abortReason !== undefined || (last?.role === "assistant" && last.stopReason === "aborted")) {
        result("aborted", text, turn.usage, turn.abortReason ?? "aborted", active);
      } else if (failure) {
        result("error", text, turn.usage, failure.error, active);
      } else {
        result("ok", text, turn.usage, undefined, active);
      }
    } catch (error) {
      result("error", "", turn.usage, error instanceof Error ? error.message : String(error), session);
    } finally {
      unsubscribe();
      this.active = undefined;
    }
  }
}

async function useModel(session: AgentSession, model: Model<string>, thinking: ModelSpec["thinking"]): Promise<void> {
  if (session.model?.provider !== model.provider || session.model?.id !== model.id) await session.setModel(model);
  const level = thinking ?? "medium";
  if (session.thinkingLevel !== level) session.setThinkingLevel(level);
}
