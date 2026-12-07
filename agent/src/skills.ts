import { existsSync, realpathSync } from "node:fs";
import { resolve } from "node:path";
import {
  loadSkillsFromDir,
  type ResourceDiagnostic,
  type Skill,
} from "@earendil-works/pi-coding-agent";

export interface LoadedLaneSkills {
  skills: Skill[];
  diagnostics: ResourceDiagnostic[];
  signature: string;
  defaultSkillsDir?: string;
  workspaceSkillsDir?: string;
}

export interface LoadLaneSkillsOptions {
  defaultSkillsDir?: string;
  workspaceSkillsDir?: string;
}

function skillSignature(skills: Skill[]): string {
  return skills
    .map((skill) => `${skill.name}\0${skill.description}\0${skill.filePath}\0${skill.disableModelInvocation}`)
    .join("\n");
}

/**
 * Load and validate skills from the committed default directory and the
 * research workspace's `skills/` directory. Broken skills produce diagnostics
 * and are never fatal.
 */
export function loadLaneSkills(options: LoadLaneSkillsOptions): LoadedLaneSkills {
  const skills: Skill[] = [];
  const diagnostics: ResourceDiagnostic[] = [];
  const byName = new Map<string, Skill>();
  const seenRealPaths = new Set<string>();

  const loadDir = (dir: string | undefined, source: string, warnIfMissing: boolean) => {
    if (!dir) return;
    const resolvedDir = resolve(dir);
    if (!existsSync(resolvedDir)) {
      if (warnIfMissing) {
        diagnostics.push({ type: "warning", message: "skill directory does not exist", path: resolvedDir });
      }
      return;
    }
    try {
      const result = loadSkillsFromDir({ dir: resolvedDir, source });
      diagnostics.push(...result.diagnostics);
      for (const skill of result.skills) {
        let realPath: string;
        try {
          realPath = realpathSync(skill.filePath);
        } catch {
          realPath = skill.filePath;
        }
        if (seenRealPaths.has(realPath)) continue;
        const existing = byName.get(skill.name);
        if (existing) {
          diagnostics.push({
            type: "collision",
            message: `name "${skill.name}" collision`,
            path: skill.filePath,
            collision: {
              resourceType: "skill",
              name: skill.name,
              winnerPath: existing.filePath,
              loserPath: skill.filePath,
            },
          });
          continue;
        }
        byName.set(skill.name, skill);
        seenRealPaths.add(realPath);
        skills.push(skill);
      }
    } catch (error) {
      diagnostics.push({
        type: "warning",
        message: error instanceof Error ? error.message : String(error),
        path: resolvedDir,
      });
    }
  };

  loadDir(options.defaultSkillsDir, "default", true);
  loadDir(options.workspaceSkillsDir, "workspace", false);

  return {
    skills,
    diagnostics,
    signature: skillSignature(skills),
    ...(options.defaultSkillsDir ? { defaultSkillsDir: resolve(options.defaultSkillsDir) } : {}),
    ...(options.workspaceSkillsDir ? { workspaceSkillsDir: resolve(options.workspaceSkillsDir) } : {}),
  };
}
