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
sudo python3 tools/run_tests.py default --mount   # the tests that mount or need root: Linux, a container of its own,
                                                  # for they make Sandboxes in its network
python3 tools/run_tests.py load             # and with --mount, as default
```

**With Docker, on Linux or a Mac, let one command set all of it up.** It starts the container and the
PostgreSQL that the tests need, runs every part, and removes them. Do not build a
container by hand: a wrong one fails dozens of tests that have nothing wrong
(68 on 2026-12-28).

```bash
python3 tools/test_container.py default     # every part; or quick, or load
```

The first run compiles everything; the next one only what changed.

**How a run ends.** The last lines say one of three things:

| Verdict | Exit code | It means |
| --- | --- | --- |
| **PASS** | 0 | every required test ran and passed |
| **FAIL** | 1 | a test failed, crashed or passed 120 s, or the build failed |
| **INCOMPLETE** | 2 | none failed, but a required test did not run: the run names each one and why |

A test that skips itself was required, unless no test container has what it needs, such
as a bucket or a Mac. `ELSEWHERE` in `tools/run_tests.py` lists those needs, so a new kind of
skip makes a run INCOMPLETE until somebody decides. So does a test program that the build left
out, and a test in the source that its program does not have, unless a `cfg` says why: those
for a Mac or behind a cargo feature are counted. A test with `#[ignore]` is off by default and
only counted. INCOMPLETE is no pass: run what is missing where it can run, or say in the pull
request why it did not. (A wrong option ends with 2 as well, and nothing ran.)

**The fault switches.** About 270 tests need a switch in the product that no shipped build has
(the cargo features `*-fault`): a panic, a lost answer or a held step at one exact
place. `default --fault` builds them apart, in the folder `fault` of the target, and runs only
them and the modules they are in. `tools/test_container.py default` does it when the change reaches a part that has a switch or such a test, or what runs the tests.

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

**Adding an integration test.** Put the module in an existing suite that can
share its process and fixtures. If it needs a new suite, give its
`tests/<name>/main.rs` a name unique across the workspace, such as
`workspace_cases`. Cargo builds every matching `--test <name>` before the
runner selects packages. Keep tests that change process-wide state isolated.

**What makes a load test.** It fails when the machine is busy or slow, and what it
checks is only speed, memory or how many are served at once. A clear refusal, a full
listing or a caller that is served in the end is a right answer, not speed. It carries
`#[ignore = "load: tools/run_tests.py load"]`, so no other run takes it. **A test
that would notice lost, changed or wrong data is never a load test,** however heavy
it is. Neither is a flaky test: it gets [one fix, then it goes](#what-holds-a-merge).

**How many run at once** comes from the machine: the CPUs the run may use, a container's limit
included, and at most 12. `--jobs N` overrides it. A new test also waits while less than 1 GiB of
memory is free; a slow one that has just started counts as 0.7 GiB, because it can still grow. What
other programs use of the CPUs is not counted: beside one, give `--jobs`.

**A few run alone,** after the others: those in `ALONE` of `tools/run_tests.py`, which change
something for the whole container, as the kernel's cache or the firewall. A test that is slow
or has a time limit is not one of them. A test that newly asks the kernel to drop its cache
fails the tool tests until it is named there.

**Long tests take a fixed list of their steps** (owner, 2026-12-30). A fault sweep
breaks a Commit at each of its messages; other tests repeat one check for many sizes
or seeds. The source of each says which steps a run takes
([`take.rs`](../../core/crates/layerfs-storage/tests/support/take.rs)):

| In the source | A default run takes | For |
| --- | --- | --- |
| `Take::Whole` | every step | a test that takes up to about 15 s so, or whose cases were picked by hand, such as the sizes at a limit |
| `Take::Listed` | the first step, every fifth after it, and the last | a longer one |

The same code always takes the same steps: no number, date or measured time chooses. A
listed test prints how many it left out, and the end of the run adds them up.
**`--all-steps` takes every one, in one run:**

```bash
python3 tools/test_container.py default --all-steps   # or run_tests.py, and the same with --mount
LAYERFS_TEST_ALL_STEPS=1 <test program> <test>        # one test by hand
```

**Every change needs the plain default run and no more,** also one to merge, Commit,
publish, storage, upgrade or removal (owner, 2026-12-30). The price: a fault that shows
only at a step outside the list passes every default run, and can show only before the next release.

**Before a stable release,** run `default --all-steps` once on the commit to release, and look at each
failure before it goes out. Nothing runs it in between: there is no daily or nightly test run
(owner, 2026-12-30).

A sweep that comes near 120 s with every step is two tests, each with one `part` of the
steps. The Commit model has no list: its eight seeds share a Store, and leaving one out
changes the roots of those after it, so every default run takes them all.

A quick run that passes does not clear a change to those parts: of five faults
planted in Commit (2026-12-26), the quick tests of the whole workspace found three,
the slow ones a fourth, and the fifth showed only at some steps of a sweep. Of two more
(2026-12-28), quick caught a Commit whose lost answer was read as success, and
missed names listed in the wrong order during a Commit: only the tests that mount
found that one. **So a default run is both commands, without and with `--mount`,** or
`tools/test_container.py default`, which runs both, and the fault switches.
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

### Real places

The test container is one Linux machine. It cannot show that a mount works on a Mac, or that a
real docker machine, Lima, Apple Container or WSL2 does. One command tries one of them, on the
computer it is run on:

```bash
python3 tools/live_test.py mac-nfs --build target/debug    # or docker, lima, apple-container, wsl2
python3 tools/live_test.py --for $(git diff --name-only origin/main)    # which places a change needs
```

It makes a project in a home of its own, mounts it, writes, commits, unmounts, mounts it again
and reads the same bytes back. The last line says PASS, FAIL or NOT RUN and why (exit 0, 1, 2);
put it in the pull request. NOT RUN is no pass. `--build` is a release folder or `target/debug`
with its `target/bundle`; without it, the `layerfs` on `PATH` is tried.

- **Before a merge,** run the places that `--for` names, from the table `NEEDS` in the script.
- **Before a release,** run `wsl2` inside WSL2 on a Windows computer, as an ordinary user. It also
  checks that a home on `C:` is refused, as [the WSL2 guide](../install/windows-wsl2.md) says. No
  run of `wsl2` is recorded yet: only its detection is tested, with fakes.
- It removes only what it made, by exact name, and never touches your own home. After `kill -9`
  the next run names what was left and the command that removes it. What a machine loads for every
  home stays, as the image `layerfs-cache/sandbox:<hash>` in Docker.

### Fault tests

Run `python3 tools/run_tests.py fault --show` for the exact selection. Run
`python3 tools/run_tests.py fault --all-steps --include-wide` for the ordinary
half. `python3 tools/test_container.py fault --mount` runs privileged Linux tests
with private mount tables. The stock image lacks Node and a host build, so the
live named Sandbox and MCP cases report INCOMPLETE. To run both, use an isolated
privileged Linux container with Node, the MCP dependencies, and `LAYERFS_BUILD`
pointing to a build with the native daemon. Inside it, run as root with
`LAYERFS_TEST_NETWORK_ALONE=1 python3 tools/run_tests.py fault --mount`.
The ordinary half includes the remaining Node and MCP cases.
With a separate build directory, point `LAYERFS_NATIVE`, `LAYERFS_TEST_ADDON` and
`LAYERFS_CLI` at the built files. PostgreSQL uses the same URL as the other tiers.

A failed test takes precedence (1). Missing prerequisites, platform exclusions,
skips and partial sweeps are INCOMPLETE (2). Only a complete half passes (0).
`default --fault` still selects only tests that require compile-time switches.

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
| `--features machine` | code under `cfg(feature = "machine")`, or the targets `doctors`, `project`, `sandbox` and `store` of `layerfs-api`, some tests of which are ignored without it; build it in a throwaway target, since a feature set is a second variant of the crates it reaches |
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
- **Skip targets that compile to nothing on the platform.** `test_selection.py`
  detects the Linux-only marker; leave those targets out on macOS instead of
  launching them.
- **`tools/run_tests.py` needs no other tool.** `--record FILE` writes the seconds of each
  test that ran, in the form of `tools/test_seconds.tsv`, which keeps those of 0.5 s or more.
  Every test is its own
  process and tests of different binaries run at once, so a run takes about
  as long as its longest test, not the sum of its binaries: a test is stopped at
  120 s, and `SLOW_SECONDS` in `test_selection.py` keeps every test of 0.5 s or more out
  of quick, but the few in `BASIC`. Building is the longer part: a change to
  one crate links only its own test binaries, while one in
  `layerfs-store-service` relinks about 200 of them (8 min with GNU ld on a
  LayerFS target, 2026-12-08). rust-lld links one binary 4x faster on ext4
  but, reading and writing through the FUSE target, made that rebuild 18 min,
  so Linux targets keep GNU ld.
  - **Give each binary its own PostgreSQL database.** Binaries that share one
    collide on advisory locks and fixed ids
    ([lesson](../lesson/testing/one-database-one-test-binary.md)). `run_tests.py` gives
    each worker its own.
  - **Cap build jobs** (`CARGO_BUILD_JOBS=8` on a 12 GiB Docker VM): cargo builds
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
