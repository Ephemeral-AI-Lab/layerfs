// Eight calls in flight leave a fast call and Node's own file reading
// runnable (layerfs-project#210): a call runs on a thread of its own, so
// long calls no longer hold the libuv worker pool, whose four threads
// also serve `fs`. Each long call is a `home.get` over a home whose
// `layerfs.json` is a FIFO: its read waits for a writer, and the scenario
// opens one per call once its reader has arrived. The pool size is read at
// startup, so the scenario runs in a child Node.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";

const entry = new URL("../../src/index.js", import.meta.url).href;
const LONG = 8;

const scenario = `
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { chmodSync, constants, mkdtempSync, openSync, promises as fs, readFileSync, rmSync, writeSync, closeSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { client } from ${JSON.stringify(entry)};

const temp = (tag) => {
  const dir = mkdtempSync(join(tmpdir(), "layerfs-pool-" + tag + "-"));
  chmodSync(dir, 0o700);
  return dir;
};
const roots = Array.from({ length: ${LONG} }, () => temp("long"));
const fast = temp("fast");
const clean = temp("clean");
try {
  // a ready home's marker, to end each long call with one
  const { home } = await client({ root: clean }).home.init();
  const marker = readFileSync(join(home, "layerfs.json"));
  for (const root of roots) execFileSync("mkfifo", [join(root, "layerfs.json")]);
  const held = roots.map((root) => client({ root }).home.get().then((answer) => answer.state));
  // each long call's reader has arrived once a writer can open its FIFO
  const writers = roots.map((root) => {
    const path = join(root, "layerfs.json");
    for (const until = Date.now() + 10_000; ; ) {
      try {
        return openSync(path, constants.O_WRONLY | constants.O_NONBLOCK);
      } catch (error) {
        if (error.code !== "ENXIO" || Date.now() > until) throw error;
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20);
      }
    }
  });
  let settled = 0;
  held.forEach((call) => call.then(() => { settled += 1; }, () => { settled += 1; }));
  const started = Date.now();
  let late;
  const [quick, bytes] = await Promise.race([
    Promise.all([client({ root: fast }).home.get(), fs.readFile(join(home, "layerfs.json"))]),
    new Promise((_, reject) => { late = setTimeout(() => reject(new Error("the fast call or the file read waited for the pool")), 5_000); }),
  ]);
  clearTimeout(late);
  const ms = Date.now() - started;
  assert.deepEqual([quick.state, quick.reason], ["broken", "missing"]);
  assert.deepEqual(bytes, marker);
  assert.equal(settled, 0, "no long call settled while its FIFO was open");
  for (const writer of writers) {
    writeSync(writer, marker);
    closeSync(writer);
  }
  assert.deepEqual(await Promise.all(held), Array(${LONG}).fill("ready"));
  process.stdout.write(JSON.stringify({ ms }));
} finally {
  for (const dir of [...roots, fast, clean]) rmSync(dir, { recursive: true, force: true });
}
`;

const mkfifo = ["/usr/bin/mkfifo", "/bin/mkfifo"].some(existsSync);

test("eight blocked calls leave a fast call and fs.readFile runnable", { timeout: 60_000, skip: !mkfifo && "NOT_RUN: mkfifo" }, async () => {
  const child = await new Promise((resolve, reject) => {
    execFile(
      process.execPath,
      ["--input-type=module", "--eval", scenario],
      { env: { ...process.env, UV_THREADPOOL_SIZE: "4" }, timeout: 40_000, killSignal: "SIGKILL" },
      (error, stdout, stderr) => (error ? reject(new Error(`${error.message}\n${stderr}`)) : resolve(stdout)),
    );
  });
  const { ms } = JSON.parse(child);
  assert.ok(ms < 5_000, `the fast call and the file read took ${ms} ms`);
});

const teardown = `
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { chmodSync, closeSync, constants, mkdtempSync, openSync, readFileSync, rmSync, writeSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout } from "node:timers/promises";
import { Worker } from "node:worker_threads";
import { client } from ${JSON.stringify(entry)};

const dir = mkdtempSync(join(tmpdir(), "layerfs-worker-close-"));
const roots = [];
const writers = [];
let worker;
try {
  const { home } = await client({ root: dir }).home.init();
  const marker = readFileSync(join(home, "layerfs.json"));
  for (let index = 0; index < ${LONG}; index += 1) {
    const root = mkdtempSync(join(dir, "blocked-"));
    chmodSync(root, 0o700);
    execFileSync("mkfifo", [join(root, "layerfs.json")]);
    roots.push(root);
  }
  const script = ${JSON.stringify(`
    import { parentPort, workerData } from "node:worker_threads";
    import { client } from ${JSON.stringify(entry)};
    const pending = workerData.map((root) => client({ root }).home.get());
    parentPort.postMessage("started");
    await Promise.all(pending);
  `)};
  worker = new Worker(new URL("data:text/javascript," + encodeURIComponent(script)), { workerData: roots });
  assert.deepEqual(await once(worker, "message"), ["started"]);
  for (const root of roots) {
    const deadline = Date.now() + 5_000;
    for (;;) {
      try {
        writers.push(openSync(join(root, "layerfs.json"), constants.O_WRONLY | constants.O_NONBLOCK));
        break;
      } catch (error) {
        if (error.code !== "ENXIO" || Date.now() >= deadline) throw error;
        await setTimeout(10);
      }
    }
  }

  const closing = worker.terminate();
  while (writers.length) {
    const writer = writers.pop();
    try { writeSync(writer, marker); } finally { closeSync(writer); }
  }
  await closing;
  assert.equal((await client({ root: dir }).home.get()).state, "ready");
} finally {
  for (const writer of writers) closeSync(writer);
  await worker?.terminate();
  rmSync(dir, { recursive: true, force: true });
}
`;

test("Node Worker teardown can overlap native call completion", { timeout: 30_000, skip: !mkfifo && "NOT_RUN: mkfifo" }, async () => {
  await new Promise((resolve, reject) => {
    execFile(
      process.execPath,
      ["--input-type=module", "--eval", teardown],
      { timeout: 20_000, killSignal: "SIGKILL" },
      (error, _, stderr) => {
        if (error) reject(new Error(`${error.message}\n${stderr}`));
        else if (stderr) reject(new Error(stderr));
        else resolve();
      },
    );
  });
});
