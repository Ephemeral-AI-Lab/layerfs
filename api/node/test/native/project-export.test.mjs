// LP53b: the real JS shell and its bridge (src/native.js) over a synthetic addon;
// no built addon is needed. Requires Node >=22.15 (registerHooks); no production
// module is rewritten.
// node --test api/node/test/native/project-export.test.mjs
// After LP53a: LP53_EXPORT_NATIVE=1 enables addon integration (fails if absent).
// LAYERFS_EXPORT_CLI=/absolute/path/to/layerfs enables real CLI integration.
// Run every invocation under an external wall timeout <=120s.
import { test } from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { spawnSync } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, readdirSync,
  lstatSync, readlinkSync, symlinkSync, chmodSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const spec = {
  family: "project", call: "export", help: "export a committed Branch snapshot",
  args: [{ name: "project", kind: "project", optional: false },
    { name: "destination", kind: "text", optional: false }],
  options: [{ name: "branch", kind: "name", optional: true },
    { name: "build_against", kind: "name", optional: true },
    { name: "on_progress", kind: "function", optional: true }],
};
// project.export's long form and its progress events (call surface 2.0)
const result = {
  file_count: 2, size: 9, dir_count: 1, symlink_count: 1,
  commit: "01".repeat(33), root: "02".repeat(32),
};
const progress = [
  { phase: "prepare", done: null, total: 9 },
  { phase: "export", done: 0, total: 9 },
  { phase: "export", done: 4, total: 9 },
  { phase: "export", done: 9, total: 9 },
  { phase: "finalize", done: 9, total: 9 },
];
let calls = [];
let answer = { value: result };
// The addon as `native.js` uses it: the table, and one queue per Node environment that hands
// JavaScript a call's events before its answer.
const stub = {
  table: () => JSON.stringify([spec]),
  Cancellation: class { request() {} },
  Calls: class {
    constructor(onBatch) { this.onBatch = onBatch; }
    active() {}
    start({ id, name, args, root, scope, events }) {
      calls.push({ name, args: JSON.parse(args), root, scope, events });
      const messages = events
        ? progress.map((event) => ({ id, event: true, text: JSON.stringify({ progress: event }) }))
        : [];
      messages.push({ id, event: false, text: JSON.stringify(answer) });
      setImmediate(() => this.onBatch(messages));
      return null;
    }
  },
};
const key = Symbol.for("layerfs.lp53b.export.native");
const nativeUrl = new URL("../../src/native.js", import.meta.url).href;
const stubIndex = new URL("../../src/index.js?lp53b-stub", import.meta.url).href;
const addonDir = mkdtempSync(join(tmpdir(), "layerfs-lp53b-addon-"));
const addon = join(addonDir, "stub.node");
const savedNative = process.env.LAYERFS_NATIVE;
globalThis[key] = stub;
writeFileSync(addon, "");
process.env.LAYERFS_NATIVE = addon;
const hooks = registerHooks({
  resolve(url, context, next) {
    // The stubbed shell gets a `native.js` of its own; the real one keeps the real addon.
    if (context.parentURL === stubIndex && new URL(url, context.parentURL).href === nativeUrl) {
      return next(`${nativeUrl}?lp53b-stub`, context);
    }
    if (url === addon) return { url: "lp53b:export-native", shortCircuit: true };
    return next(url, context);
  },
  load(url, context, next) {
    if (url === "lp53b:export-native") return {
      format: "commonjs", shortCircuit: true,
      source: 'module.exports = globalThis[Symbol.for("layerfs.lp53b.export.native")];',
    };
    return next(url, context);
  },
});
let sdk;
try {
  sdk = await import(stubIndex);
} finally {
  hooks.deregister();
  delete globalThis[key];
  if (savedNative === undefined) delete process.env.LAYERFS_NATIVE;
  else process.env.LAYERFS_NATIVE = savedNative;
  rmSync(addonDir, { recursive: true, force: true });
}

function checkProgress(events, exported) {
  assert.ok(events.length >= 3, "prepare, export and finalize must be observed");
  assert.equal(events[0].phase, "prepare");
  assert.equal(events.at(-1).phase, "finalize");
  // each event is { phase, done, total }: `done` counts the bytes written so far
  let done = 0;
  let phase = 0;
  for (const event of events) {
    assert.deepEqual(Object.keys(event), ["phase", "done", "total"]);
    const next = ["prepare", "export", "finalize"].indexOf(event.phase);
    assert.ok(next >= phase && next >= 0, JSON.stringify(event));
    phase = next;
    // 2.0: the export knows its byte total from prepare on, and `done`
    // counts the bytes written so far. The total is the export's own
    // byte count (`exported.size`, the answer's `size`): the same on
    // every event, and the one the last `done` reaches. Pinning it to
    // the answer — not to a shape — is what makes the check fail when
    // a stub or a product reports a total that is not the export's.
    assert.equal(event.total, exported.size, JSON.stringify(event));
    if (event.phase === "prepare") {
      assert.equal(event.done, null);
    } else {
      assert.ok(Number.isSafeInteger(event.done) && event.done >= done, JSON.stringify(event));
      done = event.done;
    }
  }
  assert.ok(events.some((e) => e.phase === "export"));
  assert.equal(events.at(-1).done, exported.size);
}

test("export is generated; omission leaves the main default to the library", async () => {
  calls = [];
  const value = await sdk.default.project.export("shop/api", "/exports/api");
  assert.deepEqual(value, result);
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].args, { project: "shop/api", destination: "/exports/api" });
  assert.equal(calls[0].name, "project.export");
  assert.equal(calls[0].root, undefined);
  assert.equal(calls[0].events, false);
});

test("branch, root and scope are forwarded once; callbacks stay out of JSON", async () => {
  calls = [];
  const scope = { project: "shop/api", folder: "/src", branch: "agent" };
  const events = [];
  const lfs = sdk.client({ root: "/data/lfs", scope });
  await lfs.project.export("shop/api", "/exports/api", {
    branch: "agent", build_against: "32803192", on_progress: (e) => events.push(e),
  });
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].args, {
    project: "shop/api", destination: "/exports/api", branch: "agent", build_against: "32803192",
  });
  assert.equal(calls[0].root, "/data/lfs");
  assert.deepEqual(JSON.parse(calls[0].scope), scope);
  assert.deepEqual(events, progress);
});

test("all late native events reach the handler before the Promise settles", async () => {
  const events = [];
  const exported = await sdk.project.export("shop/api", "/exports/api", { on_progress: (e) => events.push(e) });
  checkProgress(events, exported);
  const settled = events.slice();
  await new Promise(setImmediate);
  assert.deepEqual(events, settled);
});

test("commit, extra positionals and nonfunction handlers fail before native dispatch", async () => {
  calls = [];
  for (const args of [
    ["shop/api", "/exports/api", { commit: "01".repeat(33) }],
    ["shop/api", "/exports/api", { on_progress: null }],
    ["shop/api", "/exports/api", { on_progress: "print" }],
    ["shop/api", "/exports/api", "extra", {}],
  ]) {
    await assert.rejects(sdk.project.export(...args), (e) => e.code === "InvalidInput");
  }
  assert.equal(calls.length, 0);
});

test("a throwing progress handler warns, drains every event and keeps the result", async (t) => {
  const warnings = [];
  t.mock.method(process, "emitWarning", (message, type) => warnings.push({ message, type }));
  const seen = [];
  const exported = await sdk.project.export("shop/api", "/exports/api", {
    on_progress: (event) => { seen.push(event); throw new Error("observer failed"); },
  });
  assert.deepEqual(exported, result);
  assert.deepEqual(seen, progress);
  assert.equal(warnings.length, progress.length);
  assert.ok(warnings.every((w) => w.type === "LayerFSHandlerWarning" && /observer failed/.test(w.message)));
});

test("a refusal after finalize stays a refusal with its detail and is never replayed", async () => {
  calls = [];
  // the library's answer to a call that asked the long form
  answer = { refused: { error: "InvalidInput", message: "destination changed", fix: null, detail: { phase: "finalize", code: "NotEmpty" } } };
  const events = [];
  try {
    await assert.rejects(sdk.project.export("shop/api", "/exports/api", { detail: true, on_progress: (e) => events.push(e) }), (e) => {
      assert.deepEqual([e.error, e.code, e.fix], ["InvalidInput", "InvalidInput", null]);
      assert.deepEqual(e.detail, { phase: "finalize", code: "NotEmpty" });
      return true;
    });
    assert.equal(events.at(-1).phase, "finalize");
    assert.equal(calls.length, 1);
  } finally {
    answer = { value: result };
  }
});

function fixture() {
  const parent = mkdtempSync(join(tmpdir(), "layerfs-lp53b-"));
  const home = join(parent, "home");
  const source = join(parent, "source");
  mkdirSync(home, { mode: 0o700 });
  mkdirSync(source);
  mkdirSync(join(source, "empty"));
  mkdirSync(join(source, ".git"));
  writeFileSync(join(source, ".git", "config"), "[core]\n");
  writeFileSync(join(source, ".gitignore"), "ignored.bin\n");
  writeFileSync(join(source, "ignored.bin"), Buffer.from([0, 255, 128, 1]));
  writeFileSync(join(source, "empty.bin"), Buffer.alloc(0));
  writeFileSync(join(source, "héllo ☃.txt"), "unicode ☃\n");
  writeFileSync(join(source, "run.sh"), "#!/bin/sh\nexit 0\n");
  chmodSync(join(source, "run.sh"), 0o755);
  symlinkSync("ignored.bin", join(source, "link"));
  return { parent, home, source };
}
function checkTree(destination) {
  assert.deepEqual(readFileSync(join(destination, "ignored.bin")), Buffer.from([0, 255, 128, 1]));
  assert.equal(readFileSync(join(destination, "empty.bin")).length, 0);
  assert.equal(readFileSync(join(destination, "héllo ☃.txt"), "utf8"), "unicode ☃\n");
  assert.equal(readFileSync(join(destination, ".git", "config"), "utf8"), "[core]\n");
  assert.deepEqual(readdirSync(join(destination, "empty")), []);
  assert.equal(readlinkSync(join(destination, "link")), "ignored.bin");
  assert.equal(lstatSync(join(destination, "run.sh")).mode & 0o777, 0o755);
}

test("native Node export: default main, selected Branch, callbacks, refusals and scope", {
  timeout: 60_000, skip: process.env.LP53_EXPORT_NATIVE !== "1" && "NOT_RUN: set LP53_EXPORT_NATIVE=1 after LP53a",
}, async () => {
  const real = await import("../../src/index.js");
  const f = fixture();
  const lfs = real.client({ root: f.parent });
  try {
    assert.equal(typeof lfs.project.export, "function", "LP53a table entry required");
    await lfs.store.create("shop"); // public create selects the sole Normal profile
    assert.equal((await lfs.store.get("shop", { detail: true })).profile, "normal");
    await lfs.project.init("shop/api", f.source);
    await lfs.branch.fork("shop/api", "agent", "main");
    await lfs.file.write("shop/api", "agent", "/branch.txt", "agent\n");
    const events = [];
    const dest = join(f.parent, "main");
    const out = await lfs.project.export("shop/api", dest, { on_progress: (e) => events.push(e), detail: true });
    assert.equal(typeof out.commit, "string");
    for (const field of Object.keys(result)) assert.ok(Object.hasOwn(out, field), field);
    checkTree(dest);
    checkProgress(events, out);
    const branchDest = join(f.parent, "agent");
    mkdirSync(branchDest); // existing empty destination is supported
    let seen = 0;
    await lfs.project.export("shop/api", branchDest, {
      branch: "agent", build_against: out.commit,
      on_progress: () => { seen++; throw new Error("native observer"); },
    });
    assert.ok(seen >= 3);
    assert.equal(readFileSync(join(branchDest, "branch.txt"), "utf8"), "agent\n");
    await assert.rejects(lfs.project.export("shop/api", dest), (e) => e.error === "InvalidInput");
    checkTree(dest);
    const plainFile = join(f.parent, "plain-file");
    writeFileSync(plainFile, "not a folder");
    await assert.rejects(lfs.project.export("shop/api", plainFile), (e) => ["Exists", "InvalidInput"].includes(e.error));
    assert.equal(readFileSync(plainFile, "utf8"), "not a folder");
    await assert.rejects(lfs.project.export("shop/api", join(f.parent, "missing"), { branch: "absent" }), (e) => e.error === "NotFound");
    const scoped = real.client({ root: f.parent, scope: { project: "shop/api", folder: "/", branch: "agent" } });
    await assert.rejects(scoped.project.export("shop/api", join(f.parent, "scoped")), /out of scope: project.export/);
    assert.ok(!readdirSync(f.parent).some((n) => n.startsWith(".layerfs-export-")));
  } finally {
    real.close();
    rmSync(f.parent, { recursive: true, force: true });
  }
});

const command = process.env.LAYERFS_EXPORT_CLI;
function shell(root, words) {
  const run = spawnSync(command, words, {
    env: { ...process.env, LAYERFS_ROOT: root }, encoding: "utf8", timeout: 15_000,
  });
  assert.ifError(run.error);
  return run;
}
const cliSkip = !command && "NOT_RUN: set LAYERFS_EXPORT_CLI after building LP53a";
test("CLI export help and parser: two positionals, branch/progress, no commit", { timeout: 30_000, skip: cliSkip }, () => {
  const f = fixture();
  try {
    const help = shell(f.parent, ["help", "project", "export"]);
    assert.equal(help.status, 0, help.stderr);
    assert.match(help.stdout, /project export <project> <destination>/);
    // 2.0 usage: an option value is a short word (`[--branch B] [--at C]`)
    assert.match(help.stdout, /\[--branch B\] \[--at C\] \[--path P\] \[--build-against C\] \[--progress\]/);
    assert.doesNotMatch(help.stdout, /--commit/);
    for (const words of [["project", "export", "shop/api"],
      ["project", "export", "shop/api", "/exports/api", "--commit", "abc"],
      ["project", "export", "shop/api", "/exports/api", "--branch"]]) {
      const run = shell(f.parent, words);
      assert.equal(run.status, 2, run.stderr);
      assert.equal(run.stdout, "");
    }
  } finally { rmSync(f.parent, { recursive: true, force: true }); }
});

test("CLI export: stdout JSON/text, stderr progress JSONL, default/selected Branch, exit 125", {
  timeout: 60_000, skip: cliSkip,
}, () => {
  const f = fixture();
  try {
    for (const words of [["store", "create", "shop"], ["project", "init", "shop/api", f.source],
      ["branch", "fork", "shop/api", "agent", "main"]]) {
      const run = shell(f.parent, words);
      assert.equal(run.status, 0, run.stderr);
    }
    assert.equal(JSON.parse(shell(f.parent, ["store", "get", "shop", "--detail", "--json"]).stdout).profile, "normal");
    const dest = join(f.parent, "out");
    const run = shell(f.parent, ["project", "export", "shop/api", dest, "--progress", "--detail", "--json"]);
    assert.equal(run.status, 0, run.stderr);
    assert.equal(run.stdout.trim().split("\n").length, 1);
    const out = JSON.parse(run.stdout);
    assert.equal(typeof out.commit, "string");
    for (const field of Object.keys(result)) assert.ok(Object.hasOwn(out, field), field);
    const events = run.stderr.trim().split("\n").map((line) => {
      // one event per line, the event itself (call surface 2.0)
      const event = JSON.parse(line);
      assert.equal(typeof event.phase, "string", line);
      return event;
    });
    checkProgress(events, out);
    checkTree(dest);
    const text = shell(f.parent, [
      "project", "export", "shop/api", join(f.parent, "text"), "--branch=agent",
      "--build-against", out.commit, "--text",
    ]);
    assert.equal(text.status, 0, text.stderr);
    assert.equal(text.stderr, "");
    assert.match(text.stdout, /file count\s+\d/);
    assert.match(text.stdout, /size\s+/);
    const refused = shell(f.parent, ["project", "export", "shop/api", dest, "--json"]);
    assert.equal(refused.status, 125);
    assert.equal(refused.stdout, "");
    assert.equal(JSON.parse(refused.stderr).error, "InvalidInput");
    checkTree(dest);
    assert.ok(!readdirSync(f.parent).some((n) => n.startsWith(".layerfs-export-")));
  } finally { rmSync(f.parent, { recursive: true, force: true }); }
});
