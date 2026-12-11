# Tricky: newer-write-wins paths

> **Status:** Current general guide.

## When

Several Branches change the same generated or dependency paths, and merging
them by hand is neither possible nor useful: a dependency tree, a build
product, a lockfile that keeps conflicting.

## The rules

| Path | Merge | Why |
| --- | --- | --- |
| source, manifests, lockfile | normal; conflicts show | a person decides |
| dependencies (`node_modules/`, a vendored tree) | newer-write-wins via `/.lww` | cannot be merged by hand; rebuilt from the lockfile |
| generated and build output | newer-write-wins via `/.lww` | deterministic, not hand-merged |
| `/.lww` itself | normal | one line, deliberate |

## Steps

1. Before parallel work starts, write it: in the source folder before
   `project init`, or on a `setup` Branch
   ([init and export](../references/init-export.md#after-import-main-is-read-only)):

   ```text
   # <project>/.lww
   %include .gitignore
   ```

2. List `.lww` in the clone's `.git/info/exclude`, so git does not show it as
   untracked.
3. When a path keeps conflicting and is safe to take from one side, add its
   pattern to `/.lww` in its own Commit, naming which side is newer.
4. On a merge, read `overwritten` in the answer: it lists the paths the rules
   took (the first 20, then `overwritten_count`). Check the list is what you
   expected.

## Check

- A merge that changed a dependency on both sides answers `overwritten` with
  that path, and no `Conflict`.
- A merge that changed a source file on both sides still answers `Conflict`.
- `commit get --detail` on a merge shows `overwritten`, the paths a
  rule decided (the first 20, then `overwritten_count`).

## Pitfalls

- **Adding the lockfile hides a real dependency conflict.** Add it only if it
  keeps conflicting, and only after a person has decided which side wins.
- **`/.lww` is not a Commit filter.** It changes how paths merge, never what
  a `workspace commit` records.
- **A rule on a path with irreplaceable edits loses them.** Keep source and
  hand-written files out of `/.lww`.
- **A rule written after parallel work started does not apply retroactively.**
  Add it before the first merge that needs it.
