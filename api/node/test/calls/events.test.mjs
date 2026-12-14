// Events reach their handlers on their own handle (#533 review, group
// calls): a handler that throws does not stop the call or the process, and
// every event the call sent reaches its handler before the call settles.
// A `store.move` to a worker (`layerfs worker`, the repository's debug
// build) sends a progress event at each phase.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, writeFileSync, chmodSync, rmSync, existsSync } from "node:fs";
import { createServer, connect } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { client, LayerFSError } from "../../src/index.js";

const hostMachine = process.platform === "darwin" ? "macos-host" : "linux-host";
const root = fileURLToPath(new URL("../../../../", import.meta.url));
const target = process.env.CARGO_TARGET_DIR ? resolve(root, process.env.CARGO_TARGET_DIR) : join(root, "target");
const command = join(target, "debug", "layerfs");

const temp = (tag) => {
  const dir = mkdtempSync(join(tmpdir(), `layerfs-events-${tag}-`));
  chmodSync(dir, 0o700);
  return dir;
};

const freePort = () => new Promise((done) => {
  const server = createServer();
  server.listen(0, "127.0.0.1", () => {
    const { port } = server.address();
    server.close(() => done(port));
  });
});

const listening = (port) => new Promise((done) => {
  const socket = connect(port, "127.0.0.1", () => { socket.destroy(); done(true); });
  socket.on("error", () => done(false));
});

/** A `layerfs worker` on a free loopback port, and its stop. */
async function worker(dir) {
  const secret = join(dir, "secret");
  writeFileSync(secret, "s3cret\n", { mode: 0o600 });
  const port = await freePort();
  const child = spawn(command, ["worker"], {
    env: { ...process.env, LAYERFS_WORKER_LISTEN: `127.0.0.1:${port}`, LAYERFS_WORKER_SECRET: secret, LAYERFS_WORKER_ROOT: join(dir, "root") },
    stdio: "ignore",
  });
  // the readiness wait: until it listens, at most 10 s
  const deadline = Date.now() + 10_000;
  while (!(await listening(port))) {
    if (Date.now() > deadline) { child.kill(); throw new Error("the worker did not listen"); }
    await new Promise((r) => setTimeout(r, 50));
  }
  return { address: `127.0.0.1:${port}`, stop: () => child.kill() };
}

test("a throwing on_progress does not stop a push; every event comes before it settles", { timeout: 60_000 }, async () => {
  const root = temp("home");
  const home = join(root, "home");
  const guest = temp("guest");
  const box = await worker(guest);
  try {
    const lfs = client({ root });
    await lfs.store.create("shop");
    mkdirSync(join(home, "machine", "box"), { recursive: true });
    writeFileSync(join(home, "machine", "box", "record.json"), JSON.stringify({ name: "box", platform: "lima", vm_name: "layerfs-00000000-box" }));
    writeFileSync(join(home, "machine", "box", "worker.json"), JSON.stringify({ address: box.address, secret: "s3cret" }), { mode: 0o600 });

    const warnings = [];
    const onWarning = (warning) => warnings.push(String(warning.message));
    process.on("warning", onWarning);
    const thrown = [];
    const pushed = await lfs.store.move("shop", "box", {
      on_progress: (p) => {
        thrown.push(p.phase);
        throw new Error(`a handler that throws at ${p.phase}`);
      },
    });
    // the push went on to its end, and this process is alive to see it
    assert.equal((await lfs.store.get("shop")).machine, "box", JSON.stringify(pushed));
    // every event, the last phase included, reached the handler first
    assert.equal(thrown[thrown.length - 1], "retire", thrown.join(","));
    assert.ok(thrown.includes("check") && thrown.includes("send"), thrown.join(","));
    await new Promise((r) => setImmediate(r));
    process.off("warning", onWarning);
    assert.ok(warnings.some((w) => /a handler that throws at check/.test(w)), warnings.join("\n"));

    // and back, counting: no event after the call settles
    const phases = [];
    await lfs.store.move("shop", hostMachine, { on_progress: (p) => phases.push(p.phase) });
    const settled = phases.slice();
    assert.equal(settled[0], "check");
    assert.equal(settled[settled.length - 1], "retire", settled.join(","));
    await new Promise((r) => setTimeout(r, 200));
    assert.deepEqual(phases, settled);
  } finally {
    box.stop();
    rmSync(root, { recursive: true, force: true });
    rmSync(guest, { recursive: true, force: true });
  }
});

test("signal stops only its call, surfaces Stopped and detail, and isolates concurrent calls", { timeout: 60_000 }, async () => {
  const root = temp("signal-home");
  const home = join(root, "home");
  const guest = temp("signal-guest");
  const src = temp("signal-src");
  const out = temp("signal-out");
  const box = await worker(guest);
  try {
    const lfs = client({ root });
    await lfs.store.create("shop");
    mkdirSync(join(home, "machine", "box"), { recursive: true });
    writeFileSync(join(home, "machine", "box", "record.json"), JSON.stringify({ name: "box", platform: "lima", vm_name: "layerfs-00000000-box" }));
    writeFileSync(join(home, "machine", "box", "worker.json"), JSON.stringify({ address: box.address, secret: "s3cret" }), { mode: 0o600 });

    await assert.rejects(
      () => lfs.store.list({ signal: "not-a-signal" }),
      (e) => e instanceof LayerFSError && e.code === "InvalidInput",
    );

    await assert.rejects(
      () => lfs.store.list({ signal: AbortSignal.abort(), detail: true }),
      (e) => {
        assert.ok(e instanceof LayerFSError);
        assert.equal(e.code, "Stopped");
        assert.equal(e.error, "Stopped");
        assert.deepEqual(e.detail, { phase: null, committed: false, where: null });
        return true;
      },
    );

    const moveAc = new AbortController();
    await assert.rejects(
      () => lfs.store.move("shop", "box", {
        signal: moveAc.signal,
        detail: true,
        on_progress: (p) => {
          if (p.phase === "send") moveAc.abort();
        },
      }),
      (e) => {
        assert.ok(e instanceof LayerFSError);
        assert.equal(e.code, "Stopped");
        assert.equal(e.detail?.phase, "send");
        assert.equal(e.detail?.committed, false);
        assert.equal(e.detail?.where, hostMachine);
        return true;
      },
    );
    assert.equal((await lfs.store.get("shop")).machine, hostMachine);

    writeFileSync(join(src, "big.bin"), Buffer.alloc(9 * 1024 * 1024, 0x61));
    await lfs.project.init("shop/app", src);

    const exportAc = new AbortController();
    const keepAc = new AbortController();
    const stoppedDest = join(out, "stopped");
    const keptDest = join(out, "kept");
    const [resStop, resKeep] = await Promise.allSettled([
      lfs.project.export("shop/app", stoppedDest, {
        signal: exportAc.signal,
        detail: true,
        on_progress: (p) => {
          if (p.phase === "export") exportAc.abort();
        },
      }),
      lfs.project.export("shop/app", keptDest, { signal: keepAc.signal, detail: true }),
    ]);

    assert.equal(resStop.status, "rejected");
    assert.ok(resStop.reason instanceof LayerFSError);
    assert.equal(resStop.reason.code, "Stopped");
    assert.equal(resStop.reason.detail?.committed, false);
    assert.equal(resStop.reason.detail?.where, null);

    assert.equal(resKeep.status, "fulfilled", String(resKeep.reason));
    assert.ok(existsSync(join(keptDest, "big.bin")));
  } finally {
    box.stop();
    rmSync(root, { recursive: true, force: true });
    rmSync(guest, { recursive: true, force: true });
    rmSync(src, { recursive: true, force: true });
    rmSync(out, { recursive: true, force: true });
  }
});

test("concurrent calls across two Stores: aborting one stops only that call", { timeout: 60_000 }, async () => {
  const root = temp("two-stores-home");
  const srcA = temp("two-stores-srcA");
  const srcB = temp("two-stores-srcB");
  const out = temp("two-stores-out");
  try {
    const lfs = client({ root });
    await lfs.store.create("store-a");
    await lfs.store.create("store-b");
    writeFileSync(join(srcA, "a.bin"), Buffer.alloc(9 * 1024 * 1024, 0x41));
    writeFileSync(join(srcB, "b.bin"), Buffer.alloc(9 * 1024 * 1024, 0x42));
    await lfs.project.init("store-a/app", srcA);
    await lfs.project.init("store-b/app", srcB);

    const acA = new AbortController();
    const acB = new AbortController();
    const destA = join(out, "destA");
    const destB = join(out, "destB");
    const [resA, resB] = await Promise.allSettled([
      lfs.project.export("store-a/app", destA, {
        signal: acA.signal,
        detail: true,
        on_progress: (p) => {
          if (p.phase === "export") acA.abort();
        },
      }),
      lfs.project.export("store-b/app", destB, { signal: acB.signal, detail: true }),
    ]);

    assert.equal(resA.status, "rejected");
    assert.ok(resA.reason instanceof LayerFSError);
    assert.equal(resA.reason.code, "Stopped");
    assert.equal(resA.reason.detail?.committed, false);
    assert.ok(!existsSync(destA));

    assert.equal(resB.status, "fulfilled", String(resB.reason));
    assert.ok(existsSync(join(destB, "b.bin")));
    assert.equal((await lfs.store.get("store-a")).state, "ready");
    assert.equal((await lfs.store.get("store-b")).state, "ready");
  } finally {
    rmSync(root, { recursive: true, force: true });
    rmSync(srcA, { recursive: true, force: true });
    rmSync(srcB, { recursive: true, force: true });
    rmSync(out, { recursive: true, force: true });
  }
});

// The live half needs the native daemon of the build folder LAYERFS_BUILD
// names; without it, it is skipped (NOT_RUN).
test("exec output: the stdout and stderr functions, and stream: true without them", { timeout: 60_000, skip: !process.env.LAYERFS_BUILD && "NOT_RUN: LAYERFS_BUILD unset" }, async () => {
  const home = temp("stream");
  const folder = temp("stream-folder");
  writeFileSync(join(folder, "README.md"), "streamed\n");
  const lfs = client({ root: home });
  await lfs.store.create("shop");
  // the host daemon: the one of the build folder LAYERFS_BUILD names, which
  // LayerFS reads itself (no record names one, and node has no build beside it)
  await lfs.project.init("shop/api", folder);
  await lfs.branch.fork("shop/api", "dev", "main");
  await lfs.sandbox.create("s1", { machine: hostMachine });
  let ws;
  try {
    ({ workspace: ws } = await lfs.workspace.mount("shop/api", "dev", { sandbox: "s1" }));
    const out = [];
    const err = [];
    const ran = await lfs.workspace.exec(ws, "cat README.md; echo oops >&2", {
      stdout: (bytes) => out.push(Buffer.from(bytes).toString()),
      stderr: (bytes) => err.push(Buffer.from(bytes).toString()),
    });
    assert.equal(ran.exit_code, 0);
    assert.equal(out.join(""), "streamed\n", "before the call settled");
    assert.equal(err.join(""), "oops\n");

    // stdout/stderr functions without stream: true deliver chunks live before exit, with no duplicates
    const liveOut = [];
    const liveErr = [];
    let earlyOutAt = null;
    let earlyErrAt = null;
    const begun = Date.now();
    const liveRan = await lfs.workspace.exec(ws, "echo early; echo err_early >&2; sleep 1; echo late; echo err_late >&2", {
      stdout: (bytes) => {
        liveOut.push(Buffer.from(bytes).toString());
        if (earlyOutAt === null && liveOut.join("").includes("early\n")) {
          earlyOutAt = Date.now() - begun;
        }
      },
      stderr: (bytes) => {
        liveErr.push(Buffer.from(bytes).toString());
        if (earlyErrAt === null && liveErr.join("").includes("err_early\n")) {
          earlyErrAt = Date.now() - begun;
        }
      },
    });
    const totalMs = Date.now() - begun;
    assert.equal(liveRan.exit_code, 0);
    assert.notEqual(earlyOutAt, null, "early stdout chunk arrived via callback");
    assert.notEqual(earlyErrAt, null, "early stderr chunk arrived via callback");
    assert.ok(totalMs - earlyOutAt >= 500, `expected early stdout live before exit (earlyOutAt=${earlyOutAt}ms total=${totalMs}ms)`);
    assert.ok(totalMs - earlyErrAt >= 500, `expected early stderr live before exit (earlyErrAt=${earlyErrAt}ms total=${totalMs}ms)`);
    assert.equal(liveOut.join(""), "early\nlate\n", "no duplicate stdout replay after exit");
    assert.equal(liveErr.join(""), "err_early\nerr_late\n", "no duplicate stderr replay after exit");
    assert.equal(liveRan.stdout, "early\nlate\n", "final answer keeps full stdout");
    assert.equal(liveRan.stderr, "err_early\nerr_late\n", "final answer keeps full stderr");

    // stream: true and no functions: this process's own stdout and stderr
    const script = `import { client } from ${JSON.stringify(new URL("../../src/index.js", import.meta.url).href)};
      await client().workspace.exec(${JSON.stringify(ws)}, "cat README.md; echo oops >&2", { stream: true });`;
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", script], {
      env: { ...process.env, LAYERFS_ROOT: home },
      timeout: 60_000,
    });
    assert.equal(child.status, 0, String(child.stderr));
    assert.equal(String(child.stdout), "streamed\n");
    assert.equal(String(child.stderr), "oops\n");
  } finally {
    if (ws) await lfs.workspace.unmount(ws);
    await lfs.sandbox.remove("s1");
    rmSync(home, { recursive: true, force: true });
    rmSync(folder, { recursive: true, force: true });
  }
});
