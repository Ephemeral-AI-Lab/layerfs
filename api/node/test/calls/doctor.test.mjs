// The doctors and trees over the real addon (layerfs-project#227 §6):
// `home.doctor()` and its six siblings are table calls that report and
// change nothing, each answering its node tree; three trees list the
// records; `home.leftovers()` and `home.prune()` are gone (spec v20:
// LayerFS removes leftovers itself). The doctors reach the walk (S1 piece
// C): they run after integration.
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, mkdirSync, writeFileSync, chmodSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import layerfs, { table, LayerFSError } from "../../src/index.js";

test("the doctors and trees are table calls", () => {
  const named = (call) => table.filter((spec) => spec.call === call).map((spec) => `${spec.family}.${spec.call}`);
  assert.deepEqual(named("doctor").sort(), ["backup.doctor", "home.doctor", "machine.doctor", "project.doctor", "sandbox.doctor", "store.doctor", "workspace.doctor"]);
  assert.deepEqual(named("tree").sort(), ["machine.tree", "sandbox.tree", "store.tree"]);
  assert.deepEqual(named("test_write"), ["backup.test_write"]);
});

test("home.doctor reports a home without making it, as a table call", async () => {
  const parent = mkdtempSync(join(tmpdir(), "layerfs-node-doctor-"));
  const home = join(parent, "home");
  const report = await layerfs.client({ root: parent }).home.doctor({ detail: true });
  assert.equal(report.id, "home");
  for (const key of ["status", "observed_at", "took_ms"]) assert.ok(key in report, key);
  assert.ok(!existsSync(home), "the doctor made the home");
  rmSync(parent, { recursive: true, force: true });
});

test("an SDK abort reaches doctor without cancelling the next call", async () => {
  const root = mkdtempSync(join(tmpdir(), "layerfs-node-doctor-abort-"));
  try {
    const lfs = layerfs.client({ root });
    const controller = new AbortController();
    controller.abort();
    const cancelled = await lfs.home.doctor({ detail: true, signal: controller.signal });
    assert.equal(cancelled.status, "not_checked");
    assert.equal(cancelled.reason, "cancelled");
    const next = await lfs.home.doctor({ detail: true });
    assert.notEqual(next.reason, "cancelled");
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("home.doctor names a record that does not parse, with no fix", async () => {
  const root = mkdtempSync(join(tmpdir(), "layerfs-node-doctor-"));
  chmodSync(root, 0o700);
  const home = join(root, "home");
  const lfs = layerfs.client({ root });
  await lfs.store.list();
  await assert.rejects(lfs.machine.doctor("missing"), (error) => error instanceof LayerFSError && error.code === "NotFound");
  await assert.rejects(lfs.machine.tree("missing"), (error) => error instanceof LayerFSError && error.code === "NotFound");
  mkdirSync(join(home, "store", "bad"), { recursive: true, mode: 0o700 });
  writeFileSync(join(home, "store", "bad", "record.json"), "{not json", { mode: 0o600 });
  const report = await lfs.home.doctor();
  assert.equal(report.ok, undefined);
  assert.equal(report.status, "error");
  assert.equal(report.check, "home.record");
  assert.match(report.message, /bad/);
  assert.equal(report.fix, undefined);
  rmSync(root, { recursive: true, force: true });
});

test("home.leftovers and home.prune are gone (spec v20: LayerFS removes leftovers itself)", () => {
  const home = table.filter((spec) => spec.family === "home").map((spec) => spec.call);
  assert.deepEqual(home, ["init", "get", "log", "clear_log", "doctor", "move"]);
  assert.equal(layerfs.home.leftovers, undefined);
  assert.equal(layerfs.home.prune, undefined);
  const lfs = layerfs.client({ root: join(tmpdir(), "layerfs-node-doctor-gone") });
  assert.equal(lfs.home.leftovers, undefined);
  assert.equal(lfs.home.prune, undefined);
});
