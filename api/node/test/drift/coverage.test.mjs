// docs/architecture/api/calls/coverage.md holds a matrix generated from the three front ends'
// own call lists (api/scripts/coverage-doc.mjs): this fails when the committed block is not what
// they give now, or when a front end lacks a call or disagrees with the Node table (#32). MCP's
// column is derived from the generated tool list and the profile buckets of api/mcp.
// Needs the built addon and the built command; without them the tests that collect them are
// skipped with the reason, never passed.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { FAIL_ON_USAGE, collect, document, expectedCli, locate, parseCliUsage, render, splice } from "../../../scripts/coverage-doc.mjs";

let view = null;
let skip = false;
try {
  view = await collect(locate());
} catch (error) {
  skip = `cannot collect the three front ends: ${error.message}`;
}

test("coverage.md is what the front ends' own call lists give", { skip }, () => {
  const { block, problems } = render(view);
  assert.deepEqual(problems, []);
  const current = readFileSync(document, "utf8");
  assert.equal(splice(current, block), current, "run node api/scripts/coverage-doc.mjs");
});


test("file-tool usage preserves the value words of short switches", () => {
  assert.deepEqual(parseCliUsage(" [-m msg] [-A N] [-B N] [-C N]").options, [
    "-m msg", "-A N", "-B N", "-C N",
  ]);
  assert.deepEqual(parseCliUsage(" [-m] [-A] [-B] [-C]").options, ["-m", "-A", "-B", "-C"]);
});

test("file-tool usage distinguishes a variadic path and an optional patch source", () => {
  assert.deepEqual(parseCliUsage(" [path ...]").positionals, [
    { name: "path", optional: true, variadic: true },
  ]);
  assert.deepEqual(parseCliUsage(" [path]").positionals, [
    { name: "path", optional: true, variadic: false },
  ]);
  assert.deepEqual(parseCliUsage(" [--patch [<file>|-]] [--from <file>]"), {
    positionals: [], options: ["--patch [<file>|-]"], from: true,
  });
  assert.deepEqual(parseCliUsage(" [--patch <file>] [--from <file>]"), {
    positionals: [], options: ["--patch"], from: true,
  });
});

test("doctor usage keeps the words --fail-on takes, and a changed word differs", () => {
  const doctor = { family: "home", call: "doctor", args: [], options: [] };
  const usage = " [--fail-on never|error|warning|not_checked]";
  assert.deepEqual(parseCliUsage(usage).options, [FAIL_ON_USAGE]);
  assert.ok(expectedCli(doctor).options.includes(FAIL_ON_USAGE));
  assert.deepEqual(parseCliUsage(usage), expectedCli(doctor));
  assert.notDeepEqual(parseCliUsage(" [--fail-on never|error|warning]"), expectedCli(doctor));
});

test("a call missing from a front end, or one that differs, is a problem and changes the block", { skip }, () => {
  const { block } = render(view);
  // A call that takes an argument: the table's first entry, `home.init`,
  // takes none.
  const nodeSpec = view.node.table.find((spec) => spec.args.length > 0);
  const name = `${nodeSpec.family}.${nodeSpec.call}`;

  const noCli = structuredClone(view);
  delete noCli.cli[name];
  assert.match(render(noCli).problems.join("\n"), new RegExp(`${name}: no command`));
  assert.notEqual(render(noCli).block, block);

  const otherFlag = structuredClone(view);
  otherFlag.cli[name].options.push("bogus");
  assert.match(render(otherFlag).problems.join("\n"), new RegExp(`${name}: the command line differs`));

  const extra = structuredClone(view);
  extra.cli["file.bogus"] = { positionals: [], options: [], from: false };
  assert.match(render(extra).problems.join("\n"), /file\.bogus: a call of a front end that the Node table does not have/);

  const tool = `${nodeSpec.family}_${nodeSpec.call}`;
  const noMcp = structuredClone(view);
  delete noMcp.mcp.tools[tool];
  assert.match(render(noMcp).problems.join("\n"), new RegExp(`${name}: no MCP tool`));
  assert.notEqual(render(noMcp).block, block);

  const otherSchema = structuredClone(view);
  otherSchema.mcp.tools[tool].inputSchema.properties.renamed = { type: "string" };
  assert.match(render(otherSchema).problems.join("\n"), new RegExp(`${name}: the MCP tool's schema or description differs`));

  const workTool = view.mcp.work[0];
  const workName = workTool.replace("_", ".");
  const noWork = structuredClone(view);
  noWork.mcp.work = noWork.mcp.work.filter((entry) => entry !== workTool);
  assert.match(render(noWork).problems.join("\n"), new RegExp(`${workName}: the MCP work profile does not list it`));

  const adminInWork = structuredClone(view);
  const adminSpec = view.node.table.find((spec) => `${spec.family}_${spec.call}` !== tool && !view.mcp.work.includes(`${spec.family}_${spec.call}`));
  if (adminSpec) {
    adminInWork.mcp.work.push(`${adminSpec.family}_${adminSpec.call}`);
    assert.match(render(adminInWork).problems.join("\n"), /the MCP work profile lists an admin call/);
  }
});
