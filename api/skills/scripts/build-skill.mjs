#!/usr/bin/env node
// Copy the repository's skills/develop-in-layerfs into the package, so
// `npm pack` carries the skill. The copy is generated and git-ignored: no
// fourth permanent copy lives in the repository.
import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SKILL_NAME = "develop-in-layerfs";
const packageRoot = path.dirname(path.dirname(fileURLToPath(import.meta.url)));

function findSource(start) {
  let dir = path.resolve(start);
  for (;;) {
    const candidate = path.join(dir, "skills", SKILL_NAME);
    if (existsSync(path.join(candidate, "SKILL.md"))) return candidate;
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
  let destination = path.join(packageRoot, "skill", SKILL_NAME);
  for (let index = 0; index < argv.length; index += 1) {
    if (argv[index] !== "--to") throw new Error(`unknown option ${argv[index]}`);
    const value = argv[(index += 1)];
    if (value === undefined || value === "") throw new Error("--to needs a directory");
    destination = path.resolve(value);
  }
  return destination;
}

// The build owns one generated folder: the packaged skill, or an explicit --to
// path. Refuse the destinations where deleting it could reach source.
function checkDestination(destination, source) {
  const resolved = path.resolve(destination);
  if (resolved === path.parse(resolved).root) throw new Error("refusing to build into the filesystem root");
  if (path.basename(resolved) !== SKILL_NAME) throw new Error(`the destination must end in ${SKILL_NAME}: ${resolved}`);
  if (resolved === path.resolve(source)) throw new Error("the destination is the repository's skill folder");
  if (resolved.startsWith(`${path.resolve(source)}${path.sep}`)) throw new Error("the destination is inside the repository's skill folder");
  if (path.resolve(source).startsWith(`${resolved}${path.sep}`)) throw new Error("the destination would remove the repository's skill folder");
  if (resolved === packageRoot) throw new Error("the destination is the package root");
  return resolved;
}

function main(argv) {
  const destination = parse(argv);
  const source = findSource(path.dirname(packageRoot));
  if (source === null) throw new Error(`the repository skill skills/${SKILL_NAME} was not found above ${packageRoot}`);
  if (!statSync(source).isDirectory()) throw new Error(`not a directory: ${source}`);
  const target = checkDestination(destination, source);
  const total = countFiles(source);
  rmSync(target, { recursive: true, force: true });
  mkdirSync(target, { recursive: true });
  cpSync(source, target, { recursive: true });
  process.stdout.write(`copied ${total} files from ${source} to ${target}\n`);
}

try {
  main(process.argv.slice(2));
} catch (error) {
  process.stderr.write(`build-skill: ${error instanceof Error ? error.message : String(error)}\n`);
  process.exitCode = 1;
}
