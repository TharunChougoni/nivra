import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { ModelRuntime } from "@earendil-works/pi-coding-agent";
import { briefText, compactionSettings, LaneAgent } from "../src/agent.js";
import { FAKE_FALLBACK_MODEL, FAKE_MODEL, FAKE_PROVIDER, type FakeScript, installFake } from "../src/fake.js";
import { fallbackReason } from "../src/fallback.js";
import { type JsonObject, NATIVE_TOOLS, type Outbound, PROTOCOL_VERSION, parseInbound, type ToolSpec, type TurnRequest } from "../src/protocol.js";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "..");
const prompts = join(root, "prompts");
const defaultSkills = join(root, "skills");

const tool = (name: string, properties: JsonObject = {}): ToolSpec => ({
  name,
  description: `${name} from Rust`,
  parameters: { type: "object", properties, required: Object.keys(properties), additionalProperties: false },
});

const deskTools = [
  tool("portfolio"),
  tool("prospects", { limit: { type: ["integer", "null"] }, sort: { type: ["string", "null"] } }),
  tool("research", { question: { type: "string" }, refs: { type: ["array", "null"], items: { type: "string" } } }),
  tool("strategy_select", { strategy_id: { type: ["string", "null"] }, reason: { type: "string" } }),
];

function turn(id: string, lane: TurnRequest["lane"], dir: string, date = "2026-11-18", tools = deskTools): TurnRequest {
  return {
    type: "turn",
    id,
    lane,
    session: { date, dir: join(dir, date, lane) },
    model: { provider: FAKE_PROVIDER, id: FAKE_MODEL, thinking: "off" },
    trigger: { kind: "schedule", reason: "open" },
    brief: { facts: "fixture" },
    tools,
  };
}

/** A scripted Rust peer: answers every tool call and collects the rest. */
async function harness(
  script: FakeScript,
  answer: (name: string, args: unknown) => { ok: boolean; output?: unknown; error?: string },
  options: { promptsDir?: string; skillsDir?: string; workspaceSkillsDir?: string } = {},
) {
  const dir = mkdtempSync(join(tmpdir(), "nivra-agent-test-"));
  const runtime = await ModelRuntime.create({ authPath: join(dir, "auth.json"), modelsPath: null, allowModelNetwork: false, refreshOnCreate: false });
  const { beforeTurn } = installFake(runtime, script);
  const sent: Outbound[] = [];
  const done = new Map<string, (message: Outbound) => void>();
  let agent: LaneAgent;
  const send = (message: Outbound) => {
    sent.push(message);
    if (message.type === "tool_call") {
      const reply = answer(message.name, message.args);
      setImmediate(() =>
        agent.handle(parseInbound(JSON.stringify({ v: PROTOCOL_VERSION, type: "tool_result", turn_id: message.turn_id, call_id: message.call_id, ...reply }))),
      );
    }
    if (message.type === "turn_result") done.get(message.id)?.(message);
  };
  agent = new LaneAgent({ runtime, promptsDir: prompts, send, beforeTurn, ...options });
  const run = (request: TurnRequest) =>
    new Promise<Extract<Outbound, { type: "turn_result" }>>((resolve) => {
      done.set(request.id, (message) => resolve(message as Extract<Outbound, { type: "turn_result" }>));
      agent.handle(request);
    });
  return { dir, agent, sent, run };
}

test("a desk turn bridges every Rust tool call and reports usage, model and events", async () => {
  const script: FakeScript = {
    turns: [
      {
        lane: "desk",
        steps: [
          { tool_calls: [{ name: "portfolio", args: {} }, { name: "prospects", args: { limit: 5, sort: null } }] },
          { tool_calls: [{ name: "research", args: { question: "Does the gap fade survive costs?", refs: null } }] },
          { tool_calls: [{ name: "strategy_select", args: { strategy_id: "fallback:vwap_trend", reason: "no edge to switch" } }] },
          { text: "Held: no edge after costs." },
        ],
      },
    ],
  };
  const calls: string[] = [];
  const { dir, agent, sent, run } = await harness(script, (name) => {
    calls.push(name);
    return name === "research" ? { ok: true, output: { request_id: "r1", state: "queued" } } : { ok: true, output: { tool: name } };
  });
  const result = await run(turn("t1", "desk", dir));
  assert.equal(result.status, "ok", result.error);
  assert.deepEqual(calls, ["portfolio", "prospects", "research", "strategy_select"]);
  assert.equal(result.output.text, "Held: no edge after costs.");
  assert.equal(result.provider, FAKE_PROVIDER);
  assert.equal(result.model, FAKE_MODEL);
  assert.equal(result.usage.calls, 4);
  assert.ok(result.usage.output > 0, "usage reported");
  assert.match(result.prompt_sha256, /^[0-9a-f]{64}$/);
  // Only the tools Rust published are active: pi's read/bash/edit/write never are.
  assert.deepEqual(agent.activeToolNames("desk").sort(), ["portfolio", "prospects", "research", "strategy_select"]);
  const kinds = sent.flatMap((message) => (message.type === "event" ? [String(message.event.kind)] : []));
  assert.equal(kinds.filter((kind) => kind === "tool_start").length, 4);
  assert.equal(kinds.filter((kind) => kind === "tool_end").length, 4);
  assert.equal(kinds.filter((kind) => kind === "message").length, 4);
  const toolCall = sent.find((message) => message.type === "tool_call");
  assert.ok(toolCall && toolCall.type === "tool_call" && /^[A-Za-z0-9_-]{1,128}$/.test(toolCall.call_id));
  const file = result.session_file;
  assert.ok(file && readFileSync(file, "utf8").includes("Does the gap fade survive costs?"), "pi session file persisted");
  agent.dispose();
});

test("a refused tool call reaches the model as an error and the turn continues", async () => {
  const script: FakeScript = {
    turns: [{ lane: "desk", steps: [{ tool_calls: [{ name: "strategy_select", args: { strategy_id: "unknown", reason: "x" } }] }, { text: "choice refused" }] }],
  };
  const { dir, agent, sent, run } = await harness(script, () => ({ ok: false, error: "strategy_library_entry_invalid" }));
  const result = await run(turn("t1", "desk", dir));
  assert.equal(result.status, "ok");
  const end = sent.find((message) => message.type === "event" && message.event.kind === "tool_end");
  assert.ok(end && end.type === "event" && end.event.is_error === true);
  agent.dispose();
});

test("one session per lane per date, reused across turns and replaced on a new date", async () => {
  const script: FakeScript = {
    turns: [
      { lane: "research", steps: [{ text: "first" }] },
      { lane: "research", steps: [{ text: "second" }] },
      { lane: "research", steps: [{ text: "next day" }] },
    ],
  };
  const { dir, agent, run } = await harness(script, () => ({ ok: true, output: {} }));
  const first = await run(turn("r1", "research", dir, "2026-11-18", [tool("portfolio")]));
  const second = await run(turn("r2", "research", dir, "2026-11-18", [tool("portfolio")]));
  const third = await run(turn("r3", "research", dir, "2026-11-19", [tool("portfolio")]));
  assert.equal(first.session_file, second.session_file);
  assert.notEqual(third.session_file, first.session_file);
  assert.ok(readFileSync(second.session_file!, "utf8").includes("first"), "second turn continues the first turn's context");
  agent.dispose();
});

test("a new session date starts its own session even when the lane directory is shared", async () => {
  const script: FakeScript = {
    turns: [
      { lane: "research", steps: [{ text: "earlier-session-marker" }] },
      { lane: "research", steps: [{ text: "next day" }] },
    ],
  };
  const { dir, agent, run } = await harness(script, () => ({ ok: true, output: {} }));
  const laneDir = join(dir, "shared", "research");
  const request = (id: string, date: string) => ({ ...turn(id, "research", dir, date, [tool("portfolio")]), session: { date, dir: laneDir } });
  const first = await run(request("r1", "2026-11-18"));
  const second = await run(request("r2", "2026-11-19"));
  assert.ok(first.session_file && second.session_file);
  assert.notEqual(second.session_file, first.session_file, "a new date starts a new session file");
  assert.ok(readFileSync(first.session_file, "utf8").includes("earlier-session-marker"));
  assert.ok(!readFileSync(second.session_file, "utf8").includes("earlier-session-marker"), "a new date does not continue the previous date's context");
  agent.dispose();
});

test("switching research directories between plan and goal resumes each slot's own session without wiping the other", async () => {
  const script: FakeScript = {
    turns: [
      { lane: "research", steps: [{ text: "plan-turn-marker" }] },
      { lane: "research", steps: [{ text: "goal-turn-marker" }] },
      { lane: "research", steps: [{ text: "plan-replan-marker" }] },
      { lane: "research", steps: [{ text: "goal-turn-2-marker" }] },
    ],
  };
  const { dir, agent, run } = await harness(script, () => ({ ok: true, output: {} }));
  const date = "2026-12-15";
  const planDir = join(dir, "research", "pi", "plan", date);
  const goalDir = join(dir, "research", "pi", "research", date);
  const request = (id: string, sessionDir: string) => ({
    ...turn(id, "research", dir, date, [tool("portfolio")]),
    session: { date, dir: sessionDir },
  });
  const plan1 = await run(request("p1", planDir));
  const goal1 = await run(request("g1", goalDir));
  const plan2 = await run(request("p2", planDir));
  const goal2 = await run(request("g2", goalDir));
  assert.ok(plan1.session_file && goal1.session_file && plan2.session_file && goal2.session_file);
  assert.notEqual(plan1.session_file, goal1.session_file, "plan and goal keep separate session files");
  assert.equal(plan2.session_file, plan1.session_file, "returning to the plan directory resumes its session");
  assert.equal(goal2.session_file, goal1.session_file, "returning to the goal directory resumes its session");
  const planText = readFileSync(plan2.session_file, "utf8");
  const goalText = readFileSync(goal2.session_file, "utf8");
  assert.ok(planText.includes("plan-turn-marker") && planText.includes("plan-replan-marker"));
  assert.ok(goalText.includes("goal-turn-marker") && goalText.includes("goal-turn-2-marker"));
  assert.ok(!planText.includes("goal-turn-marker"), "the plan session never absorbs goal context");
  assert.ok(!goalText.includes("plan-turn-marker"), "the goal session never absorbs plan context");
  agent.dispose();
});

test("an unknown model is refused without a model call", async () => {
  const { dir, agent, run } = await harness({ turns: [] }, () => ({ ok: true }));
  const request = turn("t1", "desk", dir);
  request.model = { provider: "openai-codex", id: "no-such-model" };
  const result = await run(request);
  assert.equal(result.status, "error");
  assert.equal(result.error, "agent_model_unknown");
  assert.equal(result.usage.calls, 0);
  agent.dispose();
});

test("an abort that arrives while the session opens stops the turn before any model call", async () => {
  const script: FakeScript = { turns: [{ lane: "desk", steps: [{ text: "should never run" }] }] };
  const { dir, agent, sent } = await harness(script, () => ({ ok: true, output: {} }));
  const request = turn("t1", "desk", dir);
  const done = new Promise<Extract<Outbound, { type: "turn_result" }>>((resolve) => {
    const poll = () => {
      const result = sent.find((message) => message.type === "turn_result");
      if (result) resolve(result as Extract<Outbound, { type: "turn_result" }>);
      else setTimeout(poll, 5);
    };
    poll();
  });
  agent.handle(request);
  agent.handle({ type: "abort", turn_id: "t1", reason: "agent_preempted" });
  const result = await done;
  assert.equal(result.status, "aborted");
  assert.equal(result.error, "agent_preempted");
  assert.equal(result.usage.calls, 0);
  assert.ok(!sent.some((message) => message.type === "event" && message.event.kind === "message"), "no model step ran");
  agent.dispose();
});

test("only quota, auth and pre-output provider rejections qualify for the fallback", () => {
  const cases: [string, boolean, string | undefined][] = [
    ["You have hit your ChatGPT usage limit (plus plan). Try again in ~90 min.", true, "quota"],
    ["insufficient_quota: You exceeded your current quota", true, "quota"],
    ["429 Too Many Requests: rate limit exceeded", true, "quota"],
    ["401 Unauthorized", true, "auth"],
    ["403 Forbidden: usage_not_included", true, "auth"],
    ["No API key found for provider mistral", false, "auth"],
    ["400 The model is not available on your plan", true, "rejected"],
    ["400 The model is not available on your plan", false, undefined],
    ["503 Service Unavailable", true, undefined],
    ["Request timed out", true, undefined],
    ["fetch failed", true, undefined],
    ["This model's maximum context length is 128000 tokens", true, undefined],
  ];
  for (const [error, answered, reason] of cases) assert.equal(fallbackReason(error, answered), reason, error);
});

test("a primary quota failure before any output reruns the turn once on the fallback from the same context", async () => {
  const script: FakeScript = {
    turns: [
      { lane: "desk", steps: [{ text: "earlier turn" }] },
      {
        lane: "desk",
        steps: [
          { error: "insufficient_quota: You exceeded your current quota" },
          { tool_calls: [{ name: "strategy_select", args: { strategy_id: "fallback:vwap_trend", reason: "fallback" } }] },
          { text: "Held on the fallback." },
        ],
      },
    ],
  };
  const { dir, agent, sent, run } = await harness(script, (name) => ({ ok: true, output: { tool: name } }));
  await run(turn("t0", "desk", dir));
  const request = { ...turn("t1", "desk", dir), fallback: { provider: FAKE_PROVIDER, id: FAKE_FALLBACK_MODEL, thinking: "high" as const } };
  const result = await run(request);
  assert.equal(result.status, "ok", result.error);
  assert.equal(result.model, FAKE_FALLBACK_MODEL);
  assert.deepEqual(result.fallback, {
    from: { provider: FAKE_PROVIDER, id: FAKE_MODEL },
    to: { provider: FAKE_PROVIDER, id: FAKE_FALLBACK_MODEL },
    reason: "quota",
    error: "insufficient_quota: You exceeded your current quota",
  });
  const turnLines = sent.filter((message) => "turn_id" in message && message.turn_id === "t1");
  const switched = turnLines.findIndex((message) => message.type === "event" && message.event.kind === "fallback");
  const firstCall = turnLines.findIndex((message) => message.type === "tool_call");
  assert.ok(switched >= 0 && switched < firstCall, "the switch is reported before any tool call");
  const answered = turnLines.flatMap((message) => (message.type === "event" && message.event.kind === "message" ? [message.event.model] : []));
  assert.deepEqual(answered, [FAKE_MODEL, FAKE_FALLBACK_MODEL, FAKE_FALLBACK_MODEL]);
  assert.equal(result.usage.calls, 3);
  const context = agent.contextMessages("desk");
  assert.equal(context.filter((message) => message.role === "user").length, 2, "the earlier turn plus one copy of this brief");
  assert.ok(!context.some((message) => message.role === "assistant" && message.stopReason === "error"), "the failed attempt left the context");
  assert.ok(readFileSync(result.session_file!, "utf8").includes("insufficient_quota"), "the failed attempt stays in the session file");
  agent.dispose();
});

test("no fallback once a tool ran in the turn", async () => {
  const script: FakeScript = {
    turns: [{ lane: "desk", steps: [{ tool_calls: [{ name: "portfolio", args: {} }] }, { error: "insufficient_quota: You exceeded your current quota" }] }],
  };
  const { dir, agent, sent, run } = await harness(script, (name) => ({ ok: true, output: { tool: name } }));
  const request = { ...turn("t1", "desk", dir), fallback: { provider: FAKE_PROVIDER, id: FAKE_FALLBACK_MODEL } };
  const result = await run(request);
  assert.equal(result.status, "error");
  assert.match(result.error ?? "", /insufficient_quota/);
  assert.equal(result.model, FAKE_MODEL);
  assert.equal(result.fallback, undefined);
  assert.ok(!sent.some((message) => message.type === "event" && message.event.kind === "fallback"));
  agent.dispose();
});

test("the stdio service speaks the protocol end to end", async () => {
  const dir = mkdtempSync(join(tmpdir(), "nivra-agent-wire-"));
  const scriptFile = join(dir, "script.json");
  writeFileSync(scriptFile, JSON.stringify({ turns: [{ lane: "review", steps: [{ tool_calls: [{ name: "portfolio", args: {} }] }, { text: "memory" }] }] }));
  const child = spawn(process.execPath, [join(root, "dist", "src", "main.js"), "--agent-dir", dir, "--fake", scriptFile], { stdio: ["pipe", "pipe", "inherit"] });
  const lines = createInterface({ input: child.stdout });
  const messages: Outbound[] = [];
  const write = (value: object) => child.stdin.write(`${JSON.stringify({ v: PROTOCOL_VERSION, ...value })}\n`);
  for await (const line of lines) {
    const message = JSON.parse(line) as Outbound;
    messages.push(message);
    if (message.type === "ready") {
      const request: Omit<TurnRequest, "type"> = turn("w1", "review", dir, "2026-11-18", [tool("portfolio")]);
      write({ type: "turn", ...request });
    }
    if (message.type === "tool_call") write({ type: "tool_result", turn_id: message.turn_id, call_id: message.call_id, ok: true, output: { cash: "5000" } });
    if (message.type === "turn_result") {
      write({ type: "shutdown" });
      break;
    }
  }
  const result = messages.at(-1);
  assert.ok(result && result.type === "turn_result" && result.status === "ok" && result.output.text === "memory");
  assert.equal(messages[0]?.type, "ready");
  await new Promise((resolve) => child.on("exit", resolve));
});

test("the check mode reports catalog and credential presence without a turn", async () => {
  const dir = mkdtempSync(join(tmpdir(), "nivra-agent-check-"));
  writeFileSync(join(dir, "auth.json"), JSON.stringify({ mistral: { type: "api_key", key: "test-value-not-a-key" } }), { mode: 0o600 });
  const models = [
    { provider: "mistral", id: "deepseek-v4-1-flash-1017" },
    { provider: "openai-codex", id: "no-such-model" },
  ];
  const child = spawn(process.execPath, [join(root, "dist", "src", "main.js"), "--agent-dir", dir, "--check", JSON.stringify(models)], {
    stdio: ["ignore", "pipe", "inherit"],
    env: { PATH: process.env.PATH ?? "", HOME: dir },
  });
  let out = "";
  child.stdout.on("data", (chunk) => (out += chunk));
  const code = await new Promise((resolve) => child.on("exit", resolve));
  assert.equal(code, 0);
  assert.ok(!out.includes("test-value-not-a-key"), "no credential value is printed");
  assert.deepEqual(JSON.parse(out), {
    v: PROTOCOL_VERSION,
    type: "check",
    models: [
      { provider: "mistral", id: "deepseek-v4-1-flash-1017", known: true, auth: true },
      { provider: "openai-codex", id: "no-such-model", known: false, auth: false },
    ],
  });
});

test("a lane compaction threshold becomes a per-model reserve for the primary and fallback", () => {
  const model = (provider: string, id: string, contextWindow: number) => ({ provider, id, contextWindow }) as unknown as Parameters<typeof compactionSettings>[1][number];
  assert.deepEqual(compactionSettings(undefined, [model("mistral", "flash", 1_048_576)]), { enabled: true });
  const settings = compactionSettings(300_000, [model("mistral", "flash", 1_048_576), model("openai-codex", "sol", 500_000), model("mistral", "small", 128_000)]);
  assert.deepEqual(settings.modelOverrides, {
    "mistral/flash": { reserveTokens: 748_576, keepRecentTokens: 60_000 },
    "openai-codex/sol": { reserveTokens: 200_000, keepRecentTokens: 60_000 },
    // A window smaller than the threshold keeps pi's own reserve.
    "mistral/small": { reserveTokens: 16_384, keepRecentTokens: 60_000 },
  });
});

test("skills load from default repo skills and the workspace skills dir Rust names, and every read reaches Rust as written", async () => {
  const defaultAbiPath = join(defaultSkills, "strategy-abi", "SKILL.md");
  const bookDir = mkdtempSync(join(tmpdir(), "nivra-agent-skills-book-"));
  // The research workspace lives outside the dated book, under the sessions root.
  const workspaceSkills = join(bookDir, "research", "workspace", "skills");
  mkdirSync(join(workspaceSkills, "custom-gap-fade"), { recursive: true });
  const workspaceSkillPath = join(workspaceSkills, "custom-gap-fade", "SKILL.md");
  writeFileSync(workspaceSkillPath, "---\nname: custom-gap-fade\ndescription: Procedure for testing gap-fade setups.\n---\n\n# Gap Fade\nTest on 3+ dates.\n");

  const script: FakeScript = {
    turns: [
      {
        lane: "desk",
        steps: [
          {
            tool_calls: [
              { name: "read", args: { path: defaultAbiPath } },
              { name: "read", args: { path: workspaceSkillPath } },
            ],
          },
          { text: "loaded both skills" },
        ],
      },
      {
        lane: "desk",
        steps: [{ text: "reloaded after workspace write" }],
      },
    ],
  };
  const rustReadPaths: string[] = [];
  const { agent, sent, run } = await harness(
    script,
    (name, args) => {
      if (name === "read") rustReadPaths.push((args as { path: string }).path);
      return { ok: true, output: { path: (args as { path: string }).path, text: "workspace skill text" } };
    },
    { skillsDir: defaultSkills },
  );

  const sessionDir = join(bookDir, "model", "agent", "pi", "desk");
  const deskReadTools = [tool("read", { path: { type: "string" } }), tool("portfolio")];
  const r1 = await run({ ...turn("s1", "desk", bookDir, "2026-11-26", deskReadTools), session: { date: "2026-11-26", dir: sessionDir, skills_dir: workspaceSkills } });
  assert.equal(r1.status, "ok", r1.error);
  assert.deepEqual(agent.skillDiagnostics("desk"), []);
  const names = agent.loadedSkills("desk").map((s) => s.name).sort();
  assert.deepEqual(names, ["autoresearch", "backtest-methodology", "custom-gap-fade", "ml-meta-labeling", "regime-check", "strategy-abi", "strategy-library", "strategy-review"]);

  const sysPrompt = agent.systemPrompt("desk") ?? "";
  assert.ok(sysPrompt.includes("<available_skills>"));
  assert.ok(sysPrompt.includes("strategy-abi"));
  assert.ok(sysPrompt.includes("custom-gap-fade"));

  // Rust resolves absolute skill locations, shipped and workspace alike.
  assert.deepEqual(rustReadPaths, [defaultAbiPath, workspaceSkillPath]);
  assert.ok(!sent.some((m) => m.type === "event" && m.event.kind === "skill_diagnostic"));

  // Adding a new workspace skill mid-session reloads on the next turn.
  mkdirSync(join(workspaceSkills, "post-close-sweep"), { recursive: true });
  writeFileSync(join(workspaceSkills, "post-close-sweep", "SKILL.md"), "---\nname: post-close-sweep\ndescription: Sweep discipline.\n---\n");
  const r2 = await run({ ...turn("s2", "desk", bookDir, "2026-11-26", deskReadTools), session: { date: "2026-11-26", dir: sessionDir, skills_dir: workspaceSkills } });
  assert.equal(r2.status, "ok", r2.error);
  assert.ok(agent.loadedSkills("desk").some((s) => s.name === "post-close-sweep"));
  assert.ok((agent.systemPrompt("desk") ?? "").includes("post-close-sweep"));
  agent.dispose();
});

const researchBotTools = [tool("research_history"), tool("backtest", { strategy: { type: "string" } })];

function nativeTurn(id: string, dir: string): { request: TurnRequest; cwd: string } {
  const cwd = join(dir, "research", "workspace");
  mkdirSync(cwd, { recursive: true });
  return { request: { ...turn(id, "research", dir, "2026-12-04", researchBotTools), native_tools: { cwd } }, cwd };
}

test("a research turn works in its workspace with pi's coding tools beside the bot's tools", async () => {
  const skill = join(defaultSkills, "strategy-abi", "SKILL.md");
  const script: FakeScript = {
    turns: [
      {
        lane: "research",
        steps: [
          { tool_calls: [{ name: "write", args: { path: "strategies/gap/draft.luau", content: "local EDGE = 1\n" } }] },
          { tool_calls: [{ name: "edit", args: { path: "strategies/gap/draft.luau", edits: [{ oldText: "local EDGE = 1", newText: "local EDGE = 2" }] } }] },
          { tool_calls: [{ name: "bash", args: { command: "pwd > where.txt; env > env.txt; cat strategies/gap/draft.luau" } }] },
          { tool_calls: [{ name: "ls", args: {} }, { name: "read", args: { path: skill } }, { name: "bash", args: { command: "exit 3" } }] },
          { tool_calls: [{ name: "backtest", args: { strategy: "gap" } }] },
          { text: "submitted" },
        ],
      },
    ],
  };
  process.env.NIVRA_TEST_PROVIDER_KEY = "must-not-reach-the-shell";
  const bridgedCalls: string[] = [];
  const { dir, agent, sent, run } = await harness(
    script,
    (name) => {
      bridgedCalls.push(name);
      return { ok: true, output: { task_id: "t" } };
    },
    { skillsDir: defaultSkills },
  );
  const { request, cwd } = nativeTurn("n1", dir);
  const result = await run(request);
  delete process.env.NIVRA_TEST_PROVIDER_KEY;
  assert.equal(result.status, "ok", result.error);
  assert.deepEqual(agent.activeToolNames("research").sort(), [...NATIVE_TOOLS, "backtest", "research_history"].sort());
  assert.deepEqual(bridgedCalls, ["backtest"], "native calls never reach Rust");
  assert.equal(readFileSync(join(cwd, "strategies", "gap", "draft.luau"), "utf8"), "local EDGE = 2\n");
  assert.equal(readFileSync(join(cwd, "where.txt"), "utf8").trim(), realpathSync(cwd));
  const env = readFileSync(join(cwd, "env.txt"), "utf8");
  assert.ok(env.includes(`HOME=${cwd}\n`), "installs and caches stay in the workspace");
  assert.ok(/^PATH=/m.test(env));
  assert.ok(!env.includes("must-not-reach-the-shell"));
  const ends = sent.flatMap((message) =>
    message.type === "event" && message.event.kind === "tool_end" ? [[message.event.name, message.event.native, message.event.is_error]] : [],
  );
  assert.deepEqual(ends.slice(0, 3), [["write", true, false], ["edit", true, false], ["bash", true, false]]);
  assert.deepEqual(ends.slice(3, 6).sort(), [["bash", true, true], ["ls", true, false], ["read", true, false]]);
  assert.deepEqual(ends[6], ["backtest", false, false]);
  agent.dispose();
});

test("an abort kills the research shell command it interrupts", async () => {
  const script: FakeScript = {
    turns: [{ lane: "research", steps: [{ tool_calls: [{ name: "bash", args: { command: "sleep 60 & echo $! > pid; wait" } }] }, { text: "never" }] }],
  };
  const { dir, agent, run } = await harness(script, () => ({ ok: true, output: {} }));
  const { request, cwd } = nativeTurn("n2", dir);
  const done = run(request);
  const pidFile = join(cwd, "pid");
  const pid = await new Promise<number>((resolve) => {
    const poll = () => {
      const text = existsSync(pidFile) ? readFileSync(pidFile, "utf8").trim() : "";
      if (text) resolve(Number(text));
      else setTimeout(poll, 10);
    };
    poll();
  });
  agent.handle({ type: "abort", turn_id: "n2", reason: "agent_preempted" });
  const result = await done;
  assert.equal(result.status, "aborted");
  assert.equal(result.error, "agent_preempted");
  // The killed child may linger as a zombie until its new parent reaps it.
  const alive = () => {
    try {
      return !/^\d+ \(.*\) Z/.test(readFileSync(`/proc/${pid}/stat`, "utf8"));
    } catch {
      return false;
    }
  };
  for (let n = 0; alive() && n < 200; n++) await new Promise((resolve) => setTimeout(resolve, 10));
  assert.ok(!alive(), "the background child died with the turn");
  agent.dispose();
});

test("only the research lane may carry native tools, and no bridged tool may take a native name", () => {
  const line = (lane: string, tools: ToolSpec[], native_tools?: unknown) =>
    JSON.stringify({ v: PROTOCOL_VERSION, ...turn("p1", "desk", "/tmp", "2026-12-04", tools), lane, native_tools });
  const native = { cwd: "/srv/research/workspace" };
  const parsed = parseInbound(line("research", researchBotTools, native));
  assert.deepEqual(parsed.type === "turn" && parsed.native_tools, native);
  for (const lane of ["desk", "review"]) {
    assert.throws(() => parseInbound(line(lane, deskTools, native)), new RegExp(`protocol_native_tools_refused:${lane}`));
  }
  for (const name of NATIVE_TOOLS) {
    assert.throws(() => parseInbound(line("research", [tool(name)], native)), new RegExp(`protocol_tool_duplicate:${name}`));
  }
  assert.throws(() => parseInbound(line("research", [], { cwd: "workspace" })), /protocol_field_invalid:native_tools.cwd/);
  // Without native tools a lane keeps its bridged `read`.
  const bridged = parseInbound(line("desk", [tool("read")]));
  assert.ok(bridged.type === "turn" && bridged.native_tools === undefined);
});

test("malformed and colliding skills produce diagnostics without failing the turn", async () => {
  const dir = mkdtempSync(join(tmpdir(), "nivra-agent-bad-skills-"));
  const workspaceSkills = join(dir, "workspace", "skills");
  // Malformed YAML frontmatter + missing description
  mkdirSync(join(workspaceSkills, "broken-yaml"), { recursive: true });
  writeFileSync(join(workspaceSkills, "broken-yaml", "SKILL.md"), "---\nname: [unterminated\n---\n");
  mkdirSync(join(workspaceSkills, "missing-desc"), { recursive: true });
  writeFileSync(join(workspaceSkills, "missing-desc", "SKILL.md"), "---\nname: missing-desc\n---\nNo description.\n");
  // Collides with committed default skill name
  mkdirSync(join(workspaceSkills, "strategy-abi"), { recursive: true });
  writeFileSync(join(workspaceSkills, "strategy-abi", "SKILL.md"), "---\nname: strategy-abi\ndescription: Shadowed workspace copy.\n---\n");

  const script: FakeScript = {
    turns: [{ lane: "review", steps: [{ text: "review completed despite broken skills" }] }],
  };
  const { agent, sent, run } = await harness(script, () => ({ ok: true, output: {} }), {
    skillsDir: defaultSkills,
    workspaceSkillsDir: workspaceSkills,
  });

  const result = await run(turn("d1", "review", dir, "2026-11-26", [tool("read", { path: { type: "string" } })]));
  assert.equal(result.status, "ok", result.error);
  assert.equal(result.output.text, "review completed despite broken skills");

  const diagnostics = agent.skillDiagnostics("review");
  assert.ok(diagnostics.length >= 3, `expected diagnostics for broken/missing/colliding skills, got ${diagnostics.length}`);
  assert.ok(diagnostics.some((d) => d.path?.includes("broken-yaml") && d.type === "warning"));
  assert.ok(diagnostics.some((d) => d.path?.includes("missing-desc") && d.message.includes("description is required")));
  assert.ok(diagnostics.some((d) => d.type === "collision" && d.collision?.name === "strategy-abi"));

  const emitted = sent.filter((m): m is Extract<Outbound, { type: "event" }> => m.type === "event" && m.event.kind === "skill_diagnostic");
  assert.equal(emitted.length, diagnostics.length);
  // Default skills still loaded cleanly.
  assert.equal(agent.loadedSkills("review").length, 7);
  agent.dispose();
});

test("editing a lane prompt file on disk reloads on the next turn without restarting", async () => {
  const customPrompts = mkdtempSync(join(tmpdir(), "nivra-prompts-reload-"));
  mkdirSync(join(customPrompts, "tasks"), { recursive: true });
  writeFileSync(join(customPrompts, "research.md"), "Prompt v1");
  writeFileSync(join(customPrompts, "tasks", "request.md"), "Task v1");

  const script: FakeScript = {
    turns: [
      { lane: "research", steps: [{ text: "first" }] },
      { lane: "research", steps: [{ text: "second" }] },
    ],
  };
  const { dir, agent, run } = await harness(script, () => ({ ok: true, output: {} }), {
    promptsDir: customPrompts,
  });

  const first = await run(turn("p1", "research", dir, "2026-12-15", []));
  assert.equal(first.status, "ok", first.error);
  assert.ok(agent.systemPrompt("research")?.includes("Prompt v1"));

  writeFileSync(join(customPrompts, "research.md"), "Prompt v2 edited on vm");
  const second = await run(turn("p2", "research", dir, "2026-12-15", []));
  assert.equal(second.status, "ok", second.error);
  assert.notEqual(second.prompt_sha256, first.prompt_sha256);
  assert.ok(agent.systemPrompt("research")?.includes("Prompt v2 edited on vm"));
  agent.dispose();
});

test("research lane loads AGENTS.md behavioral instructions and reloads on edit", async () => {
  const customPrompts = mkdtempSync(join(tmpdir(), "nivra-agents-md-"));
  mkdirSync(join(customPrompts, "tasks"), { recursive: true });
  writeFileSync(join(customPrompts, "research.md"), "Research role v1");
  writeFileSync(join(customPrompts, "desk.md"), "Desk role v1");
  writeFileSync(join(customPrompts, "AGENTS.md"), "Never retry worker timeouts v1");

  const script: FakeScript = {
    turns: [
      { lane: "research", steps: [{ text: "r1" }] },
      { lane: "research", steps: [{ text: "r2" }] },
      { lane: "desk", steps: [{ text: "d1" }] },
    ],
  };
  const { dir, agent, run } = await harness(script, () => ({ ok: true, output: {} }), {
    promptsDir: customPrompts,
  });

  const first = await run(turn("a1", "research", dir, "2026-12-22", []));
  assert.equal(first.status, "ok", first.error);
  assert.ok(agent.systemPrompt("research")?.includes("Never retry worker timeouts v1"));

  writeFileSync(join(customPrompts, "AGENTS.md"), "Never retry worker timeouts v2");
  const second = await run(turn("a2", "research", dir, "2026-12-22", []));
  assert.equal(second.status, "ok", second.error);
  assert.notEqual(second.prompt_sha256, first.prompt_sha256);
  assert.ok(agent.systemPrompt("research")?.includes("Never retry worker timeouts v2"));

  const desk = await run(turn("a3", "desk", dir, "2026-12-22", []));
  assert.equal(desk.status, "ok", desk.error);
  assert.ok(!agent.systemPrompt("desk")?.includes("Never retry worker timeouts"));
  agent.dispose();
});

test("an autonomous research prompt reaches the model as written, other briefs keep the brief and trigger frame", () => {
  const prompt = "# Research goal turn\n\n## Your task\n\nRead the idea files.";
  assert.equal(briefText({ brief: prompt, trigger: { kind: "autoresearch", step: "goal" } }), prompt);
  assert.equal(
    briefText({ brief: { sleeve: "options" }, trigger: { kind: "schedule" } }),
    'Brief:\n{\n "sleeve": "options"\n}\n\nTrigger: {"kind":"schedule"}',
  );
});
