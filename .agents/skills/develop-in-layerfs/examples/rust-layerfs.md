# Example: a Rust workspace, two Stores

Source in `<store>/<name>`; build output in a second Store, `<build-store>/<name>`. It holds one warm build of the source's `main`, with the
package cache. Every task, on every machine, mounts that build, builds and runs only the test programs it needs, checks the whole workspace
with the project's lint, publishes, and discards its output. One [builder](#the-builder) follows `main`: it builds everything once per
change, saves it for the next tasks, and runs every test. Keep [`rust_build.py`](rust_build.py) and [`rust_test.py`](rust_test.py)
together. The first drives the LayerFS CLI on the host. The second runs Cargo tests in the Sandbox.
Use Python 3.9 or newer on both. A coding agent needs [A task](#a-task) only.

## A task

```bash
export LAYERFS_CALLER=<your caller>  # every call needs one (SKILL.md); LAYERFS=<name> when the command is not `layerfs`
B=<build-store>/<name>; S=<store>/<name>; rb() { python3 rust_build.py "$@"; }
rb status $B                         # is `main` broken, which tests fail there already, how old is the saved build
layerfs branch fork $S <task> main
rb start $B <task>                   # its own Sandbox, under a second
layerfs file edit $S <task> ...      # each edit is a Commit; do several, then test once
rb test $B <task> <program>...       # build and run the test programs of what you changed. Repeat edit and test until it passes
rb run $B <task> 'cargo fmt --all --check' --check
layerfs branch merge $S <task> main  # take in what landed meanwhile
rb round $B <task> --check           # the project's lint: proves that the whole workspace still compiles, tests too
rb test $B <task> <program>...       # once more, on the final Commit
layerfs branch publish $S <task>     # or a pull request, as the project delivers
rb done $B <task>                    # always, also when you give the task up
rb status $B <task>                  # later: have the full tests run on it, and does anything fail since
```

- **Which programs?** `test $B <task>` lists them as `<package>/<name>`. Take those of the crate you changed and those that exercise it:
  `'<package>/.*'` is a whole package, `.` everything, `-- <filter>` picks tests. A crate's unit tests are `<package>/<crate>`; naming one
  builds the unit tests of every library, so prefer an integration test while you repeat. In a small project just use `.`.
- A project can put a plan in `tools/sandbox_plan.py`. For `test $B <task> .` without filters and for the builder's
  `tests`, the helper sends it a JSON map of executable paths to `package/target` names. It returns a JSON list of
  `[executable path, exact test name, required environment]` entries. The helper reports these separately as
  `INCOMPLETE` (exit 2 if there is no new failure). Named programs and filtered runs always run as requested.
  LayerFS uses the plan for mount tests, an isolated PostgreSQL fixture and thread tests that need a free Linux seccomp
  listener. The PostgreSQL upgrade test needs both a listener and an isolated server with LAYERFS_TEST_POSTGRES_URL
  and LAYERFS_TEST_PSQL set. Run the project's default and mount suites in their documented environments before claiming
  full coverage.
- **What nobody has run when you publish:** the tests you did not name. Where a [builder](#the-builder) runs, it runs them on `main`
  afterwards. `status $B <task>` says whether it has. If something fails that names your Branch, repair it or take it back. For a change
  whose reach you cannot judge, run `test $B <task> .` first.
- Check the exit status. A test failure or timeout exits 1. A missing program, skipped check
  (`NOT_RUN` or `SKIPPED`) or a filter that ran nothing leaves the run incomplete (exit 2).
  The same verdict appears in the Workspace log. The totals come from the Rust test harness.
- With a `gh:<repo>:<issue>` log tag, the helper adds `:check` to the individual build, lint and test commands.
  Keep the base tag exported. For an arbitrary command, add `--check` after the command to mark it as a check.
- **How long** (LayerFS, 28 crates): `test` after an edit 20-70 s the first time, 5-15 s after that, plus the tests themselves; lint 45-70
  s. A build may take minutes: start it detached, with a log.
- **Is a failure yours?** `status` names what fails on `main` since a certain run, what it said, and the Branches published before that run
  (`--all`: also what failed from the start). Otherwise fork a Branch from `main`, `start` it and `test` the same program there, then
  `done`. Check the database and mount requirements of a failing test in both runs. The same goes for a format or lint
  fault in a file you did not touch.
- `test $B <task> --doc -- <item>` runs documentation tests, when you changed one: no other step does, the builder neither.
- `run $B <task> '<command>'` does anything else, for example a built program (`"$CARGO_TARGET_DIR/debug/<name>"`; the tests of its package
  build it). What the command writes in the source is dropped. Build with it only when nothing else will do, and never with `-p`: other
  flags make a second copy of the dependencies, and `done` does not save the build unless `round --both` ran after it. When it was cut off or wrote in the
  source, the next step refuses to build on what is left: `done` and `start` (a second), then go on.
- One step at a time per task; a second one is refused while the first runs.
- Full logs stay in the Sandbox until `done`: `layerfs workspace exec <task>:build-target 'ls ~/*.log'`.
- Before editing a file, `files $B <task> <part of its path>` tells whether this build compiles it. A file behind a feature it leaves out is
  not checked by a pass. To work on it, that feature belongs in the project's `--build` and `--check`: tell whoever keeps the build ([change
  the settings](#set-up-once-per-project)).
- Refused publish: `main` moved again, which is common while others work. Merge it into your Branch, lint, `test`, publish.
- `done` says `discarded` as a rule: the builder makes the saved build. Only when you built everything (`test .` or `round`) and linted
  exactly what `main` then holds does it save yours.
- `done` matters: an idle Sandbox keeps gigabytes on the machine and 4-7 database connections.
- Read the project's CI file for what else it checks.
- The script uses the CPUs and memory that are free when a build starts; `JOBS=<n>` overrides it. Spread tasks over machines first.
- Remove only Sandboxes and containers you made, by exact name. Never run a Docker prune on a shared machine.

## Keep the build

**Is a build Store worth it?** Time one cold build with its downloads; source size says little (fd, 25 files, builds a C library). Under
about 15 s and one agent: skip this page and build in each task's Sandbox. Otherwise use it:

| Project | A new task, cold | A new task, warm | Saved build | In the Store |
| --- | --- | --- | --- | --- |
| ripgrep, 11 crates | 13 s | 1 s | 0.25 GB | with axum: 0.48 GB |
| fd, 1 crate | 58 s | 1 s | 0.46 GB | 0.09 GB |
| axum, 62 crates | 80 s | 8 s | 2.1 GB | see ripgrep |
| LayerFS, 28 crates, 287 test programs | 308 s | 7 s | 5.8 GB | 2.1 GB |

(One run each, 15 jobs, 2026-12-25; LayerFS on a busier machine.) These are builds before any edit. After an edit, first build / next:
ripgrep 6-9 / 3-5 s, fd 6 / 2 s, axum 32-39 / 9-10 s, LayerFS 24 / 9 s in the top crate and 170 / 51 s in a low one, where a cold task takes
202 / 25 s ([measurements](../experiments/rust-two-stores.md)).

### Set up, once per project

```bash
layerfs project init <build-store>/<name> <a new folder holding only a README>
python3 rust_build.py setup <build-store>/<name> --source <store>/<name> --image <image with the toolchain> \
  --toolchain <version> --check 'clippy --locked --workspace --all-targets -- -D warnings'
```

- Settings are saved with the build, so every machine builds the same way. `--env K=V` adds what the project's build needs; `--cargo-config
  <file>` a crate mirror (never a file with a token). Use one where the network makes crates.io slow or blocks it; setup otherwise hangs at
  `Updating crates.io index`. The file is Cargo's own `config.toml`: `[source.crates-io]` with `replace-with = "mirror"`, then
  `[source.mirror]` with `registry = "sparse+https://<mirror>/"`. Take both commands from the project's CI file. `--build` is the test build
  with its features, for example `test --locked --workspace --all-features --tests --no-run`: code behind a feature that is not named is
  never compiled. `--check` is its lint command, here without the word `cargo`: `--all-targets` fails where benchmarks need nightly Rust.
  Without `--check` there is no lint step.
- `setup --limit <seconds>` sets the timeout per test program. New setups and saved settings without a limit default to 120 seconds.
  Existing positive limits stay in effect. For projects that need the old timeout, pass `--limit 600` at setup.
- **Change the settings:** the same command with all settings and `--replace`. End a running builder first, start it again after. It builds
  anew; tasks already begun go on, and their builds are not saved. When it says that another build was saved meanwhile, nothing was
  recorded: run it again.
- SQLite Stores must live on the machine that builds: `store create <name> --machine docker`. Several machines need PostgreSQL.
- On a shared Store, make the project **before** the other machines connect: a machine sees only the projects that existed when it connected
  (`store disconnect`, then `store connect`, shows new ones).

### The builder

```bash
nohup python3 rust_build.py keep <build-store>/<name> > keep.log 2>&1 &     # one per project, on one machine; `kill <pid>` ends it cleanly
```

- Whenever `main` moved, it builds and lints the newest one, saves it, and runs every test program on it. Merges that land meanwhile are
  taken together by its next build. LayerFS: 16-200 s to build and lint, 3-170 s to save, about 15 minutes for the tests, which run beside
  the next build.
- It keeps its Sandbox, so `incremental/` stays warm. That is why it is faster than a build by each task, and why there is one.
- `status` shows what it found, on any machine: a `main` that does not build, and **new** test failures, those the last full run did not
  have and that fail again alone; with their output and the Branches published between the two runs. A failure that stays keeps its name and
  those Branches until it is repaired. The log says `BROKEN` and `NEW FAILURE` when it finds one: tell the authors.
- A build that was cut off (a restart, no memory, a full disk) says nothing about `main`: it is tried again. After five such refusals in a
  row, or when its own machine restarts, the builder ends: nothing breaks, the saved build only grows old. Start it again. A Sandbox left
  behind by a builder that was killed goes when the next one starts on that machine; after a restart of the machine it says which one to
  remove.
- **Without a builder** (a small project, one agent): `rust_build.py main <build>` after a publish builds and saves once, and `tests
  <build>` runs all tests once. A task that ran `round --both` on exactly what `main` then holds saves its own build with `done`.
- Two writers at once, on two machines, are safe: the second save is dropped.
- Every save, note and task leaves a small Branch in the build project, and each build one named `build-<commit>` in the source project.
  They are the record.

### Why it is shaped this way

| Choice | Reason |
| --- | --- |
| Fixed mount names, one Sandbox per building task | Cargo records absolute paths: another path rebuilds everything |
| `--workspace` and one profile always; a task narrows only with `--test`, `--lib`, `--bin` | those reuse the saved build; `-p` or other flags make a second copy of the dependencies |
| A task builds only the programs it runs | a change low in the workspace links every test program again: 170 s on LayerFS, against 24 s for one |
| One fixed Commit for the build, the lint and the save | were `main` to move between them, the save would claim changes it never compiled |
| `incremental/` on the Sandbox's own disk | many small files: fast there, and never in a save |
| Test programs kept in the save | without them every task links them all again |
| Every file gets the time its **content** last changed, as far back as the kept output goes; `rust-times` in the target records it, and every other file gets one old time | Cargo compares file times, and a merge or a publish changes them without changing the content. What was compiled before a change is then old and what was compiled after it is good, whichever command compiled it and whether it passed. Comparing with the last full build only left stale output: a library that only the documentation tests use, or one built with other features, is not compiled by every full build |
| Each saved build stays on its own Branch; the build project's `main` holds only a pointer to it | `branch publish` gives a file with unchanged bytes its old time back; Cargo rewrites such files and needs the new time, or every task rebuilds part of the last refresh |
| A task's build is saved only when it is `main`'s | any other task build is mounted by nobody |

## When the project is LayerFS

The runtime you use is older than the code you change.

- Set up with `--env LAYERFS_BUILD_COMMIT=<commit> --env LAYERFS_BUILD_DIRTY=false`, where `<commit>` is the upstream git commit `main` was
  synced from. Without them the `layerfs-cli` build script watches `.git` and every file by absolute path. The binary reports the commit you
  passed: never install or ship it.
- Test a change against a scratch home (`LAYERFS_ROOT=$HOME/<task>/home` in the Sandbox), a scratch Store and a throwaway project, never
  against the Store you work in.
- Tests that need PostgreSQL or a kernel mount fail in this Sandbox, on `main` too: about 245. The builder cannot tell when one of them
  breaks for another reason, so run those a change may reach where they work.
- Set up with `--limit 120`. The repository allows a test command 120 s: name the programs you need, and leave `.` to the builder, whose
  full run takes about 16 minutes with each program under that limit.
- On the owner's Mac set `JOBS=6`, or 8 when nothing else builds (owner, 2026-12-17).
- Stage a new runtime in its own folder; never replace the one others use. Replacing it is an [update](../references/update.md).
- The repository's `AGENTS.md` comes first.
