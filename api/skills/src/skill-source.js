// The skills this package ships: the copies the build step puts in skill/, or
// the repository's skills/<name> when running from a checkout.
import { statSync } from "node:fs";
import path from "node:path";
import { readTree, sha256 } from "./files.js";

// Installed together, in this order: contribute-to-layerfs and maintain-layerfs
// link to the others as sibling folders and do not work without them.
export const SKILL_NAMES = Object.freeze(["develop-in-layerfs", "contribute-to-layerfs", "maintain-layerfs"]);

function isFile(target) {
  try {
    return statSync(target).isFile();
  } catch {
    return false;
  }
}

export function isSkillDir(dir) {
  return isFile(path.join(dir, "SKILL.md"));
}

// Candidates are tried in order: the packaged copy first, so an installed
// package never picks up a skill folder that happens to sit above it. The
// repository copy is the fallback that makes the checkout work without a build.
export function skillCandidates(packageRoot, name) {
  const candidates = [path.join(packageRoot, "skill", name)];
  let dir = packageRoot;
  for (;;) {
    const parent = path.dirname(dir);
    if (parent === dir) break;
    candidates.push(path.join(parent, "skills", name));
    dir = parent;
  }
  return candidates;
}

export function resolveSkill(packageRoot, name) {
  const candidates = skillCandidates(packageRoot, name);
  const found = candidates.find(isSkillDir);
  if (found === undefined) {
    throw new Error(
      `the package does not carry the ${name} skill; run \`npm run build:skill\` in ${packageRoot} ` +
        `(looked in ${candidates.join(", ")})`,
    );
  }
  const files = readTree(found);
  const hashes = new Map();
  for (const [relative, bytes] of files) hashes.set(relative, sha256(bytes));
  return { name, dir: found, files, hashes };
}

export function resolveSkills(packageRoot) {
  return SKILL_NAMES.map((name) => resolveSkill(packageRoot, name));
}
