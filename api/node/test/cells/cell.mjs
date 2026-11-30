// One #516 cell through the 2.0 `layerfs` package (#533 step 19), ported from
// 1.1.0's api/runtime/test/verify/cells/cell.mjs (#527/#529). The workload
// bodies and verifiers (workloads.mjs) are unchanged.
//   node cell.mjs <C01..C12> <machine> <receipt.json>
// In a fresh private home: store create, Init from an empty folder, a Branch
// `lane` forked from main, one Sandbox on <machine>, then
//   setup   (C09-C11) mount, exec the setup body, Commit, unmount;
//   warm-up mount, exec the timed line, unmount with discard;
//   timed   mount, exec, Commit, unmount;
//   verify  fresh mount, exec the identity and the verifier, unmount with discard;
//   close   the Sandbox, and the home removed.
// LFS533_DAEMON names the daemon for the `native` machine; it reaches the
// home's record through `layerfs machine update native --daemon` (the
// repository's debug `layerfs`, or LFS533_LAYERFS). On any other
// machine the Store is moved there after Init; for `docker`, LFS533_IMAGE is
// the Sandbox image (`machine update docker --image`), and a docker worker
// this home started (`layerfs-<home id8>-docker`) is removed with its data
// volume at the end.
// LFS533_ROOT names an existing LayerFS root whose home already holds
// <machine> (a VM is made once per kind, not per cell): the cell's own
// Store `c<nn>` is made
// there, moved native -> <machine> and, after the cells, moved back to native, then
// removed; the home stays.
// LFS535_PG_URL makes the cell's Store a PostgreSQL Store (#535 phase 8
// item 2): `store connect` of that URL ("{cell}" becomes the cell's
// lower-case name, e.g. a database per cell; no password in it) with
// LFS535_PG_PASSWORD as its password reference (`env:NAME`); the Store is
// never moved, and the cell disconnects it at the end (its data
// stays in the server).
// One cell per command; nothing else runs a cell at the same time, so the
// 1.1.0 host-wide lock is not ported. The receipt holds every step's time,
// the 1-minute load and the verdict.
import { existsSync, mkdtempSync, chmodSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { loadavg, tmpdir } from "node:os";
import { join } from "node:path";
import { execFileSync } from "node:child_process";
import { client } from "../../src/index.js";
import { CF, IDENTITY, command, parseIdentity, parseTimed, timedLine, verifier, sha256 } from "./workloads.mjs";

const hostMachine = process.platform === "darwin" ? "macos-host" : "linux-host";
const [cell, machine, receipt] = process.argv.slice(2);
if (!CF[cell] || !machine || !receipt) {
  console.error("usage: node cell.mjs <C01..C12> <machine> <receipt.json>");
  process.exit(2);
}
const now = () => performance.now();
const round = (ms) => Math.round(ms * 1000) / 1000;
const errorOf = (error) => ({ code: error?.code ?? null, message: String(error?.message ?? error).slice(0, 2000) });
// LFS533_PRODUCT names the product commit where there is no checkout (a
// Linux VM running a copy of this package).
const head = process.env.LFS533_PRODUCT ?? (() => {
  try {
    return execFileSync("git", ["rev-parse", "--short=10", "HEAD"], { encoding: "utf8" }).trim();
  } catch {
    return null;
  }
})();
const out = {
  format: "lfs533-cell/1", cell, machine, product: head, startedAt: new Date().toISOString(),
  load1: loadavg()[0], body: { sha256: sha256(CF[cell][0]) }, ok: false, cause: null, phases: {}, steps: [],
};

async function step(name, call) {
  const at = now();
  try {
    const value = await call();
    out.steps.push({ name, ms: round(now() - at), ok: true });
    return { value, ms: round(now() - at) };
  } catch (error) {
    out.steps.push({ name, ms: round(now() - at), ok: false, error: errorOf(error) });
    throw Object.assign(new Error(`${name}: ${error?.code ?? ""} ${error?.message ?? error}`.trim()), { step: name });
  }
}

// a shared LayerFS root, else a fresh one; its home is the root itself
// while it holds layerfs.json, else `<root>/home`
const shared = process.env.LFS533_ROOT;
const root = shared ?? mkdtempSync(join(tmpdir(), "lfs533-cell-"));
if (!shared) chmodSync(root, 0o700);
const home = existsSync(join(root, "layerfs.json")) ? root : join(root, "home");
const empty = mkdtempSync(join(tmpdir(), "lfs533-src-"));
const lfs = client({ root });
const storeName = shared ? `c${cell.slice(1)}` : "cells";
const project = `${storeName}/p`;
let pushed = false;
const pgUrl = process.env.LFS535_PG_URL?.replaceAll("{cell}", cell.toLowerCase());
out.store = pgUrl ? { kind: "postgresql", host: new URL(pgUrl).hostname } : { kind: "sqlite" };
const name = `c${cell.slice(1)}`;
let sandbox = null;
const mounted = new Set();
const exec = (ws, text, label) => step(label, () => lfs.workspace.exec(ws, text));
const summary = ({ value, ms }) => ({ wallMs: ms, exitCode: value.exit_code, stdout: value.stdout?.slice(0, 2000), stderr: value.stderr?.slice(0, 2000), ...parseTimed(value.stdout) });
const mount = async (label) => {
  const result = await step(`${label}.mount`, () => lfs.workspace.mount(project, "lane", { sandbox }));
  mounted.add(result.value.workspace);
  return result;
};
const unmount = async (label, ws, discard) => {
  const result = await step(`${label}.unmount`, () => lfs.workspace.unmount(ws, { discard }));
  mounted.delete(ws);
  return result;
};
const kindOf = (value) => value?.kind ?? value?.outcome ?? null;

try {
  if (process.env.LFS533_DAEMON) {
    const binary = process.env.LFS533_LAYERFS ?? new URL("../../../../target/debug/layerfs", import.meta.url).pathname;
    await step("machine.update", async () =>
      execFileSync(binary, ["machine", "update", hostMachine, "--daemon", process.env.LFS533_DAEMON], {
        env: { PATH: process.env.PATH, HOME: process.env.HOME, LAYERFS_ROOT: home },
        encoding: "utf8",
      }));
  }
  if (pgUrl) {
    const password = process.env.LFS535_PG_PASSWORD;
    await step("store.connect", () => lfs.store.connect(storeName, pgUrl, password ? { password } : {}));
  } else {
    await step("store.create", () => lfs.store.create(storeName));
  }
  await step("project.init", () => lfs.project.init(project, empty));
  await step("branch.fork", () => lfs.branch.fork(project, "lane", "main"));
  if (machine === "docker" && process.env.LFS533_IMAGE) {
    await step("machine.update", () => lfs.machine.update("docker", { image: process.env.LFS533_IMAGE }));
  }
  if (machine !== hostMachine && !pgUrl) {
    await step("store.move", () => lfs.store.move(storeName, machine));
    pushed = true;
  }
  out.sandbox = (await step("sandbox.create", () => lfs.sandbox.create(name, { machine }))).value;
  sandbox = name;
  const line = timedLine(command(cell));
  if (CF[cell][1]) {
    const { value } = await mount("setup");
    const ran = summary(await exec(value.workspace, CF[cell][1], "setup.exec"));
    if (ran.exitCode !== 0) throw Object.assign(new Error(`setup body exited ${ran.exitCode}: ${ran.stderr}`), { step: "setup.exec" });
    const committed = await step("setup.commit", () => lfs.workspace.commit(value.workspace, { message: `lfs533 ${cell} setup` }));
    await unmount("setup", value.workspace, false);
    out.phases.setup = { exec: ran, commit: committed.value };
  }
  {
    const at = await mount("warmup");
    const ran = summary(await exec(at.value.workspace, line, "warmup.exec"));
    const left = await unmount("warmup", at.value.workspace, true);
    out.phases.warmup = { mountMs: at.ms, exec: ran, unmountMs: left.ms };
  }
  {
    const at = await mount("timed");
    const ws = at.value.workspace;
    const ran = summary(await exec(ws, line, "timed.exec"));
    const committed = await step("timed.commit", () => lfs.workspace.commit(ws, { message: `lfs533 ${cell}` }));
    const left = await unmount("timed", ws, false);
    out.phases.timed = { mountMs: at.ms, workspace: at.value, exec: ran, commitMs: committed.ms, commit: committed.value, unmountMs: left.ms };
  }
  {
    const { value } = await mount("verify");
    const identity = await exec(value.workspace, IDENTITY, "verify.identity");
    out.where = parseIdentity(identity.value.stdout);
    const checked = await exec(value.workspace, verifier(cell), "verify.exec");
    await unmount("verify", value.workspace, true);
    out.phases.verify = { exitCode: checked.value.exit_code, stdout: checked.value.stdout?.slice(0, 2000), stderr: checked.value.stderr?.slice(0, 2000) };
  }
  const timed = out.phases.timed;
  const problems = [];
  if (timed.exec.exitCode !== 0) problems.push(`exec exit ${timed.exec.exitCode}`);
  if (timed.exec.rc !== undefined && timed.exec.rc !== 0) problems.push(`body exit ${timed.exec.rc}`);
  if (!timed.commit || (!timed.commit.commit && kindOf(timed.commit) !== "UpToDate")) problems.push(`Commit answered ${JSON.stringify(timed.commit)}`);
  if (out.phases.verify.exitCode !== 0 || !/^VERIFY OK$/m.test(out.phases.verify.stdout ?? "")) {
    problems.push(`verifier: ${(out.phases.verify.stdout ?? "").trim()} ${(out.phases.verify.stderr ?? "").trim()}`.trim());
  }
  out.ok = problems.length === 0;
  out.cause = problems.join("; ") || null;
} catch (error) {
  out.ok = false;
  out.cause = error.message;
  out.failedStep = error.step ?? null;
} finally {
  for (const ws of mounted) {
    await lfs.workspace.unmount(ws, { discard: true, force: true }).then(
      () => out.steps.push({ name: "cleanup.unmount", ok: true }),
      (error) => out.steps.push({ name: "cleanup.unmount", ok: false, error: errorOf(error) }),
    );
  }
  if (sandbox) await step("sandbox.remove", () => lfs.sandbox.remove(sandbox)).catch((error) => { out.closeError = error.message; });
  if (pgUrl) {
    // its data stays in the server; the home forgets it
    await step("store.disconnect", () => lfs.store.disconnect(storeName)).catch((error) => { out.removeError = error.message; });
  } else if (shared) {
    // the Store comes back to native, then goes; the home and its machine stay
    if (pushed) await step("store.move", () => lfs.store.move(storeName, hostMachine)).catch((error) => { out.pullError = error.message; });
    await step("store.remove", () => lfs.store.remove(storeName)).catch((error) => { out.removeError = error.message; });
  }
  if (machine === "docker" && !shared) {
    // this home's own worker container and data volume, never another's
    // the name its record keeps (`vm_name`), which this build gives as
    // `layerfs-<id8>-docker`
    const id = JSON.parse(readFileSync(join(home, "layerfs.json"), "utf8")).id.slice(0, 8);
    let worker = `layerfs-${id}-docker`;
    try {
      worker = JSON.parse(readFileSync(join(home, "machine", "docker", "record.json"), "utf8")).vm_name ?? worker;
    } catch {
      // no record: nothing was started under another name
    }
    for (const args of [["rm", "-f", worker], ["volume", "rm", `${worker}-data`]]) {
      try {
        execFileSync("docker", args, { stdio: "ignore" });
      } catch {
        out.steps.push({ name: `cleanup.docker ${args.join(" ")}`, ok: false });
      }
    }
  }
  out.endedAt = new Date().toISOString();
  writeFileSync(receipt, JSON.stringify(out, null, 2) + "\n");
  if (!shared) rmSync(root, { recursive: true, force: true });
  rmSync(empty, { recursive: true, force: true });
}
if (out.pullError || out.removeError) {
  out.ok = false;
  out.cause = [out.cause, out.pullError, out.removeError].filter(Boolean).join("; ");
  writeFileSync(receipt, JSON.stringify(out, null, 2) + "\n");
}
console.log(`${cell} ${machine} ${out.store.kind} ${out.ok ? "PASS" : "FAIL"} ${out.cause ?? ""} timed exec ${out.phases.timed?.exec?.wallMs ?? "-"} ms`);
process.exit(out.ok ? 0 : 1);
