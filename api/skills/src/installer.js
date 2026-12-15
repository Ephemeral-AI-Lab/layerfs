// One install folder at a time: install, inspect (list), replace and uninstall.
// A folder is "changed" when it no longer matches the record written at install,
// so a newer copy of the skill is safe to write but a user's edit is not.
import {
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { MANIFEST, differences, hashTree, sameHashes, walkFiles } from "./files.js";

// The only install formats: project-level, never a user-home folder. Each
// skill is a folder of its own under the format's skills folder.
export const AGENTS = Object.freeze({
  claude: ".claude/skills",
  agents: ".agents/skills",
});

export function readManifest(dir) {
  const file = path.join(dir, MANIFEST);
  if (!existsSync(file)) return null;
  let parsed;
  try {
    parsed = JSON.parse(readFileSync(file, "utf8"));
  } catch {
    return null;
  }
  if (parsed === null || parsed.schema !== 1 || typeof parsed.files !== "object" || parsed.files === null) return null;
  const files = new Map();
  for (const [relative, hash] of Object.entries(parsed.files)) {
    if (typeof hash !== "string") return null;
    files.set(relative, hash);
  }
  return { schema: 1, package: parsed.package, version: parsed.version, skill: parsed.skill, files };
}

// current: the shipped copy; outdated: our copy, before this package's version;
// changed: the user edited, added or removed something; missing: no folder.
export function inspect(dir, sourceHashes) {
  if (!existsSync(dir)) return { state: "missing", changed: [] };
  if (!statSync(dir).isDirectory()) return { state: "not-folder", changed: [] };
  const current = hashTree(dir, { skip: [MANIFEST] });
  const manifest = readManifest(dir);
  // An empty folder holds nothing to protect, so it is installed into. Anything
  // else without a record is a user's tree this installer cannot vouch for.
  if (manifest === null && current.size === 0) return { state: "missing", changed: [] };
  if (sameHashes(current, sourceHashes)) {
    return {
      state: "current",
      changed: [],
      needs_manifest: !(manifest !== null && sameHashes(current, manifest.files)),
      manifest,
    };
  }
  if (manifest !== null && sameHashes(current, manifest.files)) {
    return { state: "outdated", changed: [], needs_manifest: false, manifest };
  }
  return {
    state: "changed",
    changed: differences(current, manifest !== null ? manifest.files : sourceHashes),
    needs_manifest: false,
    manifest,
  };
}

function writeManifest(dir, skill, meta) {
  const files = {};
  for (const relative of [...skill.files.keys()].sort()) files[relative] = skill.hashes.get(relative);
  const body = { schema: 1, package: meta.package, version: meta.version, skill: skill.name, files };
  writeFileSync(path.join(dir, MANIFEST), `${JSON.stringify(body, null, 2)}\n`, { mode: 0o644 });
}

function pruneEmptyDirs(root) {
  for (const entry of readdirSync(root, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const child = path.join(root, entry.name);
    pruneEmptyDirs(child);
    if (readdirSync(child).length === 0) rmdirSync(child);
  }
}

function writeTree(dir, skill, meta) {
  mkdirSync(dir, { recursive: true });
  const current = hashTree(dir, { skip: [MANIFEST] });
  const written = [];
  const removed = [];
  for (const [relative, bytes] of skill.files) {
    if (current.get(relative) === skill.hashes.get(relative)) continue;
    const absolute = path.join(dir, relative);
    mkdirSync(path.dirname(absolute), { recursive: true });
    writeFileSync(absolute, bytes, { mode: 0o644 });
    written.push(relative);
  }
  for (const relative of current.keys()) {
    if (skill.files.has(relative)) continue;
    rmSync(path.join(dir, relative), { force: true });
    removed.push(relative);
  }
  pruneEmptyDirs(dir);
  writeManifest(dir, skill, meta);
  return { written: written.sort(), removed: removed.sort() };
}

export function install(dir, skill, meta, { force = false, create = true } = {}) {
  const status = inspect(dir, skill.hashes);
  if (status.state === "missing") {
    if (!create) return { state: "missing", written: [], removed: [] };
    const { written, removed } = writeTree(dir, skill, meta);
    return { state: "installed", written, removed };
  }
  if (status.state === "not-folder") return { state: "not-folder", written: [], removed: [] };
  if (status.state === "current") {
    if (!status.needs_manifest) return { state: "current", written: [], removed: [] };
    writeManifest(dir, skill, meta);
    return { state: "current", written: [MANIFEST], removed: [] };
  }
  if (status.state === "outdated" || force) {
    const { written, removed } = writeTree(dir, skill, meta);
    return { state: status.state === "outdated" ? "updated" : "replaced", written, removed };
  }
  return { state: "changed", written: [], removed: [], changed: status.changed };
}

export function uninstall(dir, skill, { force = false } = {}) {
  const status = inspect(dir, skill.hashes);
  if (status.state === "missing") return { state: "missing" };
  if (status.state === "not-folder") return { state: "not-folder" };
  if (status.state === "changed" && !force) return { state: "changed", changed: status.changed };
  const files = walkFiles(dir).filter((relative) => relative !== MANIFEST);
  rmSync(dir, { recursive: true, force: true });
  return { state: "removed", files };
}
