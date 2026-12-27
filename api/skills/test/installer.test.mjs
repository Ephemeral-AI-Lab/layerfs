// The installer's tests: every case in its own temporary project, driven
// through the command line Node spawns from the package's bin.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  appendFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const cli = fileURLToPath(new URL("../bin/layerfs-skills", import.meta.url));
const packageRoot = path.dirname(path.dirname(cli));
const repoSkills = path.resolve(packageRoot, "../../skills");
const repoSkill = path.join(repoSkills, "develop-in-layerfs");
const MANIFEST = ".layerfs-skills.json";
const SKILLS = ["develop-in-layerfs", "contribute-to-layerfs", "maintain-layerfs"];
const FORMATS = [".claude/skills", ".agents/skills"];
const CLAUDE = ".claude/skills/develop-in-layerfs";
const AGENTS = ".agents/skills/develop-in-layerfs";
const CLAUDE_CONTRIBUTE = ".claude/skills/contribute-to-layerfs";

function temporaryProject(t) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "layerfs-skills-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function run(args, options = {}) {
  return spawnSync(process.execPath, [cli, ...args], {
    cwd: options.cwd === undefined ? packageRoot : options.cwd,
    encoding: "utf8",
    timeout: 60_000,
  });
}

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

function occurrences(text, needle) {
  return text.split(needle).length - 1;
}

test("install writes every skill for both formats and records each install", (t) => {
  const project = temporaryProject(t);
  const result = run(["install", "--project", project]);
  assert.equal(result.status, 0, result.stderr);
  for (const format of FORMATS) {
    for (const name of SKILLS) {
      const relative = `${format}/${name}`;
      const root = path.join(project, relative);
      const source = path.join(repoSkills, name);
      assert.equal(readFileSync(path.join(root, "SKILL.md"), "utf8"), readFileSync(path.join(source, "SKILL.md"), "utf8"));
      assert.deepEqual(tree(root).filter((file) => file !== MANIFEST), tree(source), `${relative} holds the whole skill`);
      assert.equal(JSON.parse(readFileSync(path.join(root, MANIFEST), "utf8")).skill, name, `${relative} records its skill`);
      assert.match(result.stdout, new RegExp(relative.replaceAll(".", "\\.").replaceAll("/", "\\/")));
    }
  }
  assert.match(result.stdout, /\+ SKILL\.md/);
});

test("contribute-to-layerfs finds develop-in-layerfs beside it once installed", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project, "--agent", "claude"]).status, 0);
  const contribute = path.join(project, CLAUDE_CONTRIBUTE);
  const links = [...readFileSync(path.join(contribute, "SKILL.md"), "utf8").matchAll(/\]\((\.\.\/develop-in-layerfs\/[^)#]+)/g)];
  assert.ok(links.length > 0, "SKILL.md links to develop-in-layerfs");
  for (const [, link] of links) assert.ok(existsSync(path.join(contribute, link)), link);
});

test("maintain-layerfs finds contribute-to-layerfs beside it once installed", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project, "--agent", "claude"]).status, 0);
  const review = path.join(project, ".claude/skills/maintain-layerfs");
  const links = [...readFileSync(path.join(review, "SKILL.md"), "utf8").matchAll(/\]\((\.\.\/contribute-to-layerfs\/[^)#]+)/g)];
  assert.ok(links.length > 0, "SKILL.md links to contribute-to-layerfs");
  for (const [, link] of links) assert.ok(existsSync(path.join(review, link)), link);
});

test("list reports every install up to date and one not installed", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project, "--agent", "claude"]).status, 0);
  const result = run(["list", "--project", project]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(occurrences(result.stdout, "up to date"), SKILLS.length);
  assert.equal(occurrences(result.stdout, "not installed"), SKILLS.length);
  assert.match(result.stdout, /agents {2}.*\.agents/);
});

test("update restores a file a previous version did not ship", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project]).status, 0);
  const claude = path.join(project, CLAUDE);
  const manifestPath = path.join(claude, MANIFEST);
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  delete manifest.files["references/setup.md"];
  writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
  unlinkSync(path.join(claude, "references/setup.md"));

  const result = run(["update", "--project", project]);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /updated: 1 file written, 0 files removed/);
  assert.match(result.stdout, /\+ references\/setup\.md/);
  assert.ok(existsSync(path.join(claude, "references/setup.md")));
  assert.equal(readFileSync(path.join(claude, "references/setup.md"), "utf8"), readFileSync(path.join(repoSkill, "references/setup.md"), "utf8"));
});

test("update leaves a project it never installed alone", (t) => {
  const project = temporaryProject(t);
  const result = run(["update", "--project", project]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(occurrences(result.stdout, "not installed"), SKILLS.length * FORMATS.length);
  for (const format of FORMATS) assert.ok(!existsSync(path.join(project, format)), format);
});

test("a folder the user changed is kept, and the differing paths printed", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project]).status, 0);
  const skill = path.join(project, CLAUDE, "SKILL.md");
  appendFileSync(skill, "\n<!-- local note -->\n");

  const listed = run(["list", "--project", project]);
  assert.equal(listed.status, 0, listed.stderr);
  assert.match(listed.stdout, /changed since it was installed/);
  assert.match(listed.stdout, /~ SKILL\.md/);

  const installed = run(["install", "--project", project]);
  assert.equal(installed.status, 1);
  assert.match(installed.stdout, /--force replaces it/);
  assert.match(installed.stdout, /~ SKILL\.md/);
  assert.match(readFileSync(skill, "utf8"), /local note/);

  assert.equal(run(["update", "--project", project]).status, 1);
  assert.equal(run(["uninstall", "--project", project]).status, 1);
  assert.ok(existsSync(path.join(project, CLAUDE, "SKILL.md")));
});

test("--force replaces the changed folder", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project]).status, 0);
  const claude = path.join(project, CLAUDE);
  appendFileSync(path.join(claude, "SKILL.md"), "\n<!-- local note -->\n");
  writeFileSync(path.join(claude, "notes.md"), "mine\n");

  const result = run(["install", "--project", project, "--force"]);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /replaced:/);
  assert.match(result.stdout, /- notes\.md/);
  assert.equal(readFileSync(path.join(claude, "SKILL.md"), "utf8"), readFileSync(path.join(repoSkill, "SKILL.md"), "utf8"));
  assert.ok(!existsSync(path.join(claude, "notes.md")));
});

test("uninstall removes clean installs and refuses changed ones without --force", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project]).status, 0);
  appendFileSync(path.join(project, AGENTS, "SKILL.md"), "\n<!-- local note -->\n");

  const refused = run(["uninstall", "--project", project]);
  assert.equal(refused.status, 1);
  assert.match(refused.stdout, /--force removes it/);
  assert.ok(existsSync(path.join(project, AGENTS, "SKILL.md")));
  assert.ok(!existsSync(path.join(project, CLAUDE)), "the clean format was removed");

  const forced = run(["uninstall", "--project", project, "--force"]);
  assert.equal(forced.status, 0, forced.stderr);
  assert.equal(occurrences(forced.stdout, "removed"), 1);
  assert.ok(!existsSync(path.join(project, AGENTS)));
});

test("uninstall on a clean install removes it without --force", (t) => {
  const project = temporaryProject(t);
  assert.equal(run(["install", "--project", project]).status, 0);
  const result = run(["uninstall", "--project", project]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(occurrences(result.stdout, "not installed"), 0);
  assert.equal(occurrences(result.stdout, "removed"), SKILLS.length * FORMATS.length);
  for (const format of FORMATS) {
    for (const name of SKILLS) assert.ok(!existsSync(path.join(project, format, name)), `${format}/${name}`);
  }
});

test("--agent installs one format only", (t) => {
  const project = temporaryProject(t);
  const result = run(["install", "--project", project, "--agent", "claude"]);
  assert.equal(result.status, 0, result.stderr);
  assert.ok(existsSync(path.join(project, CLAUDE, "SKILL.md")));
  assert.ok(existsSync(path.join(project, CLAUDE_CONTRIBUTE, "SKILL.md")));
  assert.ok(!existsSync(path.join(project, ".agents")));
});

test("without --project the current git repository is used", (t) => {
  const probe = spawnSync("git", ["--version"], { encoding: "utf8" });
  if (probe.status !== 0) {
    t.skip("git is not installed");
    return;
  }
  const project = temporaryProject(t);
  const init = spawnSync("git", ["init", "-q", project], { encoding: "utf8" });
  assert.equal(init.status, 0, init.stderr);
  const nested = path.join(project, "src");
  mkdirSync(nested);

  const result = run(["install"], { cwd: nested });
  assert.equal(result.status, 0, result.stderr);
  assert.ok(existsSync(path.join(project, CLAUDE, "SKILL.md")));
  assert.match(result.stdout, new RegExp(project.replaceAll(/[.*+?^${}()|[\]\\]/g, "\\$&")));
});

test("an empty folder is installed into", (t) => {
  const project = temporaryProject(t);
  mkdirSync(path.join(project, CLAUDE), { recursive: true });
  const result = run(["install", "--project", project, "--agent", "claude"]);
  assert.equal(result.status, 0, result.stderr);
  assert.ok(existsSync(path.join(project, CLAUDE, "SKILL.md")));
});

test("a file in the way is kept", (t) => {
  const project = temporaryProject(t);
  mkdirSync(path.join(project, ".claude/skills"), { recursive: true });
  writeFileSync(path.join(project, CLAUDE), "not a folder\n");

  const install = run(["install", "--project", project, "--agent", "claude"]);
  assert.equal(install.status, 1);
  assert.match(install.stdout, /file is in the way/);
  assert.equal(readFileSync(path.join(project, CLAUDE), "utf8"), "not a folder\n");

  const removed = run(["uninstall", "--project", project, "--agent", "claude"]);
  assert.equal(removed.status, 1);
  assert.ok(existsSync(path.join(project, CLAUDE)));
});

test("a wrong command line exits 2 and writes nothing", (t) => {
  const project = temporaryProject(t);
  assert.equal(run([]).status, 2);
  assert.equal(run(["frobnicate", "--project", project]).status, 2);
  assert.equal(run(["install", "--project", project, "--agent", "codex"]).status, 2);
  assert.equal(run(["install", "--project", path.join(project, "absent")]).status, 2);
  assert.ok(!existsSync(path.join(project, CLAUDE)));
});
