// M5: ten concurrent tool calls complete correctly, and closing the client's
// stdin makes the server exit 0 within 5 s with no process left (ps check).
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { REPO, call, connect, value, workspace } from "../helpers.mjs";

const hostMachine = process.platform === "darwin" ? "macos-host" : "linux-host";
const daemon = process.env.LAYERFS_DAEMON || join(REPO, "target/debug/layerfs-daemon");

const files = Object.fromEntries(Array.from({ length: 10 }, (_, index) => [`f${index}.txt`, `file ${index}\n`]));

test("ten concurrent calls, then stdin close exits 0 within 5 s with no orphan", async () => {
  const box = workspace("concurrency", files);
  const server = await connect({ root: box.root, profile: "admin" });
  try {
    const run = async (name, args) => value((await call(server.client, name, args)).result);
    await run("store_create", { name: "shop" });
    await run("project_init", { project: "shop/api", folder: box.source });

    const answers = await Promise.all(
      Array.from({ length: 10 }, (_, index) =>
        run("file_read", { project: "shop/api", branch: "main", path: `/f${index}.txt` }),
      ),
    );
    answers.forEach((answer, index) => assert.equal(answer.text, `file ${index}\n`));

    const child = server.transport._process;
    assert.ok(child, "the transport has no child process");
    assert.equal(child.exitCode, null);
    // end the client's stdin directly (not client.close(), which falls back to
    // SIGTERM after 2 s), and time the server's own exit
    const started = Date.now();
    child.stdin.end();
    const exited = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("the server did not exit within 5 s")), 5000);
      child.once("exit", (code, signal) => {
        clearTimeout(timer);
        resolve({ code, signal });
      });
    });
    const elapsed = Date.now() - started;
    assert.deepEqual(exited, { code: 0, signal: null });
    assert.ok(elapsed < 5000, `exit took ${elapsed} ms`);
    const ps = spawnSync("ps", ["-p", String(child.pid), "-o", "pid="], { encoding: "utf8" });
    assert.equal(ps.stdout.trim(), "", `the server is still there: ${ps.stdout}`);
    assert.throws(() => process.kill(child.pid, 0));
  } finally {
    if (server.transport._process) await server.close().catch(() => {});
    box.remove();
  }
});

test("SIGTERM closes idle Stores and exits 0", async () => {
  const box = workspace("sigterm", { "a.txt": "a\n" });
  const server = await connect({ root: box.root, profile: "admin" });
  try {
    const created = await call(server.client, "store_create", { name: "shop", detail: true });
    assert.equal(value(created.result).store, "shop");
    const child = server.transport._process;
    child.kill("SIGTERM");
    const exited = await new Promise((resolve) => child.once("exit", (code, signal) => resolve({ code, signal })));
    assert.deepEqual(exited, { code: 0, signal: null });
    assert.throws(() => process.kill(child.pid, 0));
  } finally {
    if (server.transport._process) await server.close().catch(() => {});
    box.remove();
  }
});

test(
  "workspace_cancel is served while four workspace_exec calls run concurrently",
  { timeout: 60_000, skip: !existsSync(daemon) && `NOT_RUN: daemon missing at ${daemon}` },
  async () => {
    const box = workspace("exec-cancel", { "a.txt": "hello\n" });
    const server = await connect({
      root: box.root,
      profile: "admin",
      env: { UV_THREADPOOL_SIZE: "4" },
    });
    const run = async (name, args) => value((await call(server.client, name, args)).result);
    let ws;
    try {
      await run("store_create", { name: "shop" });
      await run("machine_update", { machine: hostMachine, daemon });
      await run("project_init", { project: "shop/api", folder: box.source });
      await run("branch_fork", { project: "shop/api", name: "dev", from: "main" });
      await run("sandbox_create", { name: "s1", machine: hostMachine });
      ({ workspace: ws } = await run("workspace_mount", {
        project: "shop/api",
        branch: "dev",
        sandbox: "s1",
      }));

      // Start four concurrent long workspace_exec calls (each marks its own
      // file before `exec sleep 30` so we know all four OS threads and child
      // processes are actively running before cancelling).
      const execs = Array.from({ length: 4 }, (_, index) =>
        call(server.client, "workspace_exec", {
          workspace: ws,
          command: `echo ready > .started-${index} && exec sleep 30`,
        }).then(({ result }) => value(result)),
      );

      const withTimeout = (promise, ms, message) => {
        let timer;
        return Promise.race([
          promise,
          new Promise((_, reject) => {
            timer = setTimeout(() => reject(new Error(message)), ms);
          }),
        ]).finally(() => clearTimeout(timer));
      };

      // Poll via MCP itself (proving the 4 execs do not starve other calls)
      // until all 4 commands are registered and have created their markers.
      const readyDeadline = Date.now() + 15_000;
      while (true) {
        const [sb, st] = await Promise.all([
          run("sandbox_get", { sandbox: "s1" }),
          run("workspace_status", { workspace: ws }),
        ]);
        const running = sb.workspaces?.[0]?.running ?? [];
        const marked = (st.changes ?? []).filter((c) => c.path.startsWith("/.started-"));
        if (running.length === 4 && marked.length === 4) break;
        if (Date.now() > readyDeadline) {
          throw new Error(`only ${running.length}/4 running and ${marked.length}/4 marked`);
        }
        await new Promise((r) => setTimeout(r, 50));
      }

      const cancelAt = Date.now();
      await run("workspace_cancel", { workspace: ws });
      const cancelElapsed = Date.now() - cancelAt;
      assert.ok(cancelElapsed < 5000, `workspace_cancel took ${cancelElapsed} ms while 4 execs ran`);

      const settled = await withTimeout(
        Promise.all(execs),
        10_000,
        "cancelled workspace_exec calls did not settle",
      );
      assert.equal(settled.length, 4);
      for (const answer of settled) {
        assert.equal(answer.cancelled, true, JSON.stringify(answer));
      }
    } finally {
      const unmount = { workspace: ws, discard: true, force: true };
      if (ws) await run("workspace_unmount", unmount).catch(() => {});
      await run("sandbox_remove", { sandbox: "s1", force: true }).catch(() => {});
      if (server.transport._process) await server.close().catch(() => {});
      box.remove();
    }
  },
);
