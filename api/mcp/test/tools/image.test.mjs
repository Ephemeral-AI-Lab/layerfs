// The `image` kind crosses the MCP boundary as text that is not blank, the
// library's own rule for it: `machine_load_image`'s and `machine_prune`'s
// positional and `sandbox_create`'s option reach the library as they were
// written.
import { test } from "node:test";
import assert from "node:assert/strict";
import { table } from "@layerfs/node";
import { call, connect, workspace } from "../helpers.mjs";
import { InvalidArguments, readArguments } from "../../src/values.js";
import { toolFor } from "../../src/tools.js";

const entry = (family, name) => table.find((spec) => spec.family === family && spec.call === name);
const LOAD = ["machine", "load_image"];
const PRUNE = ["machine", "prune"];
const CREATE = ["sandbox", "create"];
const DIGEST = `sha256:${"a1".repeat(32)}`;
const REFERENCE = "registry.example.com/Library/Postgres:17-Bookworm";
const BLANK = ["", " ", "\t\n", "\u0085", "\u00a0\u3000"];
const WRONG = [...BLANK, 17, true, { base64: Buffer.from("postgres:17").toString("base64") }, ["postgres:17"]];

test("an image reaches load_image, prune and sandbox_create as it was written", () => {
  for (const image of [DIGEST, REFERENCE, "B2".padEnd(64, "0"), "\ufeff"]) {
    assert.deepEqual(readArguments(entry(...LOAD), { machine: "docker", image }), {
      positionals: ["docker", image],
      options: {},
    });
    assert.deepEqual(readArguments(entry(...PRUNE), { machine: "docker", image }), {
      positionals: ["docker", image],
      options: {},
    });
    assert.deepEqual(readArguments(entry(...CREATE), { name: "box", machine: "docker", image }), {
      positionals: ["box"],
      options: { machine: "docker", image },
    });
  }
  assert.deepEqual(readArguments(entry(...LOAD), { machine: "docker", image: " postgres:17 " }), {
    positionals: ["docker", " postgres:17 "],
    options: {},
  });
  assert.deepEqual(readArguments(entry(...PRUNE), { machine: "docker", unused: true }), {
    positionals: ["docker", undefined],
    options: { unused: true },
  });
  assert.deepEqual(readArguments(entry(...CREATE), { name: "box" }), { positionals: ["box"], options: {} });
});

test("an image that is not a string, or is blank, is a protocol error in each of the three calls", () => {
  const calls = [
    [LOAD, (image) => ({ machine: "docker", image }), "argument"],
    [PRUNE, (image) => ({ machine: "docker", image }), "argument"],
    [CREATE, (image) => ({ name: "box", image }), "option"],
  ];
  for (const [[family, name], given, kind] of calls) {
    for (const image of WRONG) {
      const at = `${family}.${name}: ${kind} "image"`;
      assert.throws(
        () => readArguments(entry(family, name), given(image)),
        (error) => error instanceof InvalidArguments && error.message === `${at} must be text that is not blank`,
        `${at}: ${JSON.stringify(image)}`,
      );
    }
  }
});

test("the three schemas advertise image as text that is not blank", () => {
  for (const [[family, name], required] of [
    [LOAD, true],
    [PRUNE, false],
    [CREATE, false],
  ]) {
    const { inputSchema } = toolFor(entry(family, name));
    const { type, pattern } = inputSchema.properties.image;
    assert.equal(type, "string");
    const nonblank = new RegExp(pattern);
    for (const image of BLANK) {
      assert.equal(nonblank.test(image), false, JSON.stringify(image));
    }
    assert.equal(nonblank.test(REFERENCE), true);
    assert.equal(nonblank.test("\ufeff"), true);
    assert.equal(inputSchema.required.includes("image"), required, `${family}.${name}`);
  }
});

test("machine_prune with an image reaches the library, which answers with its own refusals", async () => {
  const box = workspace("image");
  const server = await connect({ root: box.root, profile: "admin" });
  try {
    const prune = async (image) => {
      const { result } = await call(server.client, "machine_prune", { machine: "docker", image });
      assert.equal(result.isError, true, JSON.stringify(result));
      return JSON.parse(result.content[0].text);
    };
    assert.equal((await prune(DIGEST)).error, "Unavailable", "the machine is not running");
    assert.equal((await prune(REFERENCE)).error, "InvalidInput", "the library checks the image itself");
    for (const image of BLANK) {
      await assert.rejects(
        call(server.client, "machine_prune", { machine: "docker", image }),
        (error) => error.code === -32602 && /must be text that is not blank/.test(error.message),
      );
    }
  } finally {
    await server.close();
    box.remove();
  }
});

test("a kind without a reader fails loudly instead of passing its value", () => {
  const spec = { family: "made", call: "up", args: [{ name: "thing", kind: "colour" }], options: [] };
  assert.throws(() => readArguments(spec, { thing: "red" }), /made\.up: no reader for kind "colour"/);
});
