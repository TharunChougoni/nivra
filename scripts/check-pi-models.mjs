// Run from an agent package root. Keep config, pi output and errors private.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";

const [piDir, config, extra, phase] = process.argv.slice(2);
const models = [];
function add({ provider, id }) {
  if (![provider, id].every(value => typeof value === "string" && value.trim())) {
    throw new Error();
  }
  if (!models.some(model => model.provider === provider && model.id === id)) {
    models.push({ provider, id });
  }
}

let failure = "pi_model_config_invalid";
try {
  if (config) {
    const { planner } = JSON.parse(readFileSync(config, "utf8"));
    for (const lane of Object.values(planner.agent.lanes)) {
      add(lane.model);
      if (lane.fallback != null) add(lane.fallback);
    }
    if (planner.autoresearch?.plan != null) add(planner.autoresearch.plan.model);
    if (!models.length) throw new Error();
  }
  const configured = models.length;
  if (extra) {
    const list = JSON.parse(extra);
    if (!Array.isArray(list) || !list.length) throw new Error();
    list.forEach(add);
  }
  // Validate extra requests now, but new IDs may need a catalog refresh.
  if (phase === "staged" && config) models.length = configured;
  failure = "pi_model_check_failed";
  const output = execFileSync(process.execPath, [
    "dist/src/main.js", "--agent-dir", piDir, "--check", JSON.stringify(models),
  ], {
    env: { ...process.env, PI_CODING_AGENT_DIR: piDir },
    stdio: ["ignore", "pipe", "ignore"], timeout: 60000,
  });
  const reply = JSON.parse(output);
  if (reply.type !== "check" || !Array.isArray(reply.models) ||
      reply.models.length !== models.length) throw new Error();
  for (const [i, { provider, id }] of models.entries()) {
    const result = reply.models[i];
    if (result.provider !== provider || result.id !== id) throw new Error();
    if (result.known !== true || result.auth !== true) {
      failure = `pi_model_${result.known === true ? "auth_missing" : "unknown"} index=${i}`;
      throw new Error();
    }
  }
  console.log(`pi_check_ok models=${models.length}`);
} catch {
  console.error(failure);
  process.exitCode = 1;
}
