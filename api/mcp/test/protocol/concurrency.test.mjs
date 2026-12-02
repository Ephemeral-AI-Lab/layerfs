// M5: ten concurrent tool calls complete correctly, and closing the client's
// stdin makes the server exit 0 within 5 s with no process left (ps check).
// And four `workspace_exec` calls running leave `workspace_cancel` served
// (layerfs-project#210): each call runs on a thread of its own in the addon,
// so the cancel does not wait behind them on Node's worker pool.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { call, CLI, connect, value, workspace } from "../helpers.mjs";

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

// The live case needs the native daemon at LAYERFS_DAEMON, a Sandbox and a
// mount; without the daemon it is skipped (NOT_RUN).
test("workspace_cancel reaches a running exec while four workspace_exec calls are active", { timeout: 115_000, skip: !process.env.LAYERFS_DAEMON && "NOT_RUN: LAYERFS_DAEMON unset" }, async () => {
  const host = process.platform === "darwin" ? "macos-host" : "linux-host";
  const box = workspace("cancel", { "a.txt": "a\n" });
  // the server's pool is Node's default, four threads, read as it starts
  process.env.UV_THREADPOOL_SIZE = "4";
  const server = await connect({ root: box.root, profile: "admin" });
  const run = async (name, args) => value((await call(server.client, name, args)).result);
  let ws;
  try {
    await run("store_create", { name: "shop" });
    const updated = spawnSync(CLI, ["machine", "update", host, "--daemon", process.env.LAYERFS_DAEMON], {
      env: { ...process.env, LAYERFS_ROOT: box.root },
      timeout: 30_000,
    });
    assert.equal(updated.status, 0, String(updated.stderr));
    await run("project_init", { project: "shop/api", folder: box.source });
    await run("branch_fork", { project: "shop/api", name: "dev", from: "main" });
    await run("sandbox_create", { name: "s1", machine: host });
    const mounted = await run("workspace_mount", { project: "shop/api", branch: "dev", sandbox: "s1" });
    ws = mounted.workspace;
    // four commands, each writing its ready file in the Workspace, then sleeping
    const running = Array.from({ length: 4 }, (_, index) => {
      let announce;
      const first = new Promise((resolve) => {
        announce = resolve;
      });
      const done = server.client
        .callTool(
          { name: "workspace_exec", arguments: { workspace: ws, command: `touch ready-${index}; sleep 30` } },
          undefined,
          { onprogress: (entry) => announce(JSON.parse(entry.message)) },
        )
        .then((result) => value(result));
      return { first, done };
    });
    const ids = (await Promise.all(running.map((one) => one.first))).map((event) => event.exec);
    assert.equal(new Set(ids).size, 4, "each call has its own exec id");
    // the commands run: each ready file is in the mount, which this host sees
    for (let index = 0; index < 4; index += 1) {
      const ready = join(mounted.path, `ready-${index}`);
      for (const until = Date.now() + 15_000; !existsSync(ready); ) {
        if (Date.now() > until) throw new Error(`${ready} never appeared`);
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
    }
    // the cancel is served while the four calls hold their threads
    const started = Date.now();
    const cancelled = value((await call(server.client, "workspace_cancel", { workspace: ws, exec: ids[0], detail: true })).result);
    const ms = Date.now() - started;
    assert.deepEqual(cancelled.commands, [{ exec: ids[0], outcome: "cancelled", signal: "SIGTERM" }]);
    assert.ok(ms < 8_000, `the cancel took ${ms} ms`);
    // the named command's call ended cancelled; the others are still running
    const ended = await running[0].done;
    assert.deepEqual([ended.cancelled, ended.exit_code], [true, 143]);
    let others = 0;
    running.slice(1).forEach((one) => one.done.then(() => { others += 1; }, () => { others += 1; }));
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(others, 0);
    await run("workspace_cancel", { workspace: ws });
    const rest = await Promise.all(running.slice(1).map((one) => one.done));
    assert.ok(rest.every((answer) => answer.cancelled === true));
  } finally {
    if (ws) await run("workspace_unmount", { workspace: ws, force: true }).catch(() => {});
    await run("sandbox_remove", { sandbox: "s1", force: true }).catch(() => {});
    await server.close().catch(() => {});
    box.remove();
  }
});
