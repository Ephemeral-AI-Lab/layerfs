# Quarry v4 lessons, fixes and open points

> **Status:** Research; informative and not a product contract. A dated
> record of one run (2026-12-12) and of the changes it caused.

## What worked

- **A frozen harness before the work.** The spec, the corpus, its oracle
  (Python's sqlite3 3.40.1, which never runs Strata) and the acceptance
  checks were frozen and hashed at setup-2. Workers could not move the
  goal, and the terminal pass could prove it had not moved.
- **Workers published to `main` themselves.** The parser's first publish
  (all new syntax) landed 12 minutes after the workers started, so every
  other worker built on real syntax nodes.
- **A warm build Branch per worker,** forked from a warm build of v3's
  `main` and mounted under fixed names, kept cargo incremental all run.
- **Every Branch kept.** Unfinished work (the planner's and schema's last
  drafts, the sorter's abandoned `WITHOUT ROWID` start) is still there to
  read or resume, and the record cost almost nothing to keep
  ([Storage](storage.md)).
- **Runtime swaps did not lose work.** Two swaps closed every mount;
  workers had committed and mounted again.
- **The terminal pass ran on a fresh fork** of the final `main`, with every
  source file touched first, so no stale build output could count.

## What to do differently

The lead's seven lessons, each now in the skill
([multi-agent.md](../../../skills/develop-in-layerfs/examples/multi-agent.md)):

1. **Split hot shared files at setup,** one module per feature. Conflicts
   came from every worker adding a line at the same place: the end of a
   `mod` list or an enum.
2. **Keep piece gates short** (format, lint, the changed crates' tests, the
   piece's own checks) and let the lead run the full suites on `main` after
   each publish. Gates of 5 to 12 minutes caused most lost races.
3. **Publish within about 45 minutes, then at least hourly;** after two
   lost races in a row, ask the lead for a publish turn.
4. **`file grep` the current owner's Branch before moving work.** Three of
   six moves collided with code already written.
5. **Never commit a mount you touched, and regenerate frozen files in a
   copy.** Since layerfs-project#387 a Commit saves time-only changes. The
   lead's setup-2 Commit carried new times on about 20 crate files it had
   touched to force a build, and the corpus helper's first Commit carried
   new times on 31 v3 corpus files that its generator had rewritten byte
   for byte.
6. **Use the freshness step on any build output you did not build
   yourself** (see the pilot below).
7. **Fix tests that are flaky under load before the end.** A single-run
   terminal pass cannot absorb a flaky failure; the wal worker's last task
   was two such tests, and one hid a real bug.

Two more from the analysis for this record:

- **Count races by `-pub` Branches, not refused publishes.** 6 publishes
  were refused, but 77 `-pub` Branches served 28 worker publishes: most
  lost races ended before the publish call.
- **Defensive unmounts inflate refusal counts.** 90 of the 279 refusals
  were two workers' scripts unmounting before every mount. They are
  harmless, but they hide real refusals in the totals.

## LayerFS changes made from the run's reports

The lead sent each LayerFS or skill problem to the parent session as it
was found (LEDGER). These changes merged on GitHub `main` the same day
(PRs #1172 and #1173) and shipped to the run in runtime swap 4 (build
`b78d084b97`):

| Report | Change | Commit |
| --- | --- | --- |
| `commit list` on a fresh fork of a task Branch showed the parent Branch's Commits | a real bug: a fork of a task Branch now lists only its own Commits | `c14b4956f5` |
| `file write --unchanged-since ""` (an empty guard, from a paged `branch list` read) seemed to go through | an empty Commit id is refused before any route. The call log showed no such call reaching LayerFS, so the report could not be reproduced: defence in depth | `9a827014d1` |
| the `commit list` table showed a `MESSAGE TRUNCATED` column | a cut message now ends in an ellipsis | `c31f03cb75` |

Swap 3 (about 20:00 to 20:10) had already brought fixes from Quarry v3's
reports: file writes landing while another Branch publishes,
`file glob` rows, `commit get` roots, publication messages, `file read
--limit` past 2,000 lines and `file grep -i`/`-n`.

## Skill changes from the run

In the [`develop-in-layerfs` skill](../../../skills/develop-in-layerfs/SKILL.md),
PRs #1172 to #1174, then `main` commits `02fb3d035b`, `dbee21b5fd` and
`7bdf6b8a7e`:

- **A new delivery flow**
  ([deliver.md](../../../skills/develop-in-layerfs/references/deliver.md#deliver-to-main)):
  take `main` into the task, gate the task, merge it onto `main` into a
  `-pub` Branch with the measured counts, and publish at once. The `-pub`
  tree differs from the gated tree only in `mtime` rows. It replaced
  gating the `-pub` Branch, which lost races during 5- to 12-minute gates.
- The merge must be the `-pub` Branch's last Commit, because `main` shows
  that Commit's message.
- `branch get` for one Branch head (a paged `branch list` read once gave an
  empty head).
- Patch hunks for `file apply` need exact line numbers.
- Bound a long gate with `timeout` inside `workspace exec`.
- Multi-agent guidance: split hot files at setup; edits far apart in one
  file merge cleanly, edits at the same place conflict; short piece gates;
  publish early and hourly; publish turns; `file grep` before moving work;
  never rebuild a conflicted file with `git merge-file --union`.
- The freshness step for any reused build output
  ([work.md › Freshness](../../../skills/develop-in-layerfs/references/work.md#freshness)).
- An optional recipe,
  [Share main's build](../../../skills/develop-in-layerfs/examples/rust-layerfs.md#share-mains-build).

## Not LayerFS bugs

- **A clean merge broke the build once.** The sorter removed a `HashMap`
  import from `strata-vm/src/node.rs`; the planner, on its own Branch, added
  new uses of `HashMap` elsewhere in the file. The three-way merge
  (`12872492`) correctly took `main`'s edit to the `use` line, and the
  planner's code no longer compiled. It is a semantic conflict, which no
  textual merge can see: gate after every merge.
- **Merges stamp the files they change with the merge's wall-clock time,**
  on purpose (layerfs-project#387), so an incremental build on the merged
  Branch always sees what the merge changed. The cost is that two merges
  of the same sides differ in times (`commit diff` lists such paths as
  `mtime`), and that build output made elsewhere needs the freshness step.
- **Swaps close every Sandbox and mount** by design, so runtime upgrades
  stay simple. Agents are expected to survive them.

## Shared-build pilot

The owner asked mid-run whether pieces could share one build of `main`
instead of each rebuilding after taking `main`. The lead measured it at
21:29 to 21:42 on copies of `v4-planner`, whose task changed 8 files in
`strata`, `strata-planner` and `strata-vm` (lab files `logs/pilot-old.txt`,
`pilot-new.txt`, `pilot-new2.txt`; LEDGER 21:29 to 21:42).

| Way | Crates compiled | Debug build | Release build |
| --- | ---: | ---: | ---: |
| Old: take `main` into the task, the task's own build | 12 | 89 s | 16 s |
| Shared build of `main`, task merged onto `main`, no freshness step | 5 | 53 s | 0 s, **stale** |
| Shared build and the freshness step | 5 | 51 s | 22 s |
| Clean build of the same tree | all | 67 s (tests: build and run) | 17 s |

- **Why fewer crates.** Taking `main` into the task stamps every file
  `main` changed, so the task's build recompiles all of them. Merging the
  task onto `main` keeps `main`'s times, so over a build of `main` only the
  task's own changes recompile.
- **Why the stale build.** The test merge stamped the task's files at
  21:30:02; the shared release build ran at 21:31:46, so its output was
  newer than the task's files and cargo compiled nothing. The freshness
  step (touch every path `commit diff` lists between the built Commit and
  the task) fixes it.
- **Correctness.** The shared build with the freshness step and a clean
  build of the same tree agreed exactly: 2,410 tests passed and 0 failed
  in both, the corpus count was 3,986 of 3,994 in both, the per-test
  results were identical, and the release binaries had the same sha256.
- **Outcome.** The gain is modest on a 12-crate workspace whose only
  dependency is `libc`. The recipe went into the skill as optional and was
  not widened in this run. `v4-b-main` and the `v4-lead-exp-*` and
  `v4-b-lead-exp-*` Branches are kept.

## Strata: known differences left

None is tested by the corpus or the checks (lead's report):

- `WITHOUT ROWID` `DELETE`/`UPDATE` full scans do not use a smaller covering
  index, so page layout differs from SQLite's; so does layout after
  `ROLLBACK TO`.
- 3 `UPDATE` cases write a different number of WAL frames.
- An empty-pattern `replace()` affinity quirk.
- Plan shapes: the right part of `ORDER BY`, view push-down, `MULTI-INDEX
  OR`, `IN (SELECT)` as `SEARCH`.
- `recursive_triggers` only stores the flag; `pragma_xxx` table-valued
  functions are missing.

## What was not measured

- **Agent time outside calls.** About 15 of the 22.6 agent-hours were the
  agents' own turns; neither the call log nor the lab files time them, and
  token use was not recorded here.
- **The split of `exec` time** into build, test and acceptance: the call
  log redacts command arguments.
- **Store size during the run.** Only the end state was measured; v3's end
  (739 MB) comes from v3's report.
- **Sandbox-side bytes** (Workspace overlays, `$HOME`): only the docker
  machine's free disk, every 10 minutes.
- **Lost publish races** are not calls; the `-pub` Branch count stands in
  for them.
- **Hold durations** come from the LEDGER's minute stamps.
- **Two Commits** that merge parents name could not be listed; the totals
  still match the Store's within a few MB.
- **Quarry v2** latencies other than the `branch merge` median: its logs
  were not read for this record.
