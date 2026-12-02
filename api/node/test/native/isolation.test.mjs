// Thread and panic isolation of the Node binding (layerfs-project#210):
// each call runs on its own OS thread (never libuv's 4-thread pool), and a
// panic inside a call refuses that call alone without aborting Node or
// disrupting other calls in flight.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("../../../../", import.meta.url));
const indexUrl = new URL("../../src/index.js", import.meta.url).href;
const target = process.env.CARGO_TARGET_DIR ? resolve(repo, process.env.CARGO_TARGET_DIR) : join(repo, "target");
const suffix = { darwin: "dylib", linux: "so" }[process.platform];
const builtExample = process.env.LAYERFS_TEST_ADDON
  ?? (suffix ? join(target, "debug", "examples", `libtest_addon.${suffix}`) : null);

const skipAddon = (!builtExample || !existsSync(builtExample))
  && "NOT_RUN: test_addon missing (build with: cargo +1.85.1 build --offline --locked -p layerfs-node --example test_addon)";

function withTestAddon(run) {
  const dir = mkdtempSync(join(tmpdir(), "layerfs-node-isolation-"));
  const addon = join(dir, "test_addon.node");
  copyFileSync(builtExample, addon);
  try {
    return run({ dir, addon });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test("a panic inside a call refuses that call only; the process stays alive and concurrent calls settle", { timeout: 60_000, skip: skipAddon }, () => {
  withTestAddon(({ addon }) => {
    const script = `
      import assert from "node:assert/strict";
      import layerfs, { LayerFSError } from ${JSON.stringify(indexUrl)};

      const lfs = layerfs.client();
      const inflightA = lfs.probe.hold({ ms: 250 });
      const inflightB = lfs.probe.hold({ ms: 250 });

      await assert.rejects(
        () => lfs.probe.panic_read({ secret: "ARG-SECRET-READ" }),
        (error) => {
          assert.ok(error instanceof LayerFSError);
          assert.equal(error.code, "Failed");
          assert.match(error.message, /probe\\.panic_read panicked/);
          assert.match(error.message, /changed nothing/);
          assert.ok(!error.message.includes("SECRET"), error.message);
          return true;
        },
      );

      await assert.rejects(
        () => lfs.probe.panic_write({ secret: "ARG-SECRET-WRITE" }),
        (error) => {
          assert.ok(error instanceof LayerFSError);
          assert.equal(error.code, "Unknown");
          assert.match(error.message, /may have run/);
          assert.ok(!error.message.includes("SECRET"), error.message);
          return true;
        },
      );

      const phases = [];
      await assert.rejects(
        () => lfs.probe.panic_after_event({ on_progress: (p) => phases.push(p.phase) }),
        (error) => {
          assert.ok(error instanceof LayerFSError);
          assert.equal(error.code, "Unknown");
          assert.match(error.message, /may have run/);
          assert.ok(!error.message.includes("SECRET"), error.message);
          return true;
        },
      );
      assert.deepEqual(phases, ["check"]);

      const [a, b, after] = await Promise.all([inflightA, inflightB, lfs.probe.hold({ ms: 1 })]);
      assert.equal(a.slept_ms, 250);
      assert.equal(b.slept_ms, 250);
      assert.equal(after.slept_ms, 1);
      console.log("OK");
    `;
    const run = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
      env: { ...process.env, LAYERFS_NATIVE: addon, LAYERFS_LOGS: "0" },
      encoding: "utf8",
      timeout: 30_000,
    });
    assert.equal(run.error, undefined);
    assert.equal(run.status, 0, `stdout=${run.stdout}\nstderr=${run.stderr}`);
    assert.equal(run.stdout.trim(), "OK");
  });
});

test("8 long calls in flight do not starve a fast LayerFS call or fs.promises.readFile", { timeout: 60_000, skip: skipAddon }, () => {
  withTestAddon(({ dir, addon }) => {
    const sample = join(dir, "sample.txt");
    writeFileSync(sample, "not-starved\n");
    const script = `
      import assert from "node:assert/strict";
      import { readFile } from "node:fs/promises";
      import layerfs from ${JSON.stringify(indexUrl)};

      const lfs = layerfs.client();
      const holdMs = 1500;
      let settledLong = 0;
      const longCalls = Array.from({ length: 8 }, () =>
        lfs.probe.hold({ ms: holdMs }).then((res) => {
          settledLong += 1;
          return res;
        }),
      );

      await new Promise((r) => setTimeout(r, 80));

      const started = Date.now();
      const [fast, content] = await Promise.all([
        lfs.probe.hold({ ms: 0 }),
        readFile(${JSON.stringify(sample)}, "utf8"),
      ]);
      const elapsed = Date.now() - started;

      assert.equal(fast.slept_ms, 0);
      assert.equal(content, "not-starved\\n");
      assert.equal(settledLong, 0, "fast calls must finish before the 8 long calls finish");
      assert.ok(elapsed < 700, \`fast calls waited \${elapsed}ms while 8 long calls were in flight\`);

      const results = await Promise.all(longCalls);
      assert.equal(results.length, 8);
      results.forEach((r) => assert.equal(r.slept_ms, holdMs));
      console.log("OK");
    `;
    const run = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
      env: { ...process.env, LAYERFS_NATIVE: addon, LAYERFS_LOGS: "0", UV_THREADPOOL_SIZE: "4" },
      encoding: "utf8",
      timeout: 30_000,
    });
    assert.equal(run.error, undefined);
    assert.equal(run.status, 0, `stdout=${run.stdout}\nstderr=${run.stderr}`);
    assert.equal(run.stdout.trim(), "OK");
  });
});
