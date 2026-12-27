// The package's own tests: metadata, the build step that carries the skills,
// and the exact formats it installs.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { AGENTS } from "../src/installer.js";
import { SKILL_NAMES } from "../src/skill-source.js";

const packageRoot = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const repoRoot = path.resolve(packageRoot, "../..");
const repoSkills = path.join(repoRoot, "skills");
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
  assert.deepEqual(AGENTS, { claude: ".claude/skills", agents: ".agents/skills" });
});

test("the three skills ship, develop-in-layerfs first", () => {
  assert.deepEqual(SKILL_NAMES, ["develop-in-layerfs", "contribute-to-layerfs", "maintain-layerfs"]);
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

function build(destination) {
  return spawnSync(process.execPath, [path.join(packageRoot, "scripts/build-skill.mjs"), "--to", destination], {
    encoding: "utf8",
    timeout: 60_000,
  });
}

test("the build step copies every repository skill it ships", (t) => {
  const destination = path.join(temporaryDir(t), "skill");
  const result = build(destination);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout.match(/^copied \d+ files from /gm).length, SKILL_NAMES.length);
  assert.deepEqual(readdirSync(destination).sort(), [...SKILL_NAMES].sort());
  for (const name of SKILL_NAMES) {
    assert.deepEqual(tree(path.join(destination, name)), tree(path.join(repoSkills, name)), name);
    assert.equal(
      readFileSync(path.join(destination, name, "SKILL.md"), "utf8"),
      readFileSync(path.join(repoSkills, name, "SKILL.md"), "utf8"),
    );
  }
});

test("the build step refuses to overwrite the repository's skills", () => {
  const named = build(repoSkills);
  assert.equal(named.status, 1);
  assert.match(named.stderr, /a folder named skill/);
  const nested = build(path.join(repoSkills, "develop-in-layerfs", "skill"));
  assert.equal(nested.status, 1);
  assert.match(nested.stderr, /overlaps the repository's skill folder/);
  for (const name of SKILL_NAMES) assert.ok(existsSync(path.join(repoSkills, name, "SKILL.md")), name);
  assert.ok(!existsSync(path.join(repoSkills, "develop-in-layerfs", "skill")));
});
