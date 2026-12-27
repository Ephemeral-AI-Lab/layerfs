#!/usr/bin/env node
// Copy the repository's skills (skills/develop-in-layerfs,
// skills/contribute-to-layerfs and skills/maintain-layerfs) into the package's skill/ folder, so
// `npm pack` carries them. The copies are generated and git-ignored: no
// fourth permanent copy lives in the repository.
import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SKILL_NAMES = ["develop-in-layerfs", "contribute-to-layerfs", "maintain-layerfs"];
const BUILD_DIR = "skill";
const packageRoot = path.dirname(path.dirname(fileURLToPath(import.meta.url)));

function findSkills(start) {
  let dir = path.resolve(start);
  for (;;) {
    const candidate = path.join(dir, "skills");
    if (SKILL_NAMES.every((name) => existsSync(path.join(candidate, name, "SKILL.md")))) return candidate;
    const parent = path.dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  return null;
}

function countFiles(root) {
  let total = 0;
  for (const entry of readdirSync(root, { withFileTypes: true })) {
    if (entry.isDirectory()) total += countFiles(path.join(root, entry.name));
    else if (entry.isFile()) total += 1;
  }
  return total;
}

function parse(argv) {
  let destination = path.join(packageRoot, BUILD_DIR);
  for (let index = 0; index < argv.length; index += 1) {
    if (argv[index] !== "--to") throw new Error(`unknown option ${argv[index]}`);
    const value = argv[(index += 1)];
    if (value === undefined || value === "") throw new Error("--to needs a directory");
    destination = path.resolve(value);
  }
  return destination;
}

function inside(child, parent) {
  return child === parent || child.startsWith(`${parent}${path.sep}`);
}

// The build owns one generated folder per skill, under the packaged skill/ or
// an explicit --to folder of that name. Refuse destinations where deleting one
// could reach source.
function checkDestination(destination, skills) {
  const resolved = path.resolve(destination);
  const source = path.resolve(skills);
  if (resolved === path.parse(resolved).root) throw new Error("refusing to build into the filesystem root");
  if (path.basename(resolved) !== BUILD_DIR) throw new Error(`the destination must be a folder named ${BUILD_DIR}: ${resolved}`);
  if (resolved === packageRoot) throw new Error("the destination is the package root");
  if (inside(resolved, source) || inside(source, resolved)) {
    throw new Error("the destination overlaps the repository's skill folder");
  }
  return resolved;
}

function main(argv) {
  const destination = parse(argv);
  const skills = findSkills(path.dirname(packageRoot));
  if (skills === null) throw new Error(`the repository skills ${SKILL_NAMES.join(", ")} were not found above ${packageRoot}`);
  const target = checkDestination(destination, skills);
  for (const name of SKILL_NAMES) {
    const source = path.join(skills, name);
    if (!statSync(source).isDirectory()) throw new Error(`not a directory: ${source}`);
    const into = path.join(target, name);
    const total = countFiles(source);
    rmSync(into, { recursive: true, force: true });
    mkdirSync(into, { recursive: true });
    cpSync(source, into, { recursive: true });
    process.stdout.write(`copied ${total} files from ${source} to ${into}\n`);
  }
}

try {
  main(process.argv.slice(2));
} catch (error) {
  process.stderr.write(`build-skill: ${error instanceof Error ? error.message : String(error)}\n`);
  process.exitCode = 1;
}
