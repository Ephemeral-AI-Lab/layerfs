// The same bridge as the packaged addon, with a test-only dispatch family.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repo = fileURLToPath(new URL("../../../../", import.meta.url));
const index = new URL("../../src/index.js", import.meta.url).href;
const target = resolve(repo, process.env.CARGO_TARGET_DIR ?? "target");
const suffix = { darwin: "dylib", linux: "so" }[process.platform];
const example = process.env.LAYERFS_TEST_ADDON
  ?? (suffix && join(target, "debug", "examples", `libtest_addon.${suffix}`));

test("a panic rejects one Node call after its events and leaves siblings and workers serving", {
  timeout: 30_000,
  skip: (!example || !existsSync(example)) && "NOT_RUN: build layerfs-node --example test_addon",
}, () => {
  const dir = mkdtempSync(join(tmpdir(), "layerfs-node-panic-"));
  try {
    const addon = join(dir, "test_addon.node");
    copyFileSync(example, addon);
    const run = spawnSync(process.execPath, ["--input-type=module", "-e", `
      import assert from "node:assert/strict";
      import { AsyncLocalStorage } from "node:async_hooks";
      import { writeFileSync } from "node:fs";
      import { join } from "node:path";
      import { setImmediate } from "node:timers/promises";
      import { client, LayerFSError } from ${JSON.stringify(index)};

      const root = ${JSON.stringify(dir)};
      const release = join(root, "release");
      const lfs = client({ root });
      const currentCall = new AsyncLocalStorage();
      const siblingContexts = [];
      const warnings = [];
      process.on("warning", (warning) => warnings.push(warning));
      let settled = 0;
      const siblings = Array.from({ length: 2 }, (_, id) => {
        const { promise: entered, resolve: announce } = Promise.withResolvers();
        const done = currentCall.run(id, () => lfs.probe.wait(release, {
          on_progress: () => {
            siblingContexts[id] = currentCall.getStore();
            announce();
            if (id === 0) throw Symbol("progress handler");
          },
        })).then((answer) => {
          settled += 1;
          return answer;
        });
        return { entered, done };
      });
      const both = Promise.all(siblings.map(({ done }) => done));
      try {
        await Promise.race([
          Promise.all(siblings.map(({ entered }) => entered)),
          both.then(() => assert.fail("siblings finished before they were released")),
        ]);
        const phases = [];
        await assert.rejects(
          lfs.probe.panic({ on_progress: ({ phase }) => phases.push(phase) }),
          (error) => error instanceof LayerFSError && error.code === "Unknown"
            && error.message.startsWith("probe.panic panicked;"),
        );
        assert.deepEqual(phases, ["before_panic"]);
        assert.equal(settled, 0);
      } finally {
        writeFileSync(release, "");
      }
      assert.deepEqual(await both, [true, true]);
      assert.deepEqual(siblingContexts, [0, 1]);
      await setImmediate();
      assert.equal(warnings.length, 1);
      assert.equal(warnings[0].name, "LayerFSHandlerWarning");
      assert.match(warnings[0].message, /progress handler/);
      assert.equal(await lfs.probe.wait(release), true);
      const sequence = [];
      assert.equal(await lfs.probe.burst({ on_progress: ({ done }) => sequence.push(done) }), true);
      assert.deepEqual(sequence, Array.from({ length: 129 }, (_, index) => index));

      // A panic outside the library's own guard, on a call's own thread:
      // its event still comes first, then the same refusal.
      const outer = [];
      await assert.rejects(
        lfs.probe.outer_panic({ on_progress: ({ phase }) => outer.push(phase) }),
        (error) => error instanceof LayerFSError && error.code === "Unknown"
          && error.message === "probe.outer_panic panicked; whether it changed anything is not known",
      );
      assert.deepEqual(outer, ["before_outer_panic"]);

      // The same on the reserved cancellation worker, which then serves the
      // next cancellation.
      await assert.rejects(
        lfs.workspace.cancel("panic_outer"),
        (error) => error instanceof LayerFSError && error.code === "Unknown"
          && error.message === "workspace.cancel panicked; whether it changed anything is not known",
      );
      assert.equal(await lfs.workspace.cancel("ok"), true);

      // A raw panicking job ends its turn alone: the worker keeps serving.
      assert.equal(await lfs.probe.control_panic(), true);
    `], {
      env: { ...process.env, LAYERFS_NATIVE: addon, LAYERFS_CALLER: process.env.LAYERFS_CALLER || "layerfs-node-panic-test" },
      encoding: "utf8",
      timeout: 20_000,
    });
    assert.equal(run.error, undefined);
    assert.equal(run.status, 0, run.stderr);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
