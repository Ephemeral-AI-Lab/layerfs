// Exercise the build command on any host with a recording Cargo. Only the
// expected output path exists, so reading a stale host artifact would fail.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

function build(t, triple, suffix, options = [], flags = "") {
  const root = mkdtempSync(join(tmpdir(), "layerfs-node-build-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const scripts = join(root, "api/scripts");
  mkdirSync(scripts, { recursive: true });
  for (const file of ["native-addon.mjs", "node-targets.mjs"]) {
    copyFileSync(new URL(`../../../scripts/${file}`, import.meta.url), join(scripts, file));
  }
  writeFileSync(join(root, "cargo"), `#!/usr/bin/env node
    const { RUSTFLAGS, OPENSSL_STATIC, OPENSSL_LIB_DIR, OPENSSL_INCLUDE_DIR } = process.env;
    require("node:fs").writeFileSync("cargo.json", JSON.stringify({
      args: process.argv.slice(2), RUSTFLAGS, OPENSSL_STATIC, OPENSSL_LIB_DIR, OPENSSL_INCLUDE_DIR,
    }));
  `, { mode: 0o755 });
  const dir = join(root, "target", triple, options.includes("--debug") ? "debug" : "release");
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, `liblayerfs_node.${suffix}`), "artifact");
  const run = spawnSync(process.execPath, ["--input-type=module", "-e", `
    Object.defineProperty(process, "platform", { value: "darwin" });
    Object.defineProperty(process, "arch", { value: "arm64" });
    await import("./api/scripts/native-addon.mjs");
  `, "--", ...options, ...(triple ? ["--target", triple] : [])], {
    cwd: root, encoding: "utf8", timeout: 10_000,
    env: { PATH: `${root}:${process.env.PATH}`, RUSTFLAGS: flags,
      OPENSSL_STATIC: "1", OPENSSL_LIB_DIR: "/lib/ssl", OPENSSL_INCLUDE_DIR: "/include/ssl" },
  });
  assert.equal(run.status, 0, run.stderr);
  return { root, ...JSON.parse(readFileSync(join(root, "cargo.json"), "utf8")) };
}

function checkArm(flags) {
  for (const flag of ["--cfg aes_armv8", "--cfg polyval_armv8", "--cfg chacha20_force_neon", "-C target-feature=+aes,+sha2"]) {
    assert.ok(flags.includes(flag), flag);
  }
}

test("a host build keeps its local output, ARM flags and caller's strip setting", (t) => {
  const host = build(t, "", "dylib", ["--debug", "--features", "tls"], "-Cstrip=symbols");
  assert.deepEqual(host.args, ["+1.85.1", "build", "--manifest-path", "Cargo.toml", "--locked", "-p", "layerfs-node", "--features", "tls"]);
  assert.equal(readFileSync(join(host.root, "api/node/layerfs.node"), "utf8"), "artifact");
  checkArm(host.RUSTFLAGS);
  assert.match(host.RUSTFLAGS, /-Cstrip=symbols/);
  assert.doesNotMatch(host.RUSTFLAGS, /strip=none/);
});

test("Intel macOS on Apple Silicon uses the target dylib and strip workaround without ARM flags", (t) => {
  const cross = build(t, "x86_64-apple-darwin", "dylib");
  assert.deepEqual(cross.args.slice(-5), ["--release", "-p", "layerfs-node", "--target", "x86_64-apple-darwin"]);
  assert.match(cross.RUSTFLAGS, /-C strip=none/);
  assert.doesNotMatch(cross.RUSTFLAGS, /armv8|neon|\+aes/);
  assert.equal(readFileSync(join(cross.root, "target/node-prebuilds/layerfs.darwin-x64.node"), "utf8"), "artifact");
});

test("Linux ARM64 uses the target so and preserves the static OpenSSL environment", (t) => {
  const linux = build(t, "aarch64-unknown-linux-gnu", "so");
  assert.deepEqual(linux.args.slice(-2), ["--target", "aarch64-unknown-linux-gnu"]);
  checkArm(linux.RUSTFLAGS);
  assert.doesNotMatch(linux.RUSTFLAGS, /strip=none/);
  assert.equal(linux.OPENSSL_STATIC, "1");
  assert.equal(linux.OPENSSL_LIB_DIR, "/lib/ssl");
  assert.equal(linux.OPENSSL_INCLUDE_DIR, "/include/ssl");
  assert.equal(readFileSync(join(linux.root, "target/node-prebuilds/layerfs.linux-arm64-gnu.node"), "utf8"), "artifact");
});
