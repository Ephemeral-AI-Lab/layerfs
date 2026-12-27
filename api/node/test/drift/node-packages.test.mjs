import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { targets } from "../../../scripts/node-targets.mjs";

const script = fileURLToPath(new URL("../../../scripts/node-packages.mjs", import.meta.url));
const source = fileURLToPath(new URL("../../", import.meta.url));
const read = (dir, file) => readFileSync(join(dir, file), "utf8");
const manifest = (dir) => JSON.parse(read(dir, "package.json"));

function run(cwd, command, args, success = true) {
  const result = spawnSync(command, args, {
    cwd, encoding: "utf8", timeout: 30_000,
    env: { PATH: process.env.PATH, HOME: cwd, npm_config_offline: "true", npm_config_audit: "false" },
  });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert.equal(result.status === 0, success, result.stdout + result.stderr);
  return success ? result.stdout : result.stderr;
}

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), "layerfs-node-pack-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const out = join(root, "packages");
  const stage = (args, success) => run(root, process.execPath,
    [script, "--out", out, "--artifacts", root, ...args], success);
  return { root, out, stage };
}

test("all four platform manifests and files match the SDK at an exact stable version", (t) => {
  const { root, out, stage } = fixture(t);
  const version = "3.1.0";
  const platforms = ["darwin-arm64", "darwin-x64", "linux-x64-gnu", "linux-arm64-gnu"];
  for (const id of platforms) writeFileSync(join(root, `layerfs.${id}.node`), id);
  writeFileSync(join(root, "notice"), "OpenSSL notice");
  stage(["--version", version, "--openssl-copyright", "notice"]);
  const main = manifest(join(out, "node"));
  assert.equal(main.version, version);
  assert.deepEqual(main.optionalDependencies, Object.fromEntries(platforms.map((id) => [`@layerfs/node-${id}`, version])));
  assert.deepEqual(readdirSync(out).sort(), ["node", ...platforms.map((id) => `node-${id}`)].sort());
  for (const id of platforms) {
    const [os, cpu] = id.split("-");
    const dir = join(out, `node-${id}`);
    const pkg = manifest(dir);
    assert.equal(pkg.name, `@layerfs/node-${id}`);
    assert.equal(pkg.version, version);
    assert.deepEqual(pkg.os, [os]);
    assert.deepEqual(pkg.cpu, [cpu]);
    assert.deepEqual(pkg.libc, os === "linux" ? ["glibc"] : undefined);
    assert.equal(pkg.main, `layerfs.${id}.node`);
    assert.equal(read(dir, pkg.main), id);
    assert.equal(read(dir, "LICENSE"), read(source, "LICENSE"));
    assert.ok(read(dir, "README.md").includes(pkg.name));
    if (os === "linux") assert.equal(read(dir, "OpenSSL.copyright"), "OpenSSL notice");
    else assert.equal(existsSync(join(dir, "OpenSSL.copyright")), false);
  }
  assert.match(stage([], false), /must be empty/);
  assert.equal(manifest(join(out, "node")).version, version);
});

test("incomplete inputs, version ranges and unsupported triples leave no staged packages", (t) => {
  const { out, stage } = fixture(t);
  assert.match(stage([], false), /Missing addon/);
  for (const version of ["^2.0.0", "latest", "2.0.0-rc.01", "2.0.0-"]) {
    assert.match(stage(["--version", version], false), /Invalid package version/);
  }
  assert.match(stage(["--target", "x86_64-unknown-linux-musl"], false), /Unsupported Node addon target/);
  assert.equal(existsSync(out), false);
});

test("npm pack refuses a platform package after its binary disappears", (t) => {
  const { root, out, stage } = fixture(t);
  const file = "layerfs.linux-x64-gnu.node";
  writeFileSync(join(root, file), "addon");
  stage(["--target", "x86_64-unknown-linux-gnu"]);
  const dir = join(out, "node-linux-x64-gnu");
  assert.equal(manifest(dir).version, manifest(source).version);
  assert.equal(existsSync(join(dir, "OpenSSL.copyright")), false);
  rmSync(join(dir, file));
  const error = run(dir, "npm", ["pack", "--pack-destination", root], false);
  assert.ok(error.includes(`${file} is missing`), error);
  assert.equal(readdirSync(root).some((file) => file.endsWith(".tgz")), false);
});

test("prerelease tarballs install offline and load the native package in a clean project", (t) => {
  const { root, out, stage } = fixture(t);
  const host = targets.find(({ os, cpu }) => os === process.platform && cpu === process.arch);
  const version = "2.0.0-nightly.20261227";
  copyFileSync(process.env.LAYERFS_NATIVE ?? join(source, "layerfs.node"), join(root, host.file));
  writeFileSync(join(root, "notice"), "OpenSSL notice");
  stage(["--pack", "--version", version, "--target", host.triple, "--openssl-copyright", "notice"]);

  function checkTarball(name, files) {
    const archive = join(out, `${name.slice(1).replace("/", "-")}-${version}.tgz`);
    const pkg = JSON.parse(run(root, "tar", ["-xOzf", archive, "package/package.json"]));
    assert.equal(pkg.name, name);
    assert.equal(pkg.version, version);
    const entries = run(root, "tar", ["-tzf", archive]).trim().split("\n");
    const expected = ["package.json", "LICENSE", "README.md", ...files];
    assert.deepEqual(entries.sort(), expected.map((file) => `package/${file}`).sort());
    return archive;
  }
  const main = checkTarball("@layerfs/node", ["src/index.js", "src/index.d.ts", "src/native.js", "src/errors.js", "src/values.js"]);
  const native = checkTarball(host.name, [host.file, ...(host.libc ? ["OpenSSL.copyright"] : [])]);
  writeFileSync(join(root, "package.json"), '{"private":true}');
  run(root, "npm", ["install", "--offline", "--ignore-scripts", main, native]);
  const sdk = manifest(join(root, "node_modules/@layerfs/node"));
  assert.deepEqual(sdk.optionalDependencies, Object.fromEntries(targets.map(({ name }) => [name, version])));
  const count = run(root, process.execPath, ["--input-type=module", "-e",
    'import { table } from "@layerfs/node"; console.log(table.length)']);
  assert.equal(count.trim(), "92");
});
