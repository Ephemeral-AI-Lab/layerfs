# Build Save reuse (2026-12-21)

> Revised 2026-12-25: the once-a-day rule is replaced by [Rust, two Stores, one script](rust-two-stores.md), where one
> builder saves `main` whenever it moved. The measurements below stand.

**Question.** How often should the kept `main` build be saved, and should a
task save its own build between rounds, when a Save costs minutes and pays
off only if a later build reuses what it saved?

**Environment.** LayerFS developing itself: 23 workspace crates, 278 test
executables, the stripped `main` build with test executables kept
([Rust build shape](rust-build-shape.md)). Build output in a PostgreSQL
build Store; Sandbox on `docker` (14 CPUs, 11.7 GiB), image
`rust:1.85.1-bookworm`. The newest Save read, b4, is the main build of
LayerFS source `32045b0a` (upstream `8eab5468`). The Saves were made
2026-12-14 to 17 by a LayerFS runtime before PR 1346 (Commit speed),
and read on 2026-12-21 with `commit get --detail`, `commit diff` and the
build Store's size. Upstream `main`: 55 merges from 2026-12-14 to 21.

**Settings.** No build was run for this page, except the round test in
[Lessons](#lessons-for-the-skill): each arm is a Save that already
existed, or a model.

| Arm | Build | What changed since the Save before | Result |
| --- | --- | --- | --- |
| b3 | the `main` build | about four days of `main` | Results, row b3 |
| b4 | the `main` build | about 11 hours of `main` | Results, row b4 |
| b1265 round 2 | one task's build, saved between rounds | the task's change, every changed file touched again | Results, row b1265 round 2 |
| b1265 round 3 | the same task's build, saved again | as round 2 | Results, row b1265 round 3 |
| Task-build Saves | b1193, b1265 rounds 1–3 | the task's change | Results, last row |
| Merge model | none: the crate graph | each upstream merge alone, and each day of merges | [Estimates](#estimates) |

## Results

Measured, one sample each. Cache state: every build here started `fresh`
(a new mount of a saved build). b4 holds 5.35 GB in 6,199 files: 278 test
executables, 4.49 GB (84%), 16.2 MB each on average and about 70% code;
third-party rlib, rmeta and proc-macros 0.40 GB; workspace rlib and rmeta
0.19 GB; clippy rmeta 0.12 GB; build-script output 0.08 GB.

| Save | Rewritten | Test executable bytes rewritten | Workspace rlib, rmeta | Third-party, build scripts | Stored | Save time |
| --- | --- | --- | --- | --- | --- | --- |
| b3, `main` after about four days | not read | not read | not read | not read | 972 MB | 522 s |
| b4, `main` after about 11 hours | 4.54 GB | 96% | 60–70% | 0% | 465 MB | 659 s |
| b1265 round 2 (task) | 4.68 GB | 95% (4.43 of 4.67 GB) | 24–33% | 0–1% | 1,015 MB | not read |
| b1265 round 3 (task) | 4.68 GB | 95%: the same 224 executables, 4,357,129,248 bytes, as round 2 | 24–33% | 0% | 623 MB | not read |
| Task-build Saves together (b1193, b1265 rounds 1–3) | | | | | about 2.7 GB, never mounted by another task | |

A Save writes only changed files, so its cost is the rewritten bytes: about
95% of each Save above is test executables.

Rounds 2 and 3 of b1265 rewrote the identical 224 executables. That fits
the procedure of the time, which touched the task's whole change set again
every round: it shows what re-touching costs, not what the task's own edits
between rounds reached.

## Estimates

How often saved test executables survive a merge (estimated with the merge
model; for b3 → b4 it gives the measured 96%):

| Share of saved test executables a build after the merge must rewrite | Merges, of 55 |
| --- | --- |
| none | 10 |
| under 25% | 8 |
| 25–75% | 8 |
| at least 75% | 29 |
| mean | 57% |
| a day of merges | 93–100%, about 97% (53% on a day with one merge) |

Keeping the test executables with a daily Save (estimated). They are about
95% of a `main`-build Save's bytes, and measured Saves took 522–659 s: if
Save time followed the bytes, they would cost about 8–10 minutes of Save a
day, but these two Saves do not show that (b3 stored 972 MB in 522 s, b4
465 MB in 659 s). A task's first build on a 1–4-day-old `main` build took
360 s and 598 s with them (measured, one each), against 466 s or more
without them (466 s is arm A of [Rust build shape](rust-build-shape.md),
with no change). Whether they pay off on a day-old build is not shown. The
owner kept them (2026-12-21); one measurement settles it: the first task
build on a day-old `main` build, with and without the test executables.

## Decision

The measured basis is the one b3 → b4 transition and the task-build Saves;
the rest is the merge model.

1. **Save the `main` build after `main` moves, at most once a day** on a
   busy project, not after every merge. Most merges reach a low crate: 29
   of 55, over half, would each rewrite at least 75% of the test
   executables, and a day of merges about 97% (estimated); the measured
   11-hour `main` move rewrote 96%. A Save after every merge would repeat
   most of that work many times a day. A project whose `main` moves less
   than daily saves after each move.
2. **A task never saves its build, not even between rounds.** It keeps
   `<build>-target` mounted from its first round to its last and unmounts
   it `--discard` once at the end; rustc's `incremental/` then carries
   between rounds. No other task mounted a task-build Save.
3. **The jobs rule is unchanged:** `CARGO_BUILD_JOBS` from free memory,
   each rustc job taking 0.5–1.2 GB (for LayerFS on its `docker` machine:
   6, or 8 when nothing else builds). A fixed 12 jobs is not verified.
4. **The shape stays:** two Stores; one stripped `main` build with its test
   executables kept. The lever on Save cost is fewer test binaries, since
   each one carries its own copy of the shared dependency code: a note, not
   a rule, until it is measured.
5. **Builds stay on the LayerFS mount.** Copying the build target to the
   Sandbox's own disk is rejected. The mount's extra cost, about 110 s
   per low-crate rebuild (378 s on the mount against 269 s on the
   Sandbox's disk, measured, one sample each, 2026-12-16), is to be
   removed in LayerFS's read path (more reads in flight, read-ahead), not
   by leaving the mount.

When the alternatives win: saving after every merge only when merges are
rare and touch top crates only; saving the build without test executables
only if the measurement above shows the first task build on a day-old
build costs little more without them.

## Reflection

| Estimate | Measured | Why it was off |
| --- | --- | --- |
| Each new `main` stores about 136 MB, 0.1–0.3 GB per `main` move ([Rust build shape](rust-build-shape.md)) | 465 MB after 11 hours of `main`, 972 MB after four days | 136 MB was a one-crate change in a top crate; a `main` move reaches low crates, and a low crate relinks nearly every test executable |
| Saving after every merge keeps task builds warm | the mean merge rewrites 57% of the saved test executables (estimated) | over half the merges (29 of 55) would each rewrite at least 75% of them, so per-merge Saves repeat most of the work; how Save time follows bytes is not shown (b3 972 MB in 522 s, b4 465 MB in 659 s) |
| Saving a task's build between rounds makes its next round warm | rounds 2 and 3 each rewrote the same 224 executables; no other task mounted them | every round touched the task's whole change set again, so the same crates rebuilt each round, Save or not; a kept mount gives the same reuse with no Save (Store reads and `incremental/`), not fewer rebuilds |

Limits of the method: the merge numbers come from a model checked against
one measured transition; the Save times are from before PR 1346; the
first-build times are two task builds on a 1–4-day-old build;
keeping against removing the test executables on a day-old build was not
measured.

## Lessons for the skill

| Lesson | Skill change | Status |
| --- | --- | --- |
| A `main` move relinks almost every test executable, so a Save's cost is per Save: save the `main` build at most once a day | (replaced 2026-12-25) [SKILL.md Defaults](../SKILL.md#defaults) and [The main build](../examples/rust-layerfs.md#the-builder): the daily cadence and the measured per-Save numbers | done (this PR) |
| A task's build Save is never reused | [A task's build](../examples/rust-layerfs.md#a-task) and [Save or discard](../examples/rust-layerfs.md#a-task): keep the target mounted through the rounds and discard it once; the task-owned build Branch removed | done (this PR) |
| Kept output across rounds needs a wider freshness step | [A task's build](../examples/rust-layerfs.md#a-task): touch what differs from `<built>` or any earlier round's source; `<built>` read from the mounted Commit | done (this PR) |
| An end-to-end run of five rounds over b4 with the blocks as they were at 12cd388d (round state then in `$HOME/<task>/`; 2026-12-21, one sample each) found no stale output: no edit 5 s; a one-line `layerfs-cli` change 87 s; its revert by `file edit` 8.8 s (recompiled: the revert has a new time, so the diff from `<built>` lists it); no edit 88 s; the change again 93 s. Rerun of the current blocks at 12b39a24 (2026-12-21, same setup, Docker 57 GB free): first round under 1 s with marker, `built` and empty `rounds`; no-edit round 5.7 s (nothing compiled); one comment in `layerfs-cli` 71 s (that crate only); a round on a target with another task's marker stopped with 97 before mounting the source; the done block on a mismatched marker left the mount and files; on the matching marker it removed them and discarded the mount. | [A task's build](../examples/rust-layerfs.md#a-task): the earlier-round diffs are for a merge that restores bytes and time, not for `file` reverts; every changed file rebuilds each round, the accepted cost; build env and `<jobs>` placeholders; the done block cleans `$HOME` | done (this PR) |
| The earlier-round diffs' own case (a merge restoring `<built>`'s bytes and time) was not reproduced | a test that takes newer `main` between rounds | to do |
| Each test executable carries its own copy of the shared dependency code | fewer test binaries in LayerFS, then measure the Save again | to do (layerfs-project#415) |
