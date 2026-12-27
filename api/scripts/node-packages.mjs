// Stage the JS package and one or all native packages without editing the checkout.
import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { targetFor, targets } from "./node-targets.mjs";

const { values } = parseArgs({ options: {
  out: { type: "string" },
  artifacts: { type: "string" },
  version: { type: "string" },
  target: { type: "string" },
  pack: { type: "boolean" },
  "openssl-copyright": { type: "string" },
} });
if (!values.out) {
  throw new Error("usage: node-packages.mjs --out <dir> [--pack] [--artifacts <dir>] [--version <semver>] [--target <rust-triple>] [--openssl-copyright <file>]");
}
const source = fileURLToPath(new URL("../node/", import.meta.url));
const main = JSON.parse(readFileSync(join(source, "package.json"), "utf8"));
const version = values.version ?? main.version;
// Require an exact npm version. Numeric SemVer identifiers have no leading zeros.
const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/.exec(version);
if (!match || match[4]?.split(".").some((part) => /^0\d+$/.test(part))) {
  throw new Error(`Invalid package version: ${version}`);
}
const selected = values.target === undefined ? targets : [targetFor(values.target)];
const artifacts = values.artifacts ?? resolve(source, "../../", process.env.CARGO_TARGET_DIR ?? "target", "node-prebuilds");
const copyright = values["openssl-copyright"];
const out = resolve(values.out);

// Check all inputs before staging anything. Never mix runs or remove existing files.
for (const { file } of selected) {
  const path = join(artifacts, file);
  if (!statSync(path, { throwIfNoEntry: false })?.isFile()) throw new Error(`Missing addon: ${path}`);
}
if (copyright && !statSync(copyright).isFile()) throw new Error(`Expected a file: ${copyright}`);
mkdirSync(out, { recursive: true });
if (readdirSync(out).length) throw new Error(`Output directory must be empty: ${out}`);

const packages = [];
function stage(manifest) {
  const dir = join(out, manifest.name.slice("@layerfs/".length));
  mkdirSync(dir);
  copyFileSync(join(source, "LICENSE"), join(dir, "LICENSE"));
  writeFileSync(join(dir, "package.json"), JSON.stringify(manifest, null, 2) + "\n");
  packages.push(dir);
  return dir;
}

for (const { name, os, cpu, libc, file } of selected) {
  const notice = libc && copyright;
  const dir = stage({
    name, version,
    description: `Native addon for @layerfs/node on ${os} ${cpu}${libc ? " (glibc)" : ""}.`,
    license: main.license,
    repository: main.repository,
    publishConfig: main.publishConfig,
    engines: main.engines,
    os: [os], cpu: [cpu], ...(libc && { libc: [libc] }),
    main: file,
    files: [file, "LICENSE", ...(notice ? ["OpenSSL.copyright"] : [])],
    scripts: {
      prepack: `node -e "if (!require('node:fs').lstatSync('${file}', { throwIfNoEntry: false })?.isFile()) throw new Error('${file} is missing')"`,
    },
  });
  copyFileSync(join(artifacts, file), join(dir, file));
  if (notice) copyFileSync(copyright, join(dir, "OpenSSL.copyright"));
  writeFileSync(join(dir, "README.md"), `# ${name}\n\nNative addon for [@layerfs/node](https://www.npmjs.com/package/@layerfs/node). Install the SDK with optional dependencies enabled.\n`);
}

const dir = stage({
  ...main, version,
  optionalDependencies: Object.fromEntries(targets.map(({ name }) => [name, version])),
});
cpSync(join(source, "src"), join(dir, "src"), { recursive: true });
copyFileSync(join(source, "README.md"), join(dir, "README.md"));
console.log(`Staged @layerfs/node@${version} and ${selected.length} native package(s) in ${out}`);
if (values.pack) {
  for (const cwd of packages) {
    execFileSync("npm", ["pack", "--offline", "--pack-destination", out], { cwd, stdio: "inherit" });
  }
}
