# Tricky: source and build output in two Stores

> **Status:** Current general guide.

## When

Build output must be compacted while source stays mounted, backed up without
its bytes, or dropped as a whole — and one Store cannot do that without
touching the other. A second Store gives the output its own history.

## The choice

| | One Store (default) | Two Stores |
| --- | --- | --- |
| Layout | source and output as two projects of one Store | a source Store and a build Store |
| Choose when | most projects | a Store must be compacted or backed up while the other stays mounted; source backups without build bytes; dropping every build at once |
| Cost | — | one more Store daemon in each Sandbox (90–270 MB; #887, 2026-12-02); no deduplication across Stores |

## Steps

1. **Make the second Store.** `layerfs store create <build> [--machine M]`
   for SQLite, or `store connect <build> <url> --user U --password-stdin`
   and `store attach <build> --machine M` for each machine that builds.
2. **Make it reachable where builds run.** Every machine that mounts either
   Store must reach it; for SQLite that means the Store lives on the machine
   its Sandboxes run on.
3. **The build project.** Import a folder holding only a short README as
   `<build>/<project>-target`, then fork `base` from its `main`.
4. **Mount both in one Sandbox**, under fixed names:

   ```text
   layerfs workspace mount <store>/<repo> <task> --sandbox <box> --name <agent>-src
   layerfs workspace mount <build>/<repo>-target base --sandbox <box> --name <agent>-target
   ```

5. **Point the build tool's output at the target mount** (an output-directory
   setting), build, and commit the target on its own: a source Commit never
   carries the output.
6. **End the target mount with the source's task**, or `--discard` what the
   next task does not reuse.

## Check

- `store list` shows both Stores `ready` on the machines that need them.
- `commit diff <store>/<repo> <task> --from main` has no output paths.
- `machine stats <m> --with space` shows both Stores, and the build one grows only when
  output is committed.

## Pitfalls

- **Both Stores must be reachable from every machine that builds.** One
  unreachable Store blocks its mount, not the other.
- **Content is deduplicated only within a Store.** The same bytes in both
  Stores cost twice.
- **Two Stores are two daemons.** A Sandbox that mounts both carries both;
  plan the memory.
- **The output Store needs its own backup decision.** It often needs none:
  it is rebuildable.
