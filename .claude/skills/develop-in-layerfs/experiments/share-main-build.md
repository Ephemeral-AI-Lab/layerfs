# Share main's build (2026-12-12)

**Question.** When a piece of work takes newer `main`, does building it over
a build of `main` save time?

**Environment.** A 12-crate Rust workspace (Quarry v4), nine publishers on
one project; `docker` Sandboxes, one per piece.

**Settings.**

| Arm | How the piece takes `main` | Build it starts from |
| --- | --- | --- |
| Take `main` into the task | merge `main` into the task Branch | the piece's own build; every file `main` changed is stamped new |
| Merge onto `main` | `branch merge <project> main <task> --into <task>-tN` | a build of `main`'s exact head, forked; only the piece's changes are new |

**Results** (one sample each).

| | Take `main` into the task | Merge onto `main` |
| --- | --- | --- |
| Crates recompiled | 12 | 5 |
| Debug build | 89 s | 51 s |
| Release build | no gain | no gain |

Tests, the corpus count and the release binary's hash matched a clean build.

## Decision

Merge the piece onto `main` and build over the shared build of `main`, with
the freshness step on every build; without it a release build once compiled
nothing. It pays when the piece's changes reach few crates and builds are
long; it costs a Sandbox per piece and a Branch per take.

## Reflection

- The gain comes from file times, not from the merge: taking `main` into a
  task stamps every file `main` changed, so cargo recompiles them.
- The freshness step is what makes a shared build safe: a build tool that
  compares times takes a stale output as fresh after a merge or fork.

## Lessons for the skill

| Lesson | Skill change | Status |
| --- | --- | --- |
| Take `main` by merging the piece onto it, not `main` into the piece | [Rust example](../examples/rust-layerfs.md#take-newer-main) | done |
| Every build over a shared build starts with the freshness step | [work](../references/work.md#freshness), rule 4 | done |
| A kept build pays only when every task can mount it: one build of `main`, not one per builder | see [Rust build shape](rust-build-shape.md) | done (this change) |
