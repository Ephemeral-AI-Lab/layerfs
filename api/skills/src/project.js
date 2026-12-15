// Where a project is: --project, or the current git repository, or the
// current folder when it is not inside one.
import { execFileSync } from "node:child_process";
import { statSync } from "node:fs";
import path from "node:path";

export class UsageError extends Error {
  constructor(message) {
    super(message);
    this.name = "UsageError";
  }
}

function isDirectory(target) {
  try {
    return statSync(target).isDirectory();
  } catch {
    return false;
  }
}

export function resolveProject(explicit) {
  if (explicit !== null && explicit !== undefined) {
    const absolute = path.resolve(explicit);
    if (!isDirectory(absolute)) throw new UsageError(`--project ${explicit} is not a directory`);
    return absolute;
  }
  const cwd = process.cwd();
  try {
    const top = execFileSync("git", ["rev-parse", "--show-toplevel"], {
      cwd,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
    if (top !== "") return path.resolve(top);
  } catch {
    // Not a git work tree, or git is not installed: the current folder is it.
  }
  return cwd;
}
