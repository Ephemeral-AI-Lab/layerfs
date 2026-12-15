// The caller surface of the generated MCP tools: the server process names one
// caller for every call, so no tool takes a per-call `caller` or the old
// `author`; caller-aware list filters are schema properties once their table
// entries declare them.
import { test } from "node:test";
import assert from "node:assert/strict";
import { table } from "@layerfs/node";
import { toolsOf, globalOptions } from "../../src/tools.js";
import { readArguments } from "../../src/values.js";

test("no tool schema has caller or author", () => {
  const tools = toolsOf(table);
  assert.equal(tools.length, table.length);
  for (const tool of tools) {
    const properties = tool.inputSchema.properties;
    assert.equal(tool.inputSchema.additionalProperties, false, tool.name);
    assert.equal(properties.caller, undefined, tool.name);
    assert.equal(properties.author, undefined, tool.name);
  }
});

test("caller and author are unknown arguments before the call", () => {
  const spec = table.find((entry) => entry.family === "store" && entry.call === "list");
  assert.throws(() => readArguments(spec, { caller: "mcp-caller" }), /unknown argument "caller"/);
  assert.throws(() => readArguments(spec, { author: "mcp-caller" }), /unknown argument "author"/);
});

test("home_log and workspace_list expose the caller-aware filters", () => {
  const tools = new Map(toolsOf(table).map((tool) => [tool.name, tool]));
  for (const [name, properties] of [
    ["home_log", ["by", "workspace", "store", "not_by", "not_tag", "untagged", "writes"]],
    ["workspace_list", ["project", "by"]],
  ]) {
    const schema = tools.get(name)?.inputSchema.properties;
    assert.ok(schema, name);
    for (const property of properties) assert.ok(schema[property], `${name}.${property}`);
  }
});

test("the global schema has no per-call caller property", () => {
  const options = globalOptions({ family: "store", call: "list" });
  assert.equal(options.caller, undefined);
  assert.equal(options.author, undefined);
  assert.equal(options.detail.type, "boolean");
});
