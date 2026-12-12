// `npm pack` for a platform artifact: copy the package into a temporary
// staging directory, stamp its package.json with the os/cpu/libc triple of
// the host the artifact was built on, and pack from there.
//
// Why: the npm publish is a single linux-x64-glibc artifact today, and the
// os/cpu/libc fields in the published manifest stop npm installing it on a
// wrong platform (EBADPLATFORM). But the same fields in the source tree also
// block in-repo consumers — api/mcp depends on @layerfs/node as file:../node,
// and npm applies the gate to file: dependencies too, so `npm install` in
// api/mcp fails on every macOS and Linux-arm64 host even though the addon is
// built right there. The source tree therefore carries no platform fields;
// this script puts them back exactly where they belong: in the tarball.
//
// usage: node pack-platform-stamp.mjs <package-dir> [pack-destination]
import { spawnSync } from "node:child_process";
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const dir = resolve(process.argv[2] ?? (() => { throw new Error("usage: node pack-platform-stamp.mjs <package-dir> [pack-destination]") })());
const out = process.argv[3] ? resolve(process.argv[3]) : undefined;
const libc = { linux: "glibc" }[process.platform]; // musl hosts are not a supported artifact target today
if (!libc && process.platform === "linux") throw new Error("musl libc is not a supported artifact target");
const triple = { os: [process.platform], cpu: [process.arch], ...(libc ? { libc: [libc] } : {}) };
if (process.platform === "darwin") delete triple.libc; // no libc dimension on macOS
const stage = mkdtempSync(join(tmpdir(), "layerfs-pack-"));
try {
  cpSync(dir, stage, { recursive: true, filter: (src) => !src.includes("node_modules") });
  const manifest = join(stage, "package.json");
  const json = JSON.parse(readFileSync(manifest, "utf8"));
  Object.assign(json, triple);
  writeFileSync(manifest, JSON.stringify(json, null, 2) + "\n");
  const pack = spawnSync("npm", ["pack", ...(out ? ["--pack-destination", out] : [])], { cwd: stage, stdio: "inherit" });
  process.exit(pack.status ?? 1);
} finally {
  rmSync(stage, { recursive: true, force: true });
}
