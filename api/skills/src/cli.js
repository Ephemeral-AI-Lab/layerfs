// `layerfs-skills`: install, list, update and uninstall the LayerFS skills
// (develop-in-layerfs, contribute-to-layerfs and maintain-layerfs) in a project,
// for Claude Code and the agents convention.
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { MANIFEST, glyph } from "./files.js";
import { AGENTS, install, inspect, uninstall } from "./installer.js";
import { UsageError, resolveProject } from "./project.js";
import { resolveSkills } from "./skill-source.js";

const USAGE = `Usage: layerfs-skills <command> [options]

Install the LayerFS skills into a project, for Claude Code and for the agents
convention, at project level only: develop-in-layerfs, contribute-to-layerfs
and maintain-layerfs. They link to each other and are always installed together.

Commands
  install     write the skills for the selected agents
  list        show whether each skill is installed, and whether it changed
  update      bring installed copies up to the version this package ships
  uninstall   remove the installed skills

Options
  --project DIR   the project root (default: the current git repository,
                  or the current folder outside one)
  --agent NAME    claude  .claude/skills/<skill>
                  agents  .agents/skills/<skill>
                  repeatable; default: both
  --force         replace or remove a folder that changed since it was
                  installed
  -h, --help      show this help

A folder that differs from the copy recorded at install is never overwritten
or removed without --force: the differing paths are printed instead.

Exit status: 0 done or nothing to do, 1 a folder was kept, 2 wrong command line.`;

const COMMANDS = ["install", "list", "update", "uninstall"];
const AGENT_NAMES = Object.keys(AGENTS);

export function parseArgs(argv) {
  const parsed = { command: null, project: null, agents: [], force: false, help: false };
  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    if (argument === "-h" || argument === "--help") {
      parsed.help = true;
      continue;
    }
    if (argument === "--force") {
      parsed.force = true;
      continue;
    }
    if (argument === "--project" || argument.startsWith("--project=")) {
      const value = argument === "--project" ? argv[(index += 1)] : argument.slice("--project=".length);
      if (value === undefined || value === "") throw new UsageError("--project needs a directory");
      parsed.project = value;
      continue;
    }
    if (argument === "--agent" || argument.startsWith("--agent=")) {
      const value = argument === "--agent" ? argv[(index += 1)] : argument.slice("--agent=".length);
      if (!AGENT_NAMES.includes(value)) {
        throw new UsageError(`--agent must be ${AGENT_NAMES.join(" or ")}, not ${value === undefined ? "nothing" : value}`);
      }
      if (!parsed.agents.includes(value)) parsed.agents.push(value);
      continue;
    }
    if (argument.startsWith("-")) throw new UsageError(`unknown option ${argument}`);
    if (parsed.command !== null) throw new UsageError(`unexpected argument ${argument}`);
    if (!COMMANDS.includes(argument)) throw new UsageError(`unknown command ${argument}`);
    parsed.command = argument;
  }
  if (parsed.help) return parsed;
  if (parsed.command === null) throw new UsageError("a command is required");
  if (parsed.agents.length === 0) parsed.agents = [...AGENT_NAMES];
  return parsed;
}

function out(text = "") {
  process.stdout.write(`${text}\n`);
}

function count(total, word) {
  return `${total} ${word}${total === 1 ? "" : "s"}`;
}

function printChanged(changed) {
  for (const entry of changed) out(`    ${glyph(entry.kind)} ${entry.path}`);
}

function printInstall(agent, dir, result) {
  out(`${agent}  ${dir}`);
  if (result.state === "not-folder") {
    out("  kept: a file is in the way; move it away");
    return true;
  }
  if (result.state === "missing") {
    out("  not installed: run `layerfs-skills install`");
    return false;
  }
  if (result.state === "installed") {
    out(`  installed ${count(result.written.length, "file")}`);
    for (const relative of result.written) out(`    + ${relative}`);
    return false;
  }
  if (result.state === "updated" || result.state === "replaced") {
    const verb = result.state === "updated" ? "updated" : "replaced";
    out(`  ${verb}: ${count(result.written.length, "file")} written, ${count(result.removed.length, "file")} removed`);
    for (const relative of result.written) out(`    + ${relative}`);
    for (const relative of result.removed) out(`    - ${relative}`);
    return false;
  }
  if (result.state === "current") {
    out(result.written.length === 0 ? "  up to date" : "  up to date (install record written)");
    return false;
  }
  out("  kept: this folder changed since it was installed; --force replaces it");
  printChanged(result.changed);
  return true;
}

function printList(agent, dir, status) {
  out(`${agent}  ${dir}`);
  if (status.state === "missing") {
    out("  not installed");
    return;
  }
  if (status.state === "current") {
    out("  up to date");
    return;
  }
  if (status.state === "outdated") {
    out("  outdated: run `layerfs-skills update`");
    return;
  }
  if (status.state === "not-folder") {
    out("  not a skill folder: a file is in the way");
    return;
  }
  out("  changed since it was installed");
  printChanged(status.changed);
}

function printUninstall(agent, dir, result) {
  out(`${agent}  ${dir}`);
  if (result.state === "not-folder") {
    out("  kept: a file is in the way; move it away");
    return true;
  }
  if (result.state === "missing") {
    out("  not installed");
    return false;
  }
  if (result.state === "removed") {
    out(`  removed ${count(result.files.length, "file")}`);
    return false;
  }
  out("  kept: this folder changed since it was installed; --force removes it");
  printChanged(result.changed);
  return true;
}

export async function main(argv) {
  let parsed;
  try {
    parsed = parseArgs(argv);
  } catch (error) {
    if (!(error instanceof UsageError)) throw error;
    process.stderr.write(`layerfs-skills: ${error.message}\n\n${USAGE}\n`);
    return 2;
  }
  if (parsed.help) {
    process.stdout.write(`${USAGE}\n`);
    return 0;
  }
  const packageRoot = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
  const meta = JSON.parse(readFileSync(path.join(packageRoot, "package.json"), "utf8"));
  let skills;
  let project;
  try {
    skills = resolveSkills(packageRoot);
    project = resolveProject(parsed.project);
  } catch (error) {
    if (!(error instanceof UsageError)) throw error;
    process.stderr.write(`layerfs-skills: ${error.message}\n\n${USAGE}\n`);
    return 2;
  }
  out(`@layerfs/skills ${meta.version}: ${parsed.command} ${project}`);
  let kept = false;
  for (const agent of parsed.agents) {
    for (const skill of skills) {
      const dir = path.join(project, AGENTS[agent], skill.name);
      if (parsed.command === "list") {
        printList(agent, dir, inspect(dir, skill.hashes));
      } else if (parsed.command === "uninstall") {
        kept = printUninstall(agent, dir, uninstall(dir, skill, { force: parsed.force })) || kept;
      } else {
        const create = parsed.command === "install";
        kept = printInstall(agent, dir, install(dir, skill, meta, { force: parsed.force, create })) || kept;
      }
    }
  }
  return kept ? 1 : 0;
}
