# Test speed-ups: make a fix cost a fix

> **Status:** Current general guide.

How to keep checking a change proportional to the change. It adds no new rule
and waives none: the 120 s ceiling, one attempt per operation and
[checks and completion](../../engine/AGENTS.md#checks-and-completion) still
apply, and the covering checks still run once at final identity.

## 1. Three tiers

(owner, 2026-12-28)

| Tier | What runs | When | Holds a merge |
| --- | --- | --- | --- |
| **quick** | the tests of the parts you changed, each under 0.5 s, and about 30 basic checks of the whole product | after each edit | yes |
| **default** | every test but the load tests, mounts too | once, on the final version | yes |
| **load** | tests that need heavy load or a fast machine: many callers at once, limits on time and memory; and long measurements that check nothing | before a release, or when asked | no |

One command builds and runs a tier, and says at the end what it did not run:

```bash
python3 tools/run_tests.py quick            # --show: only say what it would take
python3 tools/run_tests.py default
sudo python3 tools/run_tests.py default --mount   # the tests that mount FUSE: Linux, a container of its own
python3 tools/run_tests.py load             # and with --mount, as default
```

**With Docker, on Linux or a Mac, let one command set all of it up.** It starts the container and the
PostgreSQL that the tests need, runs both halves, and removes them. Do not build a
container by hand: a wrong one fails dozens of tests that have nothing wrong
(68 on 2026-12-28).

```bash
python3 tools/test_container.py default     # both halves; or quick, or load
```

The first run builds the selected programs. Later runs reuse compatible builds.
In a combined run the ordinary user builds and lists both groups once. The
mount phase reads the selected mount cases from a plan in the fresh container.
A standalone `--mount` still builds and discovers its own selection. Each phase
gets fresh PostgreSQL database names, one per test worker. With `--jobs 2` the
two phases create four databases in total. The server is disposable.
The Python tools suite uses one ordinary worker alongside Rust cases and
finishes before the exclusive checks. Its duration is included in execution
time. The separate TSVs count Rust cases only.

To inspect the cost of a run, choose a **new** report directory outside the source
tree. Pin the same turn, inputs and worker count for comparisons.

For a warm comparison, build each revision first. Keep the same Docker host,
storage, image, source base, turn and CPU pair. Pass `--benchmark-cpus 0,1`
instead of `--jobs 2` below to pin the two workers and PostgreSQL to the same
two logical CPUs. Choose two IDs available to the Docker Engine. This optional
profile limits the runner to 3 GiB and PostgreSQL to 1 GiB with swap disabled.
It records the pair in `run.json`. Other processes may still use the same CPUs.
The profile defaults to one compiler unless `CARGO_BUILD_JOBS` is set.

```bash
LAYERFS_TEST_TURN=1 python3 tools/test_container.py default --jobs 2 --record-dir ../run-a
python3 tools/testing/profile_tests.py ../run-a/ordinary.tsv --top 100
python3 tools/testing/profile_tests.py ../run-a/mount.tsv ../run-b/mount.tsv
```

Use the comparison command after collecting a second run in `../run-b`.
Check `run.json` for the turn, elapsed seconds and both exit codes. A test failure
returns 1, incomplete coverage returns 2 and failures take precedence. The TSVs
also include failed and skipped tests. Compare successful runs with identical IDs
and inspect skipped cases in the logs. The profiler reports changed IDs and exits
1 when the sets differ. Durations sum across workers, so use elapsed time for the
whole run. The checked-in `tools/test_seconds.tsv` only inventories slow cases.

The load tier runs the PostgreSQL phase attribution measurement (C01, C13,
C14 and C16) including its 10,000-file workload. Default keeps the first-open
check and the separate SQL round-trip contract tests.

Default runs 2,048 back-to-back SQLite reservations with a checkpoint every
64 writes. Load keeps the 100,000-write probe. Both use the same 8 MiB seed
and check for write and checkpoint failures. The 20,000-file tree and the
4,100 and 7,200 rewrite cases keep their sizes. Every turn checks 400 rewrites over
20,000 files on both backends and both larger rewrite counts across the two
8,000-file backends. Turns 2, 3 and 4 also run the SQLite 20,000-file
differential matrix at 4,100, 7,200 and 400 rewrites respectively.

The PostgreSQL multi-wave test uses two rounds and the Linux hardlink
removal test uses 750 packages with 32 removers. The SQLite restart model
keeps 11 trials spanning all eight marker kinds and both temporary-record
refusals. For changes to these paths, the person merging runs each affected
test by name with `LAYERFS_TEST_TURN=all` for the original three rounds,
1,750 packages and 32 trials. Load still exercises 3,500 packages.

The default PostgreSQL history probe checks 72 files after 18 versions.
For scaling changes the person merging runs the five ignored
`history_scaling::stage_` tests individually in numerical order in the same
scratch database, from 50 versions through the 800-version comparison.
The module comment gives the exact commands. The default probe uses a
different schema and cannot prepare the staged run.

For PostgreSQL raced commits, default checks entry, refusal, fallback and
completion for backend kills, connection drops, lost allocator replies,
schema swaps and third-writer interference. Load keeps the original message
sweeps and their turn selection.
Run Load for changes to these paths. Writer reopen keeps its existing sweep.
For ordinary Commit faults the default cuts include reply edges, final
command completion and the ends of base-file read batches. The history
connection-cut test exercises all five operations, sampling the first and
last two offsets and the first data, command and ready replies where present.
One operation sweeps its clean trace on each turn, in order from Layer fork
to Commit fork, publish, merge and merge into. A later call can be shorter,
so the test reports how many selected cuts actually fired.

Sampling can miss a fault specific to an intermediate reply. Before merging
changes to these paths and before a release, the person merging or preparing
the release runs the affected `commit_fault` and `sent_ahead` tests by name
with `LAYERFS_TEST_TURN=all` for the full step and history sweeps. To exercise
every raw Commit message, set `LAYERFS_SWEEP_ALL=1` across all five numbered
turns. Keep the 120-second limit per case and record any incomplete sweep.

Default runs a complete 120-step change-walk history with seed 352 and
one 250-operation PostgreSQL/SQLite parity script. Load checks all three
histories and all four parity scripts. SQLite placement uses 257 mixed children
in default, crossing eight 32-row windows with a partial tail, and 1,000 in
Load. PostgreSQL keeps all 1,000. Four SQLite readers run beside 4,096 writes
in default and 30,000 in Load.

**How quick knows what you changed.** It asks git which files differ from where
the tree left `origin/main`; inside LayerFS that is the last sync from upstream.

| Changed file | What runs |
| --- | --- |
| in a part, for example `control/crates/layerfs-store/src/` | all quick tests of that part |
| a test file, or a helper that several programs load | the programs made of it, in any part |
| a document or a data file that a test reads | the programs that name it |
| any other document | nothing |
| in `tools/` | the tests of the tools |
| `Cargo.toml`, `Cargo.lock`, or a file it cannot place | all quick tests |

It does not run the parts that *use* what you changed: for the lowest parts that is
nearly every test. Nor does it run a slow test you just wrote or changed: run that one
by name. The default tier takes both, before the merge.

**What makes a load test.** It fails when the machine is busy or slow, and what it
checks is only speed, memory or how many are served at once. A clear refusal, a full
listing or a caller that is served in the end is a right answer, not speed. It carries
`#[ignore = "load: tools/run_tests.py load"]`, so no other run takes it. **A test
that would notice lost, changed or wrong data is never a load test,** however heavy
it is. Neither is a flaky test: it gets [one fix, then it goes](#what-holds-a-merge).

**Long tests take turns** (owner, 2026-12-26). In a default run a fault sweep breaks
a fifth of its steps, a size or chain test takes a fifth of its cases, and a family
of tests that repeat one check runs a fifth of them; five turns take every case.
`LAYERFS_TEST_TURN` names the turn, `1` to `5`; without it the day does, so name the
next one yourself for a second run on one day. A test prints its turn, so a failure
is repeated with that value. A bug that shows at one step alone can take five runs
to show: **before a merge that changes Commit, publication, storage, upgrade or
removal, run all five turns.** `all` takes every case in one run, for one test at a
time: a long sweep then passes the 120 s ceiling.

The Commit model checks one SQLite seed in the quick tier, when the change reaches
it. Its original eight seeds share a Store, so each turn of a default run replays
the first 2, 3, 4, 6 or 8 seeds in order. Starting in the middle can change a root. Use
`LAYERFS_TEST_TURN=all` to check all 120 saved roots on both backends. The move
and merge cases use fresh Stores and can rotate independently.

A quick run that passes does not clear a change to those parts: of five faults
planted in Commit (2026-12-26), the quick tests of the whole workspace found three,
every turn of the slow ones a fourth, and only some turns the fifth. Of two more
(2026-12-28), quick caught a Commit whose lost answer was read as success, and
missed names listed in the wrong order during a Commit: only the tests that mount
found that one. **So a default run is both commands, without and with `--mount`,** or
`tools/test_container.py default`, which runs both.
There is no CI: whoever merges runs the default tier first.

- **After each fix,** run quick. §2 and §3 say what else a fix can affect.
- **Once, on the final version,** run default, on every platform and feature set the
  change needs. Never after each fix.

If a loop selection misses something, the final run catches it at the cost of
one more loop. That is cheaper than a full run after every fix.

### When a test cannot install its listener

If `unmount_stalled` or a thread admission test reports `EBUSY` while
installing a seccomp filter, check where the test runs. Linux allows one
notification listener per filter chain. A privileged container can inherit
one from its host. `Seccomp_filters` in `/proc/self/status` counts filters,
not listeners. Run the unchanged tests in an isolated Linux VM with a fresh
kernel and the same mount prerequisites. A failed filter setup leaves the
operation under test unverified.

### What holds a merge

(owner, 2026-12-28: stop blocking merges.)

| A test fails | Then |
| --- | --- |
| every time, and not on `main` | it holds the merge |
| now and then, and more often than on `main` | it holds the merge: the change did it |
| now and then, and about as often on `main` | name it in the pull request and merge |
| in code that the change cannot reach | the same |

- **Compare once, and briefly:** 20 runs on the change and 20 on `main`, side
  by side, for about a minute. Too rare to show? Then it holds nothing.
- **Read which check failed.** One that says data is lost, changed or wrong is a
  bug until shown otherwise: it gets its own issue at once, and the owner hears
  of it. It holds this merge only if this change can cause it.
- **One fix, then out.** A flaky test gets one fix. If it still fails, delete
  it. When only a timing check in it fails, delete that check and keep
  the checks of the result. Say what is no longer covered. No retry, no sleep,
  no longer limit.
- **A new or changed test with threads, waits or a clock** passes 100 runs, four
  at once, before it merges.
- **Load tests** hold no merge. They run before a release, and a failure is looked
  at before it goes out.

**A change after the final checks** repeats only what it reaches, not the round:

| It changes | Repeat |
| --- | --- |
| documents or comments | nothing but the documentation checks |
| the words of a message | the tests that read those words |
| tests only | those test programs |
| product code | quick, and default again only when it touches Commit, publication, storage, upgrade or removal |

## 2. Select tests from the diff

`run_tests.py quick` does this for the changed parts themselves. By hand, for the
parts that use them:

1. List changed files: `git diff --name-only <merge-base>..HEAD`.
2. Map files to workspace packages, then add the packages that depend on them:
   `cargo +1.85.1 tree --locked -i <package> -e normal,dev --prefix none`,
   keeping workspace packages only.
3. Inside each dependent package, grep the changed functions and types for
   callers to choose its targets. For example, a change to `home::detect`
   reaches `layerfs-sandbox` only through its image targets, so only those run.
4. Run the chosen test targets. While fixing, run one test by name
   (`--test <target> -- <name>`); the recheck runs the whole target.

By change kind:

| Change | Loop run |
| --- | --- |
| Product source | §2 selection, §3 variants |
| Test only | the changed tests |
| Tooling (`tools/`, generators) | the owning `tools/test_*.py` and the generators' `--check` |
| Spec or `calls.json` | spec rebuild with no diff, generators `--check`, contract and calls_table targets |
| Docs only | links, anchors, status banner, claims; run `python3 tools/sync_skill_formats.py --check` by hand when `skills/`, `.agents/skills/` or `.claude/skills/` changes; say why Rust checks do not apply |

## 3. Run a variant only when the diff reaches it

| Variant | Run it in a loop only when the diff touches |
| --- | --- |
| Linux | `#![cfg(target_os = "linux")]` code, daemon or FUSE, the Sandbox runtime, Store locking or process paths, or the Linux bundle |
| `--features machine` | code under `cfg(feature = "machine")`, or a target that is empty without it (`tools/ci_tests.py featured`); build it in a throwaway target, since a feature set is a second variant of the crates it reaches |
| PostgreSQL targets | PostgreSQL Store code or the PostgreSQL calls |
| Live tests (`LAYERFS_BUILD`, a build folder with its daemon) | daemon, Sandbox, mount, remove or intent paths |
| Privileged FUSE mount targets | daemon or control mount code |
| Node and MCP suites | the bindings, `calls.json` or their generators (the `--check`s are the cheap gate) |
| Clippy | the workspace, `--workspace --all-targets`, once per round (it builds check output only, apart from the test build) |

## 4. Run the selection cheaply

- **Build only what you run, in the one shape.** Build the selection with
  `cargo +1.85.1 test --locked --workspace --test <target> --no-run` (or
  `--lib`, `--bin <name>`) and the repository profile; everything is
  `--tests` instead. Always `--workspace`, never `-p` or `--exclude`: those
  resolve features differently and leave a second variant of crates in the
  target. With `--workspace`, a selection reused a warm build whole on
  2026-12-25 (0 crates recompiled); on 2026-12-13 it had recompiled 127, for
  a reason not found, so look at the crate count when it seems slow
  ([measurements](../../skills/develop-in-layerfs/experiments/rust-two-stores.md#does-a-narrowed-build-reuse-the-saved-one)).
  The `--no-run` output names every executable; run the selected ones
  directly (`target/debug/deps/<target>-<hash> <filter>`), each command under
  120 s; [tools/test_seconds.tsv](../../tools/test_seconds.tsv) names the
  slow tests. `cargo test --workspace --tests -- <filter>`
  starts every executable, so prefer the direct run.
- **Build once per round with `--no-run`** on each platform, then run.
- **Skip targets that compile to nothing on the platform.** `ci_tests.py`
  detects the Linux-only marker; leave those targets out on macOS instead of
  launching them.
- **`tools/run_tests.py` needs no other tool.** With cargo-nextest 0.9.146 (owner,
  2026-12-08) the same tiers are `cargo nextest run --workspace -E "($(python3
  tools/ci_tests.py filter default)) & not package(layerfs-node)" --build-jobs 8`
  (the filter, not `--exclude`, leaves `layerfs-node` out, so nextest reuses the
  one build); a run of every test with a JUnit report also renews
  `tools/test_seconds.tsv` (`ci_tests.py record <junit.xml>`).
  Every test is its own
  process and tests of different binaries run at once, so a run takes about
  as long as its longest test, not the sum of its binaries: a test is stopped at
  120 s, and `SLOW_SECONDS` in `ci_tests.py` keeps every test of 0.5 s or more out
  of quick, but the few in `BASIC`. Building is the longer part: a change to
  one crate links only its own test binaries, while one in
  `layerfs-store-service` relinks about 200 of them (8 min with GNU ld on a
  LayerFS target, 2026-12-08). rust-lld links one binary 4x faster on ext4
  but, reading and writing through the FUSE target, made that rebuild 18 min,
  so Linux targets keep GNU ld.
  - **Give each binary its own PostgreSQL database.** Binaries that share one
    collide on advisory locks and fixed ids
    ([lesson](../lesson/testing/one-database-one-test-binary.md)). A target
    runner can append ` dbname=lfs_<binary id>` to
    `LAYERFS_TEST_POSTGRES_URL` (`NEXTEST_ATTEMPT_ID` names the binary), with
    the databases made beforehand.
  - **Tests of one binary that share fixed ids in its database** run one at a
    time in the `one-at-a-time` test group (`write_round_trips`); add a binary
    there, not to a global lock, when its tests collide only across processes.
  - **Cap build jobs** (`--build-jobs 8` on a 12 GiB Docker VM): nextest builds
    with every CPU by default, and as many parallel links of 130 MB test
    binaries ran the linker out of memory.

## 5. Keep caches warm

- **One warm target for the whole round.** Inside LayerFS, mount the warm
  build of `main` and keep it mounted from the first round to the last
  ([Rust example](../../skills/develop-in-layerfs/examples/rust-layerfs.md)).
  Compare main, parent and head in sequence using the same target so only
  changed inputs rebuild. Use LayerFS Branches for isolation. Never create
  or use Git worktrees, which bypass the task Branch.
- **On Docker Desktop, removing a volume frees guest space, not host space.**
  Its VM disk does not shrink, so releasing a warm target volume mid-round does
  not help host free space. Release one mid-round only for Docker guest headroom.
- **After an unclean host restart,** look for zero-length or stale files under
  `target/*/incremental` and delete only the affected session directories
  rather than the whole incremental cache.
- **Reuse one debug pin per tip** for live tests; build a new one only when the
  product source changes.

## 6. Order the loop

- **Review before merge, in parallel with the loop run,** on the package
  branch. Merge when both pass. A review after the merge turns each finding
  into a whole extra loop.
- **One review round, one fix package.** Collect every finding of a round and
  fix them together.
- **Rebuild a runtime only when its inputs changed.** A test, tool or docs
  change needs none.
- **Keep the smoke as a numbered script** that grows by one step per fix;
  rerun it rather than rewriting it.

## 7. Observed costs

Local observation from the 2.0 call-surface rollout (2026-11-19, macOS host
plus the Linux build container); raw logs are not kept in the repository.

| Run | Observed |
| --- | --- |
| Full check batch, one command per target | macOS: 765 test commands in 38 min; 647 ended in ≤2 s and added up to about 15 min, mostly start-up; 172 ran zero tests; 170 were `--features machine` repeats. Linux: 484 commands, 47 with zero tests, 82 repeats, 15 min of package builds |
| Targeted recheck after a small fix | about 22 min with a cold Linux target |
| Release runtime build | about 13 s on macOS plus about 70 s for the Linux bundle, warm |

Most of the time went to running the full batch after small fixes, to
per-target start-up, and to cold rebuilds. Compiling the runtime was a small part.
