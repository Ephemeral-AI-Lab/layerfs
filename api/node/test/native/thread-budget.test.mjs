// Linux container test. Run with a PIDs limit so native thread creation
// actually fails while calls are held open.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const entry = new URL("../../src/index.js", import.meta.url).href;

test("workspace cancellation reaches dispatch when ordinary threads cannot start", {
  skip: !process.env.LAYERFS_TEST_THREAD_LIMIT && "NOT_RUN: needs a Linux container PIDs limit",
  timeout: 25_000,
}, (context) => {
  const root = mkdtempSync(join(tmpdir(), "layerfs-thread-budget-"));
  try {
    const scenario = `
      import assert from "node:assert/strict";
      import { execFileSync } from "node:child_process";
      import { closeSync, constants, mkdtempSync, openSync, readFileSync, writeSync } from "node:fs";
      import { join } from "node:path";
      import { setImmediate, setTimeout } from "node:timers/promises";
      import { client, LayerFSError } from ${JSON.stringify(entry)};

      const root = ${JSON.stringify(root)};
      const sdk = client({ root });
      const { home } = await sdk.home.init();
      const marker = readFileSync(join(home, "layerfs.json"));
      async function cancelCode() {
        try {
          await sdk.workspace.cancel("missing-workspace");
        } catch (error) {
          if (error instanceof LayerFSError) return error.code;
          throw error;
        }
        assert.fail("missing Workspace should be refused");
      }
      const dispatchRefusal = await cancelCode();
      assert.notEqual(dispatchRefusal, "Unavailable");

      const paths = Array.from({ length: 64 }, () => {
        const dir = mkdtempSync(join(root, "blocked-"));
        const path = join(dir, "layerfs.json");
        execFileSync("mkfifo", [path]);
        return { dir, path };
      });
      let refused = 0;
      const pending = Promise.all(paths.map(({ dir }) => client({ root: dir }).home.get().catch((error) => {
        if (error instanceof LayerFSError && error.code === "Unavailable") {
          refused += 1;
          return null;
        }
        throw error;
      })));
      await setImmediate();
      assert.ok(refused > 0 && refused < paths.length, "ordinary threads must have exhausted the budget");

      const released = new Set();
      try {
        assert.equal(await cancelCode(), dispatchRefusal);
      } finally {
        const deadline = Date.now() + 5_000;
        while (released.size < paths.length - refused && Date.now() < deadline) {
          for (const { path } of paths) {
            if (released.has(path)) continue;
            let writer;
            try {
              writer = openSync(path, constants.O_WRONLY | constants.O_NONBLOCK);
            } catch (error) {
              if (error.code !== "ENXIO") throw error;
              continue;
            }
            try { writeSync(writer, marker); } finally { closeSync(writer); }
            released.add(path);
          }
          if (released.size < paths.length - refused) await setTimeout(10);
        }
        assert.equal(released.size, paths.length - refused);
        const answers = (await pending).filter(Boolean);
        assert.equal(answers.length, paths.length - refused);
        assert.ok(answers.every(({ state }) => state === "ready"));
      }
      console.log(refused + " out of " + paths.length + " ordinary calls could not start");
    `;
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", scenario], {
      encoding: "utf8",
      timeout: 18_000,
      killSignal: "SIGKILL",
    });
    assert.equal(child.error, undefined);
    assert.equal(child.status, 0, child.stderr);
    assert.match(child.stdout, /[1-9][0-9]* out of 64 ordinary calls could not start/);
    context.diagnostic(child.stdout.trim());
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
