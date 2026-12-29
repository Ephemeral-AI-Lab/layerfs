# Rust build shape (2026-12-13)

**Question.** How should a large Rust workspace keep its build output in
LayerFS so that a fresh mount is warm and saves stay small: in which Store,
and with what kept?

**Environment.** LayerFS developing itself: 23 workspace crates, about 280
test executables. Source and build output in two PostgreSQL Stores on one
host; Sandbox on `docker` (14 CPUs, 11.7 GiB), image `rust:1.85.1-bookworm`,
`CARGO_BUILD_JOBS=6`. LayerFS `ffa5e94`, then `1f3bc38`.

**Settings.**

| Arm | Test executables | Debug info | `incremental/` |
| --- | --- | --- | --- |
| A | pruned before saving | the repository's profile | pruned |
| B | kept | the repository's profile | pruned |
| C | kept | stripped (`CARGO_PROFILE_{DEV,TEST}_DEBUG=0`, `…_STRIP=debuginfo`) | pruned |

C was then corrected twice: a fixed CLI identity (`LAYERFS_BUILD_COMMIT`,
`LAYERFS_BUILD_DIRTY`), and a test variant built with
`cargo test --no-run` instead of `cargo build --tests`.

**Results.** Cache states: `cold` (empty target), `warm` (after a build in
the same mount), `fresh` (a new mount of a saved build). One sample each.

| | A | B | C (final) |
| --- | --- | --- | --- |
| Cold build with tests | 429 s | 429 s | 370 s |
| Build Branch size saved | 1.4 GB | ~23 GB (not saved) | 5.9 GB |
| First save | 59 s, 298 MB stored | — | 244 s, 1.7 GB stored |
| Later save, one-crate change | — | — | 120 s, 136 MB stored |
| Fresh, no change, test build | 466 s (every test crate recompiles) | — | 5 s, nothing compiled |
| Warm, edit in the top crate, test build | — | — | 55 s (38 s with `incremental/` kept) |
| Fresh, edit in a low crate, test build | ≥ 466 s | — | 412 s |
| One test executable | — | 193 MB | 82 MB |

Narrowing or changing the build, on a fresh mount of C:

| Command | Time | Crates compiled |
| --- | --- | --- |
| `cargo test -p <top crate> --no-run` | 162 s | 131 |
| `cargo test --workspace --test <target> --no-run` (0 crates on 2026-12-25: [measured again](rust-two-stores.md#does-a-narrowed-build-reuse-the-saved-one)) | 119 s | 127 |
| `cargo test --no-run` over a `cargo build --tests` baseline | 435 s | most |
| `cargo build --workspace` after a `cargo test` baseline | 54 s | 2 (the program binaries) |
| `cargo test --workspace --tests -- <filter matching nothing>`, first run | 163 s | 0 (274 executables read from the Store) |
| the same, second run | 10 s | 0 |

## Decision

**Two Stores**, one for the source and one for build output:

- Build output churns (GBs per build, 0.1–0.3 GB per `main` move); source is
  small and permanent. In one Store the build history grows inside the
  record and cannot be dropped apart from it: one such Store reached 97 GB.
- The build Store can be reset or dropped with no risk to the record.
- The record takes many small Commits; the build Store one large save per
  `main`: apart, neither slows the other.
- The cost is one more daemon per Sandbox (90–270 MB) and a second database.

**C as the default:** one build of `main`, stripped, test executables kept,
`incremental/` deleted, saved once per new `main`; task builds discard.
Revised 2026-12-21: a task keeps its build mount through its rounds (the
once-a-day limit of that day was [dropped](rust-two-stores.md) on 2026-12-25); the "0.1–0.3 GB per `main` move" above and the
"~136 MB per save" in the Reflection are superseded by the measured
0.47–0.97 GB per `main`-build Save after a `main` move; 136 MB holds for a
one-crate change ([Build Save reuse](build-save-reuse.md)).

- A kept build exists so that a fresh mount is warm. A gives that up for the
  test suite: every fresh check recompiles every test crate, as long as a
  cold build. A stays the choice when storage matters more than check speed.
- B is warm but three quarters of its test executables is debug info that
  no check reads. Dropped.
- C is warm (5 s with no change) at 5.9 GB, and later saves deduplicate
  against the first.
- `incremental/` costs 3.5–6.4 GB per save for about 17 s per edit in the
  crate being edited: deleted.

## Reflection

| Estimate | Measured | Why it was off |
| --- | --- | --- |
| Stripped test executable 40 MB | 82 MB | `strip=debuginfo` keeps symbols; 40 MB was `strip -g` |
| Growth 5–15 GB per 10 `main` moves | ~136 MB per save | counted compression, not chunk deduplication and same-path deltas |
| Edit in a low crate 3–5 min with C | 412 s | recompiling the crates above it dominates, not linking |
| No-change fresh check in seconds | 74–98 s at first | the probe mounted the source under another name (`scen-src`, built as `build-b2-src`); the build script watches absolute paths, so all 4,278 looked missing (cargo: `RerunIfChangedOutputPathsChanged`); under the build's own name nothing reran |
| Pruned test executable costs a relink | a recompile of its crate | a test target's only artifact is its executable |

Mistakes in the method: the first baseline held only some of the commands
the checks ran, so the others found cold variants; one clippy run left out
`-- -D warnings`; one probe edit failed a lint; numbers were quoted before
they were measured.

## Lessons for the skill

| Lesson | Skill change | Status |
| --- | --- | --- |
| Keep build output in its own Store once you keep it at all | [setup](../references/setup.md#1-decide): two Stores once build output is kept | done (this change) |
| A kept build pays only if a fresh mount is warm | [Rust example](../examples/rust-layerfs.md): one main build, task builds discard | done (this change) |
| Never prune what the next build needs to be warm | [The main build](../examples/rust-layerfs.md#the-builder): keep test executables, prune old variants and `incremental/` | done (this change) |
| Debug info is most of a test executable | the stripped profile in [Setup answers](../examples/rust-layerfs.md#set-up-once-per-project) | done (this change) |
| Build the baseline with exactly the commands the checks run | [Test tiers](../examples/rust-layerfs.md#a-task) and [Pitfalls](../examples/rust-layerfs.md#why-it-is-shaped-this-way) | done (this change) |
| A build script that watches absolute paths reruns under another mount name: keep names fixed; the identity variables guard against slips | [When the project is LayerFS](../examples/rust-layerfs.md#when-the-project-is-layerfs) | done (#1214; cause corrected here) |
| Running every test executable reads each one from the Store once | [Test tiers](../examples/rust-layerfs.md#a-task): run one executable directly | done (this change) |
| Measure the number a decision rests on; mark estimates | [experiments](README.md) template | done (this change) |
| Moving to this shape removes Sandboxes first (`store disconnect` refuses while a daemon serves the Store) | [setup §8](../references/setup.md#8-change-the-setup-later) | done (this change) |
| Which `.git` file makes the build script rerun is unknown | a LayerFS issue once found (fingerprint log) | to do |
