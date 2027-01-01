// M4: bytes and whole numbers are lossless across the MCP boundary.
// bytes: base64 in, Buffer in the library, base64 out; the binary file is
// exported and compared byte for byte (file.read itself is text-only in the
// 2.0 call table and refuses binary with `Binary`, which this test asserts).
// integers: the exact wrapper at the ±(2^53-1) boundary, and a decimal string
// argument kept as BigInt; a non-safe JSON number is refused, never rounded.
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { table } from "@layerfs/node";
import { call, connect, value, workspace } from "../helpers.mjs";
import { InvalidArguments, encodeResult, readArguments } from "../../src/values.js";

const BINARY = Buffer.from([0x00, 0x01, 0x02, 0xff, 0xfe, 0x80, 0x7f]);

test("a binary file round-trips byte for byte through file_write and export", async () => {
  const box = workspace("values", { "seed.txt": "seed\n" });
  const server = await connect({ root: box.root, profile: "admin", extra: ["--export-root", box.root] });
  try {
    const run = async (name, args) => value((await call(server.client, name, args)).result);
    await run("store_create", { name: "shop" });
    await run("project_init", { project: "shop/api", folder: box.source });
    await run("branch_fork", { project: "shop/api", name: "feat", from: "main" });

    const write = await run("file_write", {
      project: "shop/api",
      branch: "feat",
      path: "/bin.dat",
      content: { base64: BINARY.toString("base64") },
      message: "binary",
    });
    assert.equal(typeof write.commit, "string");
    assert.equal(write.unchanged, undefined);

    const stat = await run("file_stat", { project: "shop/api", branch: "feat", path: "/bin.dat" });
    assert.equal(stat.size, BINARY.length);

    // file.read answers text only: a binary file says so and its size, never mojibake
    const binary = await run("file_read", { project: "shop/api", branch: "feat", path: "/bin.dat" });
    assert.deepEqual([binary.binary, binary.size, binary.text], [true, BINARY.length, undefined]);

    // the bytes themselves come back out through export, byte for byte
    const exported = await call(server.client, "project_export", {
      project: "shop/api",
      destination: box.out,
      branch: "feat",
    });
    assert.equal(value(exported.result).file_count, 2);
    assert.deepEqual(readFileSync(join(box.out, "bin.dat")), BINARY);

    // and a UTF-8 Buffer is still read back as text
    await run("file_write", {
      project: "shop/api",
      branch: "feat",
      path: "/utf8.txt",
      content: { base64: Buffer.from("héllo\n", "utf8").toString("base64") },
    });
    const text = await run("file_read", { project: "shop/api", branch: "feat", path: "/utf8.txt" });
    assert.equal(text.text, "héllo\n");

    await assert.rejects(
      call(server.client, "file_write", {
        project: "shop/api",
        branch: "feat",
        path: "/bad.bin",
        content: { base64: "not base64!" },
      }),
      (error) => error.code === -32602 && /not base64/.test(error.message),
    );
  } finally {
    await server.close();
    box.remove();
  }
});

test("a whole number beyond ±(2^53-1) is a typed exact string, never a rounded number", () => {
  const max = 9223372036854775807n;
  const min = -9223372036854775808n;
  assert.deepEqual(encodeResult({ max, min, nested: [max] }), {
    max: { $layerfs: "int", value: "9223372036854775807" },
    min: { $layerfs: "int", value: "-9223372036854775808" },
    nested: [{ $layerfs: "int", value: "9223372036854775807" }],
  });
  // and the text survives a JSON round trip without a double in between
  const text = JSON.stringify(encodeResult({ max }));
  assert.equal(JSON.parse(text).max.value, "9223372036854775807");

  assert.deepEqual(encodeResult({ bytes: Buffer.from([0, 0xff]), list: [Buffer.from([1, 2])] }), {
    bytes: { base64: "AP8=" },
    list: [{ base64: "AQI=" }],
  });

  const spec = table.find((entry) => entry.family === "file" && entry.call === "read");
  const read = readArguments(spec, { project: "shop/api", branch: "feat", path: "/x", line: "9223372036854775807" });
  assert.equal(read.options.line, 9223372036854775807n);
  const safe = readArguments(spec, { project: "shop/api", branch: "feat", path: "/x", line: 3 });
  assert.equal(safe.options.line, 3);
  assert.throws(
    () => readArguments(spec, { project: "shop/api", branch: "feat", path: "/x", line: 9223372036854775807 }),
    InvalidArguments,
  );
});

test("a decimal string reaches a real call and a non-safe JSON number is refused", async () => {
  const box = workspace("ints", { "lines.txt": "one\ntwo\nthree\n" });
  const server = await connect({ root: box.root, profile: "admin" });
  try {
    const run = async (name, args) => value((await call(server.client, name, args)).result);
    await run("store_create", { name: "shop" });
    await run("project_init", { project: "shop/api", folder: box.source });
    const read = await run("file_read", {
      project: "shop/api",
      branch: "main",
      path: "/lines.txt",
      line: "2",
      limit: "1",
    });
    assert.equal(read.text, "two\n");

    await assert.rejects(
      call(server.client, "project_list", { limit: 9223372036854775807 }),
      (error) => error.code === -32602 && /safe integer/.test(error.message),
    );
  } finally {
    await server.close();
    box.remove();
  }
});

test("required options are rejected when missing or null, while empty text, arrays and omitted optionals pass", () => {
  const entry = (family, name) => table.find((spec) => spec.family === family && spec.call === name);
  const cases = [
    ["file", "edit", "old_string", { project: "shop/api", branch: "dev", path: "/a.txt", new_string: "b" }],
    ["file", "edit", "new_string", { project: "shop/api", branch: "dev", path: "/a.txt", old_string: "a" }],
    ["store", "attach", "machine", { store: "pg" }],
    ["store", "detach", "machine", { store: "pg" }],
    ["backup", "connect", "access_key", { name: "r2", url: "https://example.invalid/b", secret_key: "sk" }],
    ["backup", "connect", "secret_key", { name: "r2", url: "https://example.invalid/b", access_key: "ak" }],
  ];
  for (const [family, name, missing, base] of cases) {
    const spec = entry(family, name);
    for (const given of [base, { ...base, [missing]: null }]) {
      assert.throws(
        () => readArguments(spec, given),
        (error) => error instanceof InvalidArguments && error.message === `${family}.${name}: required option "${missing}" is missing`,
      );
    }
  }
  assert.deepEqual(
    readArguments(entry("file", "edit"), { project: "shop/api", branch: "dev", path: "/a.txt", old_string: "a", new_string: "", replace_all: null }),
    { positionals: ["shop/api", "dev", "/a.txt"], options: { old_string: "a", new_string: "" } },
  );
  assert.deepEqual(
    readArguments(entry("file", "edit"), { project: "shop/api", branch: "dev", path: "/a.txt", old_string: ["a", "b"], new_string: ["", "d"] }),
    { positionals: ["shop/api", "dev", "/a.txt"], options: { old_string: ["a", "b"], new_string: ["", "d"] } },
  );
  assert.deepEqual(
    readArguments(entry("store", "attach"), { store: "pg", machine: "macos-host", dry_run: null }),
    { positionals: ["pg"], options: { machine: "macos-host" } },
  );
  assert.deepEqual(
    readArguments(entry("backup", "connect"), { name: "r2", url: "https://example.invalid/b", access_key: "ak", secret_key: "" }),
    { positionals: ["r2", "https://example.invalid/b"], options: { access_key: "ak", secret_key: "" } },
  );
});

test("missing required options fail with -32602 over MCP without calling LayerFS", async () => {
  const box = workspace("required-options", { "a.txt": "hello\n" });
  const server = await connect({ root: box.root, profile: "admin" });
  try {
    const run = async (name, args) => value((await call(server.client, name, args)).result);
    await run("store_create", { name: "shop" });
    await run("project_init", { project: "shop/api", folder: box.source });
    await run("branch_fork", { project: "shop/api", name: "feat", from: "main" });

    const logPath = join(box.home, "trace", "calls.jsonl");
    const readLog = () => (existsSync(logPath) ? readFileSync(logPath, "utf8") : "");
    const before = readLog();
    if (process.env.LAYERFS_LOGS !== "0") {
      const logged = before.trim().split("\n").map((line) => JSON.parse(line).argv.slice(0, 2).join("."));
      assert.deepEqual(logged, ["store.create", "project.init", "branch.fork"]);
    }

    for (const [tool, args, message] of [
      ["file_edit", { project: "shop/api", branch: "feat", path: "/a.txt", new_string: "b" }, 'file.edit: required option "old_string" is missing'],
      ["file_edit", { project: "shop/api", branch: "feat", path: "/a.txt", old_string: "hello", new_string: null }, 'file.edit: required option "new_string" is missing'],
      ["store_attach", { store: "shop" }, 'store.attach: required option "machine" is missing'],
      ["store_detach", { store: "shop" }, 'store.detach: required option "machine" is missing'],
      ["backup_connect", { name: "r2", url: "https://example.invalid/b", access_key: "ak" }, 'backup.connect: required option "secret_key" is missing'],
    ]) {
      await assert.rejects(
        call(server.client, tool, args),
        (error) => error.code === -32602 && error.message.includes(message),
      );
    }
    assert.equal(readLog(), before, "refused -32602 calls must not execute LayerFS or append to trace/calls.jsonl");

    await run("file_edit", { project: "shop/api", branch: "feat", path: "/a.txt", old_string: "hello", new_string: "" });
    const after = await run("file_read", { project: "shop/api", branch: "feat", path: "/a.txt" });
    assert.equal(after.text, "\n");
  } finally {
    await server.close();
    box.remove();
  }
});
