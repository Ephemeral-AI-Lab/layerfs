// What the package says about itself: its licence is the repository's, its
// typings are what the call table gives, and the files it ships are the ones
// it means to.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import * as layerfs from "../../src/index.js";
import { families, table } from "../../src/index.js";
import { render } from "../../../scripts/node-types.mjs";

const here = (path) => fileURLToPath(new URL(path, import.meta.url));
const manifest = JSON.parse(readFileSync(here("../../package.json"), "utf8"));

test("the licence is the repository's MIT, shipped with the package", () => {
  const licence = readFileSync(here("../../LICENSE"), "utf8");
  assert.equal(licence, readFileSync(here("../../../../LICENSE"), "utf8"), "the package LICENSE is the repository's");
  assert.match(licence, /^MIT License/);
  assert.equal(manifest.license, "MIT");
  assert.ok(manifest.files.includes("LICENSE"));
});

test("the package names its repository, platform and npm page", () => {
  assert.deepEqual(manifest.os, ["darwin", "linux"]);
  assert.deepEqual(manifest.cpu, ["x64", "arm64"]);
  assert.equal(manifest.libc, undefined);
  assert.deepEqual(manifest.optionalDependencies, {
    "@layerfs/node-darwin-arm64": manifest.version,
    "@layerfs/node-darwin-x64": manifest.version,
    "@layerfs/node-linux-x64-gnu": manifest.version,
    "@layerfs/node-linux-arm64-gnu": manifest.version,
  });
  assert.equal(manifest.repository.type, "git");
  assert.equal(manifest.repository.url, "git+https://github.com/Ephemeral-AI-Lab/layerfs.git");
  assert.equal(manifest.repository.directory, "api/node");
  assert.equal(manifest.homepage, "https://layerfs.ai/");
  assert.equal(manifest.bugs.url, "https://github.com/Ephemeral-AI-Lab/layerfs/issues");
  assert.ok(Array.isArray(manifest.keywords) && manifest.keywords.length >= 5);
  assert.ok(manifest.description.length > 0 && !manifest.description.includes("#533"));
});

test("index.d.ts is exactly what the call table generates", () => {
  assert.equal(readFileSync(here("../../src/index.d.ts"), "utf8"), render(table), "run node api/scripts/node-types.mjs");
  assert.equal(manifest.types, "./src/index.d.ts");
  assert.equal(manifest.exports["."].types, "./src/index.d.ts");
});

test("CallOptions names caller and no author", () => {
  const types = readFileSync(here("../../src/index.d.ts"), "utf8");
  assert.ok(types.includes("  caller?: string;"));
  assert.ok(!types.includes("  author?: string;"));
  assert.ok(types.includes("LAYERFS_CALLER"));
  assert.ok(!types.includes("LAYERFS_AUTHOR"));
});

test("every family is a named export, as the typings declare it", () => {
  const types = readFileSync(here("../../src/index.d.ts"), "utf8");
  for (const family of families) {
    assert.equal(layerfs[family], layerfs.default[family], `${family} is a named export`);
    assert.equal(typeof layerfs[family]?.[table.find((c) => c.family === family).call], "function", family);
    assert.ok(types.includes(`\nexport const ${family}: `), `index.d.ts declares ${family}`);
  }
});

test("every call, argument and option of the table is in the typings", () => {
  const types = readFileSync(here("../../src/index.d.ts"), "utf8");
  const pascal = (word) => word.replace(/(^|_)([a-z])/g, (_, __, letter) => letter.toUpperCase());
  // the annotation each table kind is written as; a call's own options
  // interface must name its options with exactly these (#691: `branch.publish`
  // takes `expected_base`, `expected_head` and `force`).
  const ARGUMENT = {
    project: "string", name: "string", text: "string", int: "WholeNumber", bool: "boolean",
    size: "Size", content: "Content", json: "Value", image: "string",
  };
  const FUNCTION = { on_progress: "ProgressHandler" };
  const FILE_OPTION = {
    "file.edit.old_string": "string | readonly string[]",
    "file.edit.new_string": "string | readonly string[]",
    "file.grep.paths": "readonly string[]",
    "file.glob.patterns": "readonly string[]",
  };
  for (const spec of table) {
    const block = types.split(`export interface ${pascal(spec.family)}Family {\n`)[1].split("\n}\n")[0];
    // the overloads that take the options right after the required positionals
    // come first; the full signature is the last
    const lines = block.split("\n").filter((text) => text.startsWith(`  ${spec.call}(`));
    const line = lines.at(-1);
    assert.ok(lines.length > 0 && lines.every((text) => text.endsWith("): Promise<Result>;")), `${spec.family}.${spec.call}`);
    assert.ok(block.includes(`  /** ${spec.help} */\n${lines[0]}`), `${spec.family}.${spec.call} help`);
    for (const arg of spec.args) assert.ok(line.includes(`${arg.name}${arg.optional ? "?" : ""}: `), `${spec.family}.${spec.call}(${arg.name})`);
    // a migrated call's sections are the words its own `with` takes
    const sections = Object.keys(spec.form?.with ?? {});
    if (spec.options.length === 0 && sections.length === 0) {
      assert.ok(line.endsWith("options?: CallOptions): Promise<Result>;"), `${spec.family}.${spec.call}: CallOptions`);
      continue;
    }
    const name = `${pascal(spec.family)}${pascal(spec.call)}Options`;
    // a call with a required option may not leave its options off
    const mark = spec.options.some((opt) => opt.required) ? "" : "?";
    assert.ok(line.endsWith(`options${mark}: ${name}): Promise<Result>;`), `${spec.family}.${spec.call}: options${mark}.${name}`);
    const declaration = `export interface ${name} extends CallOptions {\n`;
    const at = types.indexOf(declaration);
    assert.ok(at >= 0, `${spec.family}.${spec.call}: no ${name} interface`);
    const declared = types.slice(at + declaration.length).split("\n}\n")[0];
    const wanted = spec.options.map((opt) => {
      const key = `${spec.family}.${spec.call}.${opt.name}`;
      // a text option the shell takes more than once (repeat) is one text
      // or a list of them, as scripts/node-types.mjs writes it
      const repeated = opt.kind === "text" && opt.repeat ? "string | readonly string[]" : undefined;
      const type = FILE_OPTION[key] ?? repeated ?? (opt.kind === "function" ? FUNCTION[opt.name] : ARGUMENT[opt.kind]);
      assert.ok(type, `${spec.family}.${spec.call}: no typings for ${opt.kind} option ${opt.name}`);
      return `  ${opt.name}${opt.required ? "" : "?"}: ${type};`;
    });
    if (sections.length > 0) wanted.push(`  with?: readonly (${sections.map((name) => JSON.stringify(name)).join(" | ")})[];`);
    assert.equal(declared, wanted.join("\n"), `${spec.family}.${spec.call}: ${name} options`);
    for (const opt of spec.options) assert.ok(types.includes(`  ${opt.name}${opt.required ? "" : "?"}: `), `${spec.family}.${spec.call} ${opt.name}`);
  }
});

test("the package ships source, typings and licence without a local addon, and requires Node 22", () => {
  assert.equal(manifest.engines.node, ">=22");
  assert.equal(manifest.scripts.prepack, undefined);
  const pack = spawnSync("npm", ["pack", "--dry-run", "--json"], { cwd: here("../.."), encoding: "utf8", timeout: 60_000 });
  assert.equal(pack.status, 0, pack.stderr);
  const files = JSON.parse(pack.stdout)[0].files.map((file) => file.path).sort();
  const expected = ["LICENSE", "README.md", "package.json", "src/errors.js", "src/index.d.ts", "src/index.js", "src/native.js", "src/values.js"];
  assert.deepEqual(files, expected.sort(), `the tarball is exactly ${expected.join(", ")}`);
});
