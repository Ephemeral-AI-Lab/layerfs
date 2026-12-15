# Quarry v4 workflow: setup, coordination, completion

> **Status:** Research; informative and not a product contract. A dated
> record of one run (2026-12-12).

How eleven agents shared one Store for three hours. Sources are the lab
files `SPEC.md`, `LEDGER.md` and `workers/*/` (see
[Sources and method](README.md#sources-and-method)); counts marked
"trace" come from the call trace, computed for this record. Times are UTC.

## The team

The lead wrote the spec, the corpus harness and the acceptance checks,
briefed workers, ran checks and wrote no feature code (SPEC-v4 §6.2). Each
worker owned a feature, not a crate, so several workers changed the same
crates at once.

| Agent | Feature | Checks owned | Calls (trace) | Refused | `exec` hours | Commits | `-pub` Branches | Publishes |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| lead | spec, corpus harness, `accept4.py`, checks | terminal pass | 558 | 9 | 0.62 | 26 | — | 2 |
| parser | new syntax first; later `WITHOUT ROWID`, pragmas | parser records | 822 | 15 | 0.73 | 106 | 7 | 7 |
| wal | WAL, crash safety; later `ATTACH` breadth | A05, A06, A07 | 1,015 | 71 | 0.60 | 234 | 6 | 4 |
| trigger | triggers, foreign keys, `RETURNING` | A08 | 719 | 13 | 0.50 | 117 | 9 | 2 |
| window | window functions, recursive CTEs; later a differential fuzzer | A11 | 893 | 16 | 0.66 | 106 | 3 | 2 |
| json | JSON1, the function grid, `STRICT` | A09, A10 | 570 | 6 | 0.50 | 76 | 9 | 1 |
| schema | `ALTER`, `VACUUM`, generated columns; later `REINDEX`, page allocation | A15 | 1,068 | 19 | 0.94 | 131 | 11 | 5 |
| planner | `ANALYZE`, cost model, `EXPLAIN QUERY PLAN` | A02, A12, A13 | 1,004 | 22 | 0.97 | 157 | 10 | 2 |
| sorter | external merge sorter, bounded page cache | A14 | 720 | 91 | 1.27 | 108 | 15 | 2 |
| shell | shell, `prepare`/`bind`, first `ATTACH` | A03, A04, A16 | 620 | 17 | 0.55 | 100 | 7 | 3 |
| corpus | corpus from 2,031 to 4,000 records | — | 174 | 0 | 0.01 | 29 | 0 | 0 |

Commits are new Commits by that caller in the Store (`commit list
--detail`); publishes are successful `branch publish` calls (trace). The
lead's 558 calls include 152 that the 21:59:10 home-log snapshot does not
hold (the terminal pass, report reads and cleanup); its report counts 406.

## Setup (19:08 to 19:54)

1. **Environment.** The CLI was LayerFS build `2f64a73aa7` once the parent
   session's runtime swap finished at 19:15. The `docker` machine had 14
   CPUs, 11.7 GiB of memory and 84.4 GiB free disk; the host had 248.5 GB
   free (LEDGER).
2. **Sandbox `qv4`** (19:16): image `qv3-rust:1.85.1` (Rust 1.85.1 with
   clippy and rustfmt, Debian's sqlite3 3.40.1, Python with SQLite
   3.40.1), room for 32 Workspaces. `$HOME` is shared by every Workspace,
   so each worker kept its files under `$HOME/v4-<name>/`.
3. **Branches.** `v4-setup` was forked from v3's final `main` (`32f7967f`).
   The build Branch `v4-b-lead` in `qv3/strata-target` was forked from
   v3's `b-lead`, so the first build of v4 was warm: 5.6 s debug, 9.5 s
   release. A baseline on it passed v3's corpus (2,031/2,031) and v3's
   checks A01 to A12.
4. **First publish** (19:21:14, `main` = `324a03ab`): `docs/SPEC-v4.md`
   with the mapping of v2's checks onto v3's, and an `AGENTS.md` record.
5. **Briefs.** One template (`workers/BRIEF-TEMPLATE.md`) and a generator
   (`workers/pieces.py`) wrote nine briefs that differ only in the name and
   the piece. Each brief says which skill pages to read, gives the caller,
   the Branch and mount names, the run rules and what the final report
   must contain. Nine workers started in parallel at 19:24; the corpus
   helper at about 19:27.
6. **Frozen harness, published as setup-2** (19:53:54, `main` =
   `32bb891b`). The lead wrote `accept/accept4.py` (v2's numbering, A01 to
   A16, each under 100 s) and checked it against sqlite3 posing as Strata,
   twice: once plainly and once under `PRAGMA reverse_unordered_selects`.
   The second run found two checks whose answers depended on scan order
   (A02 and A11) and they were fixed before freezing. The corpus helper's
   4,000 records were merged; the lead dropped 6 records that required
   SQLite's exact page layout, leaving 3,994. `accept/FROZEN.sha256` lists
   89 frozen files, and a host copy was kept outside the project. `main`
   moved three times during the freeze, as workers published; the lead
   merged each time.

### Names

| What | Name | Why |
| --- | --- | --- |
| Caller | `<lead>_agent_<name>` | every call and Commit says which agent made it |
| Task Branch | `v4-<name>` in `qv3/strata` | one per worker, kept as the record |
| Plumbing | `v4-<name>-pub-N`, `-g-N`, `-check-N` | a refused publish never reuses a name |
| Build Branch | `v4-b-<name>` in `qv3/strata-target` | one warm cargo `target/` per worker |
| Mounts | `v4-b-<name>-src`, `v4-b-<name>-target` | fixed names keep cargo warm (below) |

A Workspace's path follows its name alone, `/layerfs/workspaces/<name>` in
every Sandbox. Cargo records absolute paths, so the same mount names land
on the same paths and the build stays incremental; a new name rebuilds
everything ([work.md › Build](../../../skills/develop-in-layerfs/references/work.md#build)).

### The publish gate

SPEC-v4 §6.1 fixed the gate every publish had to pass: build, `fmt`,
`clippy -D warnings`, the tests of the touched crates, the release corpus
run (passed count at least the newest publish message's), v3's 12 checks
and the worker's own v4 checks, with the counts in the merge message.

## Coordination (19:24 to 21:57)

### A worker's loop

1. Edit the task Branch with `file edit`, `file write` and `file apply`
   (each call is one Commit).
2. Mount the task Branch and the build Branch under the fixed names, run
   cargo with `workspace exec`, commit the target if the next step starts
   from it, unmount.
3. Take newer `main` often; resolve conflicts; gate; deliver to `main`.

At most nine `workspace exec` calls ran at once (20:42:52) and 2.5 on
average over the run (trace). The briefs capped cargo at 4 jobs and 4 test
threads. Memory in the docker machine peaked at 4.3 GiB in the 10-minute
samples of `monitor.sh` (`logs/monitor.log`), and no command exited 137
(out of memory) (trace).

### Publishing to `main`, and races

Every worker published to `main` itself. There were 36 `branch publish`
calls: 30 landed and 6 were refused because `main` had moved since the
head they named (trace code `HeadMoved`; the home log calls it
`Conflict`). The refused calls undercount the races. A worker who re-read
`main` before publishing and saw it had moved went back without calling
publish. The `-pub` Branch numbers show the real count: **77 `-pub`
Branches for 28 worker publishes** (`branch list`). The sorter reached
`-pub-15` for 2 publishes, the planner lost four races in a row with a
12-minute gate, and json and trigger were each overtaken five times
(worker reports).

The cause was arithmetic. `main` moved on average every 5.4 minutes (30
publishes between 19:21 and 21:57), while a full gate took 5 to 12
minutes. The old delivery flow merged `main` into a `-pub` Branch and
gated that Branch, so any publish during the gate made it stale.

At 21:03 the parent session gave a new flow, now the skill's
[Deliver to main](../../../skills/develop-in-layerfs/references/deliver.md#deliver-to-main):
take `main` into the task Branch, gate the task, take `main` again if it
moved (only the new work recompiles), then merge the task onto `main` into
a new `-pub` Branch with the measured counts and publish at once. The
`-pub` tree differs from the gated tree only in file times, so `commit
diff <task>-pub --from <task>` shows only `mtime` rows. The shell worker
used it at 21:21 and saw 69 `mtime` rows and nothing else.

### Publish turns and holds

| When | Hold | Why |
| --- | --- | --- |
| 21:02 to 21:07 | everyone but the planner | the planner had lost four races; it could re-check with a short gate after a clean merge. Its publish landed at 21:07:27 |
| 21:07 to 21:13 | everyone | the parent held runtime swap 4 until the planner landed, then swapped |
| 21:24 to 21:28 | everyone but the sorter | the sorter was overtaken twice; its publish landed at 21:27:56 |
| 21:37 to 21:53 | a queue: parser, schema, planner | the parser's fix for A04 first; publishes at 21:40:31, 21:43:51, 21:52:56 |

Between 21:01:25 and 21:18:00 only the planner published (trace); the
lead's report puts the swap-4 hold at about 20 minutes.

### Runtime swaps

The parent session swapped the LayerFS runtime twice during the run (swap
3 at about 20:00 to 20:10, swap 4 at 21:13 to build `b78d084b97`). A swap
restarts the docker machine: every Sandbox and mount closes, running
commands die and the Sandbox comes back with an empty `$HOME`. That is by
design, so upgrades stay simple. Agents survive it by committing often and
mounting fresh afterwards (`mkdir -p $HOME/v4-<name>`, `cargo fetch`, run
again), as SPEC-v4 §1 told them.

What it cost: the sorter lost one uncommitted build target, the shell's
acceptance run died with exit 125, the window worker's gate died, and some
later calls on closed mounts were refused (trace codes `NotMounted`,
`NoSuchSandbox`, `Unknown`). No committed work was lost.

### Watching for stalls

Quarry v3 had a worker whose turn stalled for 50 minutes with no call and
another that idled 21 minutes on a watcher that never fired. Before v4 the
skill gained
[Watch the pieces](../../../skills/develop-in-layerfs/examples/multi-agent.md#watch-the-pieces):
read each piece's last call from the home log. The lead also ran
`monitor.sh` every 10 minutes (machine memory and disk, host free space,
`main`'s head, the number of `v4-` Branches, mounted Workspaces, Sandbox
health) with an exit on any threshold.

No v4 worker stalled. The longest gap between one agent's calls was 17.7
minutes (wal, idle between its second and third briefs) and the next 15.8
minutes (window, across swap 3) (trace). The one quiet worker was the
planner, which had published nothing after about 1.5 hours; in the 20:40s
the lead asked it for its status and an early publish.

### Ownership moves and collisions

The lead's interim checks showed which corpus records still failed and
who should fix them. Six pieces of work changed owner (LEDGER):

| Work | From | To | What collided |
| --- | --- | --- | --- |
| `ATTACH`, the temp database, `database_list` | shell | wal | the shell had already written and published it; wal dropped its own design (126 of 132 records) and built on `main`'s |
| `WITHOUT ROWID` storage | sorter | parser | the sorter's unfinished, never-compiled work stays on Branch `v4-sorter-wr` |
| pragma breadth, `strata-types` tests | (unowned) | parser | — |
| `REINDEX`, b-tree page allocation | (unowned) | schema | — |
| engine-wide differential fuzzing | (unowned) | window | — |
| `EXPLAIN QUERY PLAN` tree in the shell | planner | shell | the planner had drawn its own tree; the shell replaced it |

Three of the moves collided with code the old owner had already written.
The skill now says to `file grep` the current owner's Branch before moving
work.

### Conflicts on hot shared files

Of 220 `branch merge` calls, 183 merged and 37 were refused `Conflict`
(trace). The conflicts concentrated on a few files: the facade `lib.rs`,
`strata-vm`'s `cx.rs`, `node.rs` and `ddl.rs`, `strata-types`'s `plan.rs`
and `schema.rs`, and `strata-planner`'s `build.rs`. Every worker added its
`mod` line at the end of one list or its variant at the end of one enum.
LayerFS merges edits far apart in one file cleanly; edits at the same
place conflict (checked after the run, skill commit `02fb3d035b`). Split
such files into one module per feature at setup.

Workers resolved conflicts the skill's way: copy `main`'s version of the
file (`file cp --from main --overwrite`, guarded by `--unchanged-since`),
merge, and apply their own edits again. One worker rebuilt patches with
`git merge-file --union`, which put lines inside the wrong struct; one
clean merge broke the build because one side removed a `HashMap` import
that the other side's new code used (see [Lessons](lessons.md)).

### The lead's interim checks

The lead checked `main` on fresh forks while the workers ran:

| Time | Fork of `main` | Finding |
| --- | --- | --- |
| 20:20 | `32ddef94` | per-file shortfalls; `ATTACH` and `WITHOUT ROWID` moved |
| 21:1x | `32eac39f` | corpus 3,863/3,994; each of the 131 failures had an owner |
| 21:32 | `32b56ece` | corpus 3,961; v4 checks 14 of 16 passing |
| 21:59 | `3243edba` | rehearsal of the terminal pass, all green |

The corpus count on `main` rose with each publish (counts from the
publisher's gate, LEDGER and worker reports):

| Time | Publish | Corpus passing |
| --- | --- | ---: |
| 19:53 | setup-2 (the corpus grows to 3,994) | 2,975 |
| 20:18 | wal | 3,271 |
| 20:25 | window | 3,465 |
| 20:43 | schema | 3,674 |
| 20:52 | json | 3,863 |
| 21:07 | planner | 3,919 |
| 21:18 | parser (`WITHOUT ROWID`) | 3,961 |
| 21:30 | wal | 3,968 |
| 21:47 | parser | 3,970 |
| 21:52 | planner | **3,994** |

### Messages

Workers could not message the lead mid-run; each gave its report as its
final message, and the lead saved it beside the brief. The lead sent
workers steers and second briefs, and sent the parent session every
LayerFS or skill problem as it was found. The parent answered with fixes
that shipped in the next runtime swap (see [Lessons](lessons.md)).

## Completion (21:53 to 22:11)

1. **Scope freeze** (21:53). The planner's publish brought the corpus to
   3,994/3,994. The lead stopped the planner and the schema worker; their
   unfinished, ungated work stays on `v4-planner` (`1204a786`) and
   `v4-schema` (`12a046cb`). One task remained: two tests that failed once
   under load. The wal worker fixed both (one was a real bug: a checkpoint
   on close gave up silently when a lock was busy) and published at
   21:57:02; that is the final `main`, `32cff680`.
2. **Terminal pass** (21:59:10 to 22:04:21) on `v4-final-verify-1`, a fresh
   fork of `32cff680`, after touching every source file so that no stale
   build output counted. Results are in the [README](README.md#results).
3. **Cleanup.** No Workspace of the lead or any worker was left mounted;
   Sandbox `qv4` and the pilot Sandbox `qv4-exp` were removed; the monitor
   stopped; host disk was above its threshold. Store `qv3` and every Branch
   stay as the record: no Branch removed, no `store compact`, no `--force`
   anywhere.

## Timeline

| UTC | Event |
| --- | --- |
| 19:08 | lead starts; first call 19:13:40 |
| 19:16 | Sandbox `qv4`, `v4-setup`, `v4-b-lead` |
| 19:21:14 | setup-1 on `main` (`324a03ab`) |
| 19:24 | nine workers start; corpus helper at about 19:27 |
| 19:35:57 | first worker publish (parser: all new syntax) |
| 19:46 | corpus helper done: 4,000 records |
| 19:53:54 | setup-2 on `main` (`32bb891b`): frozen harness and corpus |
| 20:00 to 20:10 | runtime swap 3 |
| 20:20 | interim check 1; `ATTACH` moves to wal |
| 21:02 | planner's publish turn; other publishes held |
| 21:03 | new delivery flow from the parent |
| 21:07:27 | planner lands; 21:13 runtime swap 4 (`b78d084b97`); publishes reopen |
| 21:29 to 21:42 | shared-build pilot ([Lessons](lessons.md#shared-build-pilot)) |
| 21:52:56 | corpus 3,994/3,994 on `main`; scope frozen |
| 21:57:02 | wal de-flake: final `main` `32cff680` |
| 21:59:10 to 22:04:21 | terminal pass, green |
| 22:11:19 | last call (cleanup) |
