// Reading, hashing and listing a skill tree, shared by the installer and its tests.
import { createHash } from "node:crypto";
import { readFileSync, readdirSync, statSync } from "node:fs";
import path from "node:path";

// The record the installer writes at the root of an installed folder. It is
// what makes a user's change distinguishable from a newer copy of the skill.
export const MANIFEST = ".layerfs-skills.json";

export function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

// Relative posix paths of the regular files under root, sorted by name.
export function walkFiles(root, { skip = [] } = {}) {
  const files = [];
  const visit = (dir, prefix) => {
    const entries = readdirSync(dir, { withFileTypes: true }).sort((left, right) => left.name.localeCompare(right.name));
    for (const entry of entries) {
      const relative = prefix === "" ? entry.name : `${prefix}/${entry.name}`;
      if (skip.includes(relative)) continue;
      const absolute = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        visit(absolute, relative);
      } else if (entry.isFile()) {
        files.push(relative);
      } else if (entry.isSymbolicLink()) {
        let target;
        try {
          target = statSync(absolute);
        } catch {
          continue;
        }
        if (target.isFile()) files.push(relative);
      }
    }
  };
  visit(root, "");
  return files;
}

export function readTree(root, options) {
  const tree = new Map();
  for (const relative of walkFiles(root, options)) {
    tree.set(relative, readFileSync(path.join(root, relative)));
  }
  return tree;
}

export function hashTree(root, options) {
  const hashes = new Map();
  for (const [relative, bytes] of readTree(root, options)) {
    hashes.set(relative, sha256(bytes));
  }
  return hashes;
}

export function sameHashes(left, right) {
  if (left.size !== right.size) return false;
  for (const [relative, hash] of left) {
    if (right.get(relative) !== hash) return false;
  }
  return true;
}

// What differs from the baseline, as kinds the command line prints as ~ + -.
export function differences(current, baseline) {
  const changed = [];
  for (const [relative, hash] of current) {
    const other = baseline.get(relative);
    if (other === undefined) changed.push({ path: relative, kind: "added" });
    else if (other !== hash) changed.push({ path: relative, kind: "changed" });
  }
  for (const relative of baseline.keys()) {
    if (!current.has(relative)) changed.push({ path: relative, kind: "missing" });
  }
  return changed.sort((left, right) => left.path.localeCompare(right.path));
}

export function glyph(kind) {
  if (kind === "added") return "+";
  if (kind === "missing") return "-";
  return "~";
}
