// The package's own tests: metadata, the build step that carries the skill,
// and the exact formats it installs.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { AGENTS } from "../src/installer.js";

const packageRoot = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const repoRoot = path.resolve(packageRoot, "../..");
const repoSkill = path.join(repoRoot, "skills/develop-in-layerfs");
const manifest = JSON.parse(readFileSync(path.join(packageRoot, "package.json"), "utf8"));

function tree(root) {
  const files = [];
  const visit = (dir, prefix) => {
    const entries = readdirSync(dir, { withFileTypes: true }).sort((left, right) => left.name.localeCompare(right.name));
    for (const entry of entries) {
      const relative = prefix === "" ? entry.name : `${prefix}/${entry.name}`;
      if (entry.isDirectory()) visit(path.join(dir, entry.name), relative);
      else files.push(relative);
    }
  };
  visit(root, "");
  return files.sort();
}

function temporaryDir(t) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "layerfs-skills-build-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test("the two supported formats are project-level only", () => {
  assert.deepEqual(AGENTS, {
    claude: ".claude/skills/develop-in-layerfs",
    agents: ".agents/skills/develop-in-layerfs",
  });
});

test("the package names itself, its binary and its engine", () => {
  assert.equal(manifest.name, "@layerfs/skills");
  assert.equal(manifest.type, "module");
  assert.deepEqual(manifest.bin, { "layerfs-skills": "bin/layerfs-skills" });
  assert.equal(manifest.engines.node, ">=22");
  assert.equal(manifest.license, "MIT");
  assert.equal(manifest.repository.directory, "api/skills");
  assert.equal(manifest.publishConfig.access, "public");
  assert.equal(manifest.dependencies, undefined, "standard library only");
  assert.ok(manifest.files.includes("skill"), "the built skill is in the tarball");
  assert.ok(manifest.files.includes("src"));
  assert.ok(manifest.files.includes("bin/layerfs-skills"));
});

test("the licence is the repository's MIT", () => {
  assert.equal(readFileSync(path.join(packageRoot, "LICENSE"), "utf8"), readFileSync(path.join(repoRoot, "LICENSE"), "utf8"));
});

test("the built copy is generated, not committed", () => {
  const ignored = readFileSync(path.join(packageRoot, ".gitignore"), "utf8").split("\n").map((line) => line.trim());
  assert.ok(ignored.includes("skill/"), "skill/ is git-ignored");
});

test("the build step copies the repository skill", (t) => {
  const destination = path.join(temporaryDir(t), "skill", "develop-in-layerfs");
  const result = spawnSync(process.execPath, [path.join(packageRoot, "scripts/build-skill.mjs"), "--to", destination], {
    encoding: "utf8",
    timeout: 60_000,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /^copied \d+ files from /);
  assert.deepEqual(tree(destination), tree(repoSkill));
  assert.equal(
    readFileSync(path.join(destination, "SKILL.md"), "utf8"),
    readFileSync(path.join(repoSkill, "SKILL.md"), "utf8"),
  );
});

test("the build step refuses to overwrite the repository's skill", () => {
  const result = spawnSync(process.execPath, [path.join(packageRoot, "scripts/build-skill.mjs"), "--to", repoSkill], {
    encoding: "utf8",
    timeout: 60_000,
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /repository's skill folder/);
  assert.ok(existsSync(path.join(repoSkill, "SKILL.md")));
});
