// Run a copy of the loader in isolation so neither the local addon nor a
// developer's installed optional dependencies affect the result.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const src = fileURLToPath(new URL("../../src", import.meta.url));
const addon = process.env.LAYERFS_NATIVE ?? fileURLToPath(new URL("../../layerfs.node", import.meta.url));

function load(root, env, platform = process.platform, arch = process.arch, glibc = true) {
  const run = spawnSync(process.execPath, ["--input-type=module", "-e", `
    Object.defineProperty(process, "platform", { value: ${JSON.stringify(platform)} });
    Object.defineProperty(process, "arch", { value: ${JSON.stringify(arch)} });
    process.report.getReport = () => ({ header: { glibcVersionRuntime: ${glibc} ? "2.39" : undefined } });
    const { native } = await import("./api/node/src/native.js");
    console.log(native.origin ?? typeof native.table);
  `], {
    cwd: root,
    env: { PATH: process.env.PATH, ...env },
    encoding: "utf8",
    timeout: 30_000,
  });
  assert.equal(run.error, undefined);
  return run;
}

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "layerfs-node-native-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "api/node"), { recursive: true });
  cpSync(src, join(root, "api/node/src"), { recursive: true });
  writeFileSync(join(root, "api/node/package.json"), '{"type":"module"}');
  return root;
}

test("a missing addon is one clear error, and no source-tree path is tried", (t) => {
  const root = fixture(t);
  // decoys where the old fallbacks looked: loading one would fail differently
  mkdirSync(join(root, "api/crates/layerfs-node"), { recursive: true });
  writeFileSync(join(root, "api/crates/layerfs-node/layerfs.node"), "not an addon");
  writeFileSync(join(root, "layerfs.node"), "not an addon");

  const none = load(root, {});
  assert.notEqual(none.status, 0);
  assert.match(none.stderr, /the LayerFS native addon is missing/);
  assert.ok(none.stderr.includes(join(root, "api/node/layerfs.node")), "names the path it looked at");
  assert.ok(none.stderr.includes(`${process.platform}/${process.arch}`), "names the platform and architecture");
  assert.match(none.stderr, /native-addon\.mjs/);
  assert.match(none.stderr, /npm --prefix api run build:native/);
  assert.ok(none.stderr.includes(`Install @layerfs/node-${process.platform}-${process.arch}${process.platform === "linux" ? "-gnu" : ""}`));
  assert.match(none.stderr, /LAYERFS_NATIVE/);
  assert.doesNotMatch(none.stderr, /could not be loaded/, "the decoys were not tried");

  const named = load(root, { LAYERFS_NATIVE: join(root, "nowhere.node") });
  assert.notEqual(named.status, 0);
  assert.match(named.stderr, /named by LAYERFS_NATIVE/);
  assert.ok(named.stderr.includes(join(root, "nowhere.node")));

  // a file that is not an addon is named, with the platform
  const broken = load(root, { LAYERFS_NATIVE: join(root, "layerfs.node") });
  assert.notEqual(broken.status, 0);
  assert.match(broken.stderr, /could not be loaded on /);

  // the package's own addon is used when it is there
  cpSync(addon, join(root, "api/node/layerfs.node"));
  const own = load(root, {});
  assert.equal(own.status, 0, own.stderr);
  assert.equal(own.stdout.trim(), "function");

  // LAYERFS_NATIVE wins over the package's own
  const over = load(root, { LAYERFS_NATIVE: join(root, "nowhere.node") });
  assert.notEqual(over.status, 0);
  assert.match(over.stderr, /named by LAYERFS_NATIVE/);
  assert.notEqual(load(root, { LAYERFS_NATIVE: "" }).status, 0);
  assert.notEqual(load(root, { LAYERFS_NATIVE: "layerfs.node" }).status, 0);
});

test("the correct optional package loads on each supported platform", (t) => {
  const root = fixture(t);
  const platforms = [
    ["darwin", "arm64", "darwin-arm64"], ["darwin", "x64", "darwin-x64"],
    ["linux", "x64", "linux-x64-gnu"], ["linux", "arm64", "linux-arm64-gnu"],
  ];
  for (const [, , id] of platforms) {
    const dir = join(root, "node_modules/@layerfs", `node-${id}`);
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "index.js"), `module.exports = { origin: "${id}", Calls: class {} };`);
  }
  for (const [platform, arch, id] of platforms) {
    const run = load(root, {}, platform, arch, platform === "linux");
    assert.equal(run.status, 0, run.stderr);
    assert.equal(run.stdout.trim(), id);
  }

  const local = join(root, "api/node/layerfs.node");
  cpSync(addon, local);
  assert.equal(load(root, {}).stdout.trim(), "function");
  writeFileSync(local, "broken local addon");
  const broken = load(root, {});
  assert.notEqual(broken.status, 0);
  assert.match(broken.stderr, /layerfs\.node could not be loaded/);
  cpSync(addon, join(root, "explicit.node"));
  const explicit = load(root, { LAYERFS_NATIVE: "./explicit.node" });
  assert.equal(explicit.status, 0, explicit.stderr);
  assert.equal(explicit.stdout.trim(), "function");
});

test("unsupported hosts get actionable platform errors", (t) => {
  const root = fixture(t);
  for (const [platform, arch, error] of [
    ["win32", "x64", /Windows.*WSL2/],
    ["linux", "arm64", /requires glibc.*musl/],
    ["linux", "riscv64", /linux\/riscv64/],
    ["freebsd", "x64", /freebsd\/x64/],
  ]) {
    const run = load(root, {}, platform, arch, false);
    assert.notEqual(run.status, 0);
    assert.match(run.stderr, error);
  }
});
