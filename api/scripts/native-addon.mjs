// Host builds go beside src/. Targeted builds produce separate prebuilds.
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, renameSync } from "node:fs";
import { dirname, isAbsolute, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { targetFor } from "./node-targets.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const { values } = parseArgs({ options: {
  debug: { type: "boolean" }, features: { type: "string" }, target: { type: "string" },
} });
if (values.features !== undefined && values.features !== "tls") throw new Error("expected --features tls");
const prebuild = values.target === undefined ? undefined : targetFor(values.target);
const os = prebuild?.os ?? process.platform;
const cpu = prebuild?.cpu ?? process.arch;
const suffix = { darwin: "dylib", linux: "so" }[os];
if (!suffix) throw new Error(`native addon builds require macOS or Linux, got ${os}`);
const profile = values.debug ? "debug" : "release";
const configured = process.env.CARGO_TARGET_DIR;
const target = configured ? resolve(root, configured) : join(root, "target");
const outside = relative(root, target);
if (outside.startsWith("..") || isAbsolute(outside)) throw new Error("Cargo target must stay in this worktree");
if (process.env.CARGO_BUILD_TARGET) throw new Error("unset CARGO_BUILD_TARGET and use --target for a prebuild");
const existingRustflags = process.env.RUSTFLAGS ? [process.env.RUSTFLAGS] : [];
if (cpu === "arm64") {
  // Preserve target flags from .cargo/config.toml if overridden by RUSTFLAGS
  for (const flag of ["--cfg aes_armv8", "--cfg polyval_armv8", "--cfg chacha20_force_neon", "-C target-feature=+aes,+sha2"]) {
    if (!existingRustflags.join(" ").includes(flag)) existingRustflags.push(flag);
  }
}
if (os === "darwin") {
  // rust-lang/rust#157750: rustc's post-link strip mis-aligns the LINKEDIT
  // string pool and dyld on macOS 27 rejects the image. Skip rustc's strip;
  // the Xcode linker's own output is aligned.
  // A caller who passes a strip setting in any spelling rustc accepts
  // (-C strip=…, -Cstrip=…, --codegen strip=…, --codegen=strip=…) keeps
  // their own: their choice wins over this default.
  const hasStripFlag = /(?:^|\s)(?:-C\s*strip(?:\s|=)|--codegen[\s=]\s*strip(?:\s|=))/.test(existingRustflags.join(" "));
  if (!hasStripFlag) existingRustflags.push("-C strip=none");
}
const remapFlags = [`--remap-path-prefix ${root}=/`, `--remap-path-prefix ${process.env.HOME || "/root"}=/root-home`];
for (const flag of remapFlags) {
  if (!existingRustflags.join(" ").includes(flag)) existingRustflags.push(flag);
}
const rustflags = existingRustflags.join(" ");
const result = spawnSync("cargo", [
  "+1.85.1", "build", "--manifest-path", "Cargo.toml", "--locked",
  ...(profile === "release" ? ["--release"] : []), "-p", "layerfs-node",
  ...(values.features ? ["--features", values.features] : []),
  ...(prebuild ? ["--target", prebuild.triple] : []),
], { cwd: root, stdio: "inherit", env: { ...process.env, CARGO_TARGET_DIR: target, RUSTFLAGS: rustflags } });
if (result.error) throw result.error;
if (result.status !== 0) process.exit(result.status ?? 1);
const artifact = join(target, prebuild?.triple ?? "", profile, `liblayerfs_node.${suffix}`);
const output = process.env.LAYERFS_NATIVE_OUTPUT
  ? resolve(root, process.env.LAYERFS_NATIVE_OUTPUT)
  : prebuild ? join(target, "node-prebuilds", prebuild.file) : join(root, "api/node/layerfs.node");
mkdirSync(dirname(output), { recursive: true });
const staged = `${output}.${process.pid}.new`;
copyFileSync(artifact, staged);
renameSync(staged, output);
console.log(`Built ${os}/${cpu}: ${output}`);
if (process.env.LAYERFS_NATIVE_OUTPUT) console.log(`The package loads it only when LAYERFS_NATIVE=${output}`);
