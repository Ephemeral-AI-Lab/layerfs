# Test speed-ups: make a fix cost a fix

> **Status:** Current general guide.

How to keep checking a change proportional to the change. It adds no new rule
and waives none: the 120 s ceiling, one attempt per operation and
[checks and completion](../../engine/AGENTS.md#checks-and-completion) still
apply, and the covering checks still run once at final identity.

## 1. Two kinds of run

**Which tests run when** (owner, 2026-12-26):

| Set | Tests | When |
| --- | --- | --- |
| quick (`ci_tests.py filter fast`) | under 0.5 s each, and a few kept ones | on every change |
| slow (`filter nightly`) | 0.5 s or more: fault sweeps, sizes, races, waits | once per new `main`, and before a merge when the change touches the code they cover: Commit, publication, storage, upgrade, removal |
| mount (`mount-targets`) | need `/dev/fuse` and root | with the slow set, and on a change to the daemon or a mount |

**The slow set takes turns** (owner, 2026-12-26). A fault sweep breaks a fifth
of its steps, a size or chain test takes a fifth of its cases, and a family of
tests that repeat one check runs a fifth of them; five turns take every case.
`LAYERFS_TEST_TURN` names the turn, `1` to `5`; without it the day does, so
name the next one yourself for a second run on one day. Set the same value for
`ci_tests.py filter nightly` and for the run. A test prints its turn, so a
failure is repeated with that value. A bug that shows at one step alone can
take five runs to show: **before a merge that changes Commit, publication,
storage, upgrade or removal, run all five turns.** `all` takes every case in
one run, for one test at a time: a long sweep then passes the 120 s ceiling.

The Commit model checks one SQLite seed in the quick set. Its original eight
seeds share a Store, so each slow turn replays the first 2, 3, 4, 6 or 8 seeds
in order. Starting in the middle can change a root. Use `LAYERFS_TEST_TURN=all`
to check all 120 saved roots on both backends. The move and merge cases use
fresh Stores and can rotate independently.

A quick set that passes does not clear a change to those parts: of five
faults planted in Commit (2026-12-26), the quick set found three, every turn of
the slow set a fourth, and only some turns the fifth. Nothing starts the slow
set by itself, since there is no CI: whoever moves `main` runs it. A failure
there that comes back is fixed before the next merge; one
[by chance](#what-holds-a-merge) holds nothing. After a run of every test, `python3
tools/ci_tests.py record <junit.xml>` writes the seconds the split goes by
(a nextest profile writes the report with `[profile.<name>.junit] path`).

- **Loop run:** after each fix, run the tests that the fix can affect (§2), on
  the platforms and features it can affect (§3). Record the selection and why.
- **Final run:** once, at final identity, the full covering checks on every
  platform, feature set and suite the change needs. Never after each fix.

If a loop selection misses something, the final run catches it at the cost of
one more loop. That is cheaper than a full run after every fix.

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
- **Tests of heavy load** (many writers at once, a full queue, a race against
  the clock) run once per new `main` and hold no merge. A failure is looked at
  before the next release.

**A change after the final checks** repeats only what it reaches, not the round:

| It changes | Repeat |
| --- | --- |
| documents or comments | nothing but the documentation checks |
| the words of a message | the tests that read those words |
| tests only | those test programs |
| product code | the tests that reach it (§2), and the full round only when it touches Commit, publication, storage, upgrade or removal |

## 2. Select tests from the diff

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
| Docs only | links, anchors, status banner, claims; say why Rust checks do not apply |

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
- **Run the fast lane with cargo-nextest 0.9.146** (owner, 2026-12-08):
  `cargo nextest run --workspace -E "($(python3 tools/ci_tests.py filter
  fast)) & not package(layerfs-node)" --build-jobs 8` (the filter, not
  `--exclude`, leaves `layerfs-node` out, so nextest reuses the one build).
  It is the quick set that every change runs (§1).
  Every test is its own
  process and tests of different binaries run at once, so the lane takes about
  as long as its longest test, not the sum of its binaries:
  [.config/nextest.toml](../../.config/nextest.toml) stops a test at 120 s, and
  `FAST_SECONDS` in `ci_tests.py` keeps every test of 0.5 s or more out of the
  lane, but the few in `FAST_KEPT`. Building is the longer part: a change to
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
  ([Rust example](../../skills/develop-in-layerfs/examples/rust-layerfs.md));
  in a git checkout, keep its one `target/`. Never start a fresh target per
  commit compared (main, parent, head): build them one after another in the
  same target, which recompiles only what differs.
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
