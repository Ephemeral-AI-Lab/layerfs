// The build folder a contract test runs the `layerfs` command from (#1660):
// `bin/` with the built command, `bundle/linux-<arch>/` with a sealed-shape
// bundle — the three programs, the image archive and a `bundle.json` whose
// hashes name them — and a `layerfs-daemon` stamped as this build, so the
// command's `home doctor` answers the same for the package and the command
// wherever the repository sits, without a bundle sealed elsewhere. The
// folder is removed when the returned `close` runs.
import { createHash } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../../../", import.meta.url));
const target = process.env.CARGO_TARGET_DIR
  ? resolve(root, process.env.CARGO_TARGET_DIR)
  : join(root, "target");

/** The repository's debug build of the command, or the one `LAYERFS_CLI` names. */
export const command = process.env.LAYERFS_CLI || join(target, "debug", "layerfs");

/** The bundle folder name of this host's architecture, as the product names it. */
const folder = () => `linux-${process.arch === "x64" ? "x86_64" : process.arch}`;

const sha256 = (text) => createHash("sha256").update(text).digest("hex");

/** The package's own version, the bundle manifest names. */
const version = JSON.parse(readFileSync(new URL("../../package.json", import.meta.url))).version;

/**
 * A build folder under `dir`: `bin/layerfs` copied from `source`, and
 * `bundle/<folder>/` holding the three programs, the image archive and a
 * `bundle.json` naming them. Returns `{ folder, close }`.
 */
export function buildFolder(source, dir = mkdtempSync(join(tmpdir(), "layerfs-contract-build-"))) {
  mkdirSync(join(dir, "bin"), { recursive: true });
  const bundle = join(dir, "bundle", folder());
  mkdirSync(bundle, { recursive: true });
  copyFileSync(source, join(dir, "bin", "layerfs"));
  const files = {};
  for (const name of ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"]) {
    const path = join(bundle, name);
    writeFileSync(path, `stub ${name}\n`);
    chmodSync(path, 0o755);
    files[name] = sha256(readFileSync(path));
  }
  const image = join(bundle, "sandbox-image.tar");
  writeFileSync(image, "");
  files["sandbox-image.tar"] = sha256(readFileSync(image));
  // The daemon is stamped as this build first, so `home doctor` finds the
  // host machine's daemon beside the bundle and it is this build's, and
  // the manifest's hashes are computed after that write: every hash in
  // `bundle.json` names the bytes on disk. (`home doctor` checks the
  // manifest's shape — version, platform, a sha256-shaped `hash` — and
  // the daemon's stamp, not these file hashes; the manifest still names
  // the bytes it holds, so a reader of the folder is never misled.)
  const daemon = join(bundle, "layerfs-daemon");
  writeFileSync(
    daemon,
    Buffer.concat([
      readFileSync(daemon),
      Buffer.from("layerfs-build-identity:0000000000000000000000000000000000000000:clean"),
    ]),
  );
  files["layerfs-daemon"] = sha256(readFileSync(daemon));
  const runtime = sha256(
    JSON.stringify({
      "layerfs": files["layerfs"],
      "layerfs-daemon": files["layerfs-daemon"],
      "layerfs-sandbox-helper": files["layerfs-sandbox-helper"],
    }),
  );
  writeFileSync(
    join(bundle, "bundle.json"),
    JSON.stringify({
      version,
      platform: folder(),
      protocol: 3,
      files,
      runtime,
      hash: sha256(JSON.stringify(files)),
    }),
  );
  return {
    folder: dir,
    close: () => rmSync(dir, { recursive: true, force: true }),
  };
}
