# HISTORY.md

> **Status:** Archived; retained for historical evidence and ongoing feature log.

This file keeps the verbatim pre-condensation root `AGENTS.md` (commit
`4fd233cf2`) and records concise patch entries for new feature (`feat`)
changes going forward. Current agent instructions live in [AGENTS.md](AGENTS.md).
Earlier agent-guide history (2026-11-16) is archived in
[docs/research/history/agents-guides/README.md](docs/research/history/agents-guides/README.md).

## New feature log

Add one short patch entry here for every new feature (`feat`) change, newest
first:

```text
- YYYY-MM-DD (<issue/PR>): <concise summary of the new feature and where it lives>
```

- 2027-01-02 (layerfs-project#525 / #1847): Unify storage backends behind `PackCatalog`, `ExternalPackStore`, `CatalogBackend` (with S2/S3 validation, `deadline`/`expected_total_len`, `DisabledRetirement`, and split-pack/attempt-binding/reclamation primitives), add Hybrid PostgreSQL schema 9 (`hybrid_v9.sql` + `PostgresHybridCatalog`, leaving SQLite Format 5 and Inline PostgreSQL Schema 8 intact), and add the unified database plugin layer with 13 `EngineFamily` paradigms, UDS Sidecar IPC (stdio launcher planned), shared `sanitize.rs`, and 10 integrated drivers (live local transports: `PostgresExtDriver::connect_live` via `Connector`, `RedisValkeyDriver` TCP RESP2 subset, UDS IPC; wire-exchange protocol drivers: LanceDB, Apache Druid, ClickHouse, DuckDB, Qdrant, Elasticsearch/OpenSearch, MySQL/TiDB, MongoDB; live cloud/DB clusters untested locally) plus TLA+ formal models (`formal/tla/backend-contract/`) and crash-atomic `register_committed_with_outbox`, epoch-guarded `CircuitBreaker`, monotonic cross-generation `PluginCursor`, and serialized/version-reserving `LanceDbDriver` in `core/crates/layerfs-storage/src/port/backend/` and `engine/crates/layerfs-persistence/src/{backend/postgresql/{hybrid_schema.rs,hybrid_helpers.rs},plugin/}`.

---

## Archived root AGENTS.md (commit `4fd233cf2`)

**Not current.** Everything below is the old guide, kept word for word, its
"Current general guide" banner included. Follow [AGENTS.md](AGENTS.md).

# AGENTS.md

> **Status:** Current general guide.

Instructions for agents working in LayerFS. Read this file, then the guide of
each layer you change: [core](core/AGENTS.md), [engine](engine/AGENTS.md),
[control](control/AGENTS.md), [API](api/AGENTS.md). A layer guide adds only
what differs in its layer. Current owner instructions and documented
supersessions govern; a closed handoff or historical receipt is not a new
assignment. Earlier wording of these guides is in the
[archived guide history](docs/research/history/agents-guides/README.md).

Before adding a helper, check [shared parts](docs/architecture/shared-parts.md) and explain any second copy.

## Rules you must not break

People and agents must use a LayerFS Branch for each task and a Sandbox
Workspace for builds and tests. Never create or use Git worktrees, separate
development clones or editable source copies. Edits there bypass LayerFS
history and the evidence for the pull request. Use Git for upstream sync
and delivery only. This also applies to documentation changes.

| Rule | Where |
| --- | --- |
| Normal / WAL / synchronous=NORMAL is the only SQLite Store profile (Disposable removed 2026-11-23); Durable execution is `NOT_RUN` | [Persistence profile](#active-persistence-profile--owner-direction-2026-11-17) |
| One attempted operation: no automatic retry, busy handler, refresh or replay | [§4](#4-code-build-and-docs) |
| Build tests with `--no-run` first; every test command stops at 120 s, and reaching it is a hang | [§4](#4-code-build-and-docs) |
| A test that fails by chance never holds a merge; a new one gets one fix, then it goes | [§4](#4-code-build-and-docs) |
| CI is off on every branch, `main` included; it never gates. Verify your own change and report checks and gaps | [§4](#4-code-build-and-docs) |
| No new dependency an existing crate covers; no third-party patch, fork or vendor except the fuser Git fork | [§4](#4-code-build-and-docs) |
| Refactors delete tests that are tricky to adapt; never weaken a surviving assertion | [§4](#4-code-build-and-docs) |
| Architecture docs change in the same commit as the code | [§4](#4-code-build-and-docs) |
| Every commit records production LOC, split by core, engine, control and api | [Production LOC](#production-loc-comparison-for-every-commit) |
| No AI tool or bot is credited as a commit author or co-author | [§4](#4-code-build-and-docs) |
| A warm cache never credits a measured phase; one sample per case, except in `perf/` | [Measurements](#measurements) |
| Retired stays retired: the v0.1.6 reference, `layerfs-server`, standalone UI pages, removed platforms; fs-bench-pro is frozen | [Retired and frozen](#retired-and-frozen) |
| Developing inside LayerFS: keep every Branch as the record, plumbing included; no `branch remove`, no `store compact` unless the owner asks | [Read first](#read-first) |

## Layers

| Layer | Crates (root manifest) | Guide |
| --- | --- | --- |
| core | `layerfs-content`, `layerfs-history`, `layerfs-storage`, `layerfs-telemetry` | [core](core/AGENTS.md) |
| engine | `layerfs-daemon`, `layerfs-fuse`, `layerfs-nfs`, `layerfs-os`, `layerfs-overlay`, `layerfs-persistence`, `layerfs-project`, `layerfs-protocol`, `layerfs-store-service`, `layerfs-vfs` | [engine](engine/AGENTS.md) |
| control | entities `layerfs-home`, `layerfs-machine` (with its platform adapters), `layerfs-store` (with its backup buckets), `layerfs-sandbox` (with its backends), `layerfs-workspace`; and `layerfs-inspect` | [control](control/AGENTS.md) |
| api | the call surface `layerfs-api`, the `layerfs` command `layerfs-cli`, the Node binding `layerfs-node`; the JavaScript packages under `api/` (the MCP server among them) | [API](api/AGENTS.md) |

- **Dependencies point down:** `core < engine < control < api`, including dev
  dependencies and test includes; nothing in engine depends on control. The
  control layer (`control/crates`, renamed from `connect/` by the owner
  2026-11-06, layerfs-project#101 D-6; #535 D4) holds the management code and
  the crates that reach a machine or the network.
- **[Cargo.toml](Cargo.toml) decides membership**; a directory or old test does
  not establish a built replacement.
- **Two workstreams, one set of layers.** Cluster one is the core algorithms
  (Content, Storage, History, Telemetry) with engine Persistence and Project
  Init: start with the [cluster-one handbook](docs/develop/cluster_one_handbook.md)
  and the [CAS/CDC/delta handbook](docs/develop/cas_cdc_deltaencoding_handbook.md).
  Cluster two is engine Workspace, FUSE, daemon and Sandbox with API execution
  and Commit integration: start with the
  [architecture guide](docs/architecture/README.md) and its
  [flows](docs/architecture/flows/README.md). C1/C2/C5 in older documents mean
  content/storage/history.
- **What establishes what.** Source and public contracts establish implemented
  behaviour. Owner requirements and proposals establish target behaviour;
  research establishes neither capability nor qualification. Preserve source
  pins, limits, failures and open prerequisites.

## Retired and frozen

- **The v0.1.6 reference** under root `crates/` was retired on 2026-10-10 (R9c)
  and is absent. It was never a dependency, source include or fallback for
  core and must not return as a second product; its last source is at local
  tag `reference-v0.1.6-final` (`d296981ac`, `crates` tree `498dd1917812`); see
  the [R9c record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/R9C-COMPLETION-20261010.md).
  Its retirement is a legacy retirement in the source-size comparison, not a
  simplification.
- **`core/docs/`** (issue records, numbered papers, receipts) was removed by
  #671 and stays readable at commit `af2ad92bce`; link it there by pinned URL
  and do not restore it. Historical evidence, receipts and verdicts stay
  unchanged.
- **`layerfs-server` and the host-mediated SDK runtime** are retired, not
  extended; build no host/server adapter in the data path.
- **The LayerFS UI is the dsh LayerFS plugin** (owner, 2026-10-19), the LayerFS
  tab in DeepSeek Harness, in its own repository
  [dsh-layerfs](https://github.com/Ephemeral-AI-Lab/dsh-layerfs) (moved out on
  2026-10-23, #428), which pins the LayerFS commit it builds on; this
  repository holds no dsh code. Build no standalone HTML or TUI pages. The
  `dsh-layerfs-demo` bundle is disabled permanently (owner, 2026-10-21): it
  loads nothing, is not released and no guide installs it.
- **Firecracker, Microsandbox and SSH machines are removed** (owner,
  2026-11-08); see [Where calls run](#where-calls-run).
- **fs-bench-pro is frozen and left broken** (owner, 2026-10-18). Do not edit,
  build, run or repair it, and leave it out of workspace builds and checks.
  Its call sites broken by #352 F-020 (`ProjectApi` fork and commits,
  `ForkRequest`, a `SandboxCreate` without `connect_host`) stay broken; a
  product change never adapts it. Only an explicit owner instruction reopens
  it. Benchmarks, harnesses and released data live in
  [layerfs-benchmark](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark)
  (moved out of `benchmark/` on 2026-10-23; routing is its
  [fs-bench-pro/AGENTS.md](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/blob/main/fs-bench-pro/AGENTS.md)).
  Only the small scripts of a pull request live here, in `perf/`.
  Older documents' `benchmark/` paths are that repository's paths without the
  prefix; the root harness for the retired reference is at tag
  `reference-v0.1.6-final`.
- **The Commit producer-count environment variable is removed** (owner,
  2026-12-02). One producer per Commit holds by
  [construction](docs/architecture/engine/commit/construction.md) and no
  setting selects it: never set, read, export or document it again.
  `tools/check_product_boundary.py` refuses its name in every tracked file
  except frozen release notes and research.
  `python3 -B tools/check_product_boundary.py --retired-names` runs only that
  scan; it passes on `main`, so run it before every commit and treat any
  finding as a blocker.
- **Old prompts and research.** Completed Stage 0–6 prompts are historical.
  The former #303 contracts and the
  [optimization investigation](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/fuse-optimization-investigation.md)
  are archived research that selects no algorithm, profile or capability. Do
  not resume old loops, reopen closed rows or run old campaigns unless the
  task selects that work, and do not choose authority by issue number alone.

## Active persistence profile — owner direction 2026-11-17

- **Normal / WAL / synchronous=NORMAL is the profile every product path opens
  a SQLite Store with** (owner, 2026-11-17; it was Disposable / synchronous=OFF
  from 2026-10-07). The owner enabled it ahead of its safety and performance
  gate ([layerfs-project#155](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/155)
  §7.5 and §7.6), which has **not** been run: claim no power-loss guarantee
  from it yet. Store files written outside SQLite (install, transfer, restore)
  are still not synchronized (#155 §7.3).
- **Normal is the only SQLite Store profile** (owner, 2026-11-23): the former
  Disposable / synchronous=OFF profile was removed, so tests, diagnostics,
  measurements and snapshot copies open Stores Normal too. New Store records
  carry the profile label `normal`; a record written earlier that says
  `disposable` reads as `normal` and is never rewritten for it.
- Durable execution is disabled indefinitely, until the owner explicitly
  allows it again. A milestone, old benchmark selection, default argument or
  passing build does not reauthorize Durable; never execute it or fall back to
  it. Retained Durable code may compile; report its execution as
  `NOT_RUN — disabled by owner until explicit reauthorization`. Historical
  Durable receipts keep their verdicts. This policy does not claim the Durable
  API was removed.
- A Normal COMMIT does not checkpoint (`wal_autocheckpoint=0`);
  the writing session's own thread checkpoints the WAL off the commit path
  with the session's synchronization (owner approval, 2026-11-07;
  [SQLite checkpoints](docs/architecture/engine/store/sqlite.md#checkpoints)).
- A PostgreSQL Store has no profile; its write setting is `synchronous_commit`
  (default `local` since 2026-11-17, `off` before), recorded by
  `store.connect`. A Store connected earlier keeps its recorded value.
- Each Workspace's daemon overlay is a separate MEMORY/OFF/EXCLUSIVE database
  file.

## LayerFS mental model

- **A Workspace is a complete mutable filesystem view** over an immutable
  committed root, including `.git` and its index, ignored files,
  dependencies, symlinks, caches and output; Git ignore rules do not filter
  LayerFS state.
- **Granularity is free.** Per-tool-call orchestration is the common case and
  needs fast bootstrap; per-task works too. A Workspace can serve many
  sequential or concurrent calls, last long and Commit incrementally.
  Workspace granularity, Exec duration and Commit cadence are independent.
  Ordinary Bash has no automatic timeout, command-specific restore/install,
  implicit Commit or automatic unmount; only explicit terminal unmount closes
  local ownership.
- **Filesystem access needs no Exec.** Any process with mount visibility and
  permission, including Bash launched by an external executor, gets the same
  Workspace semantics through ordinary filesystem calls. The Sandbox or the
  external executor owns command launch, streams, exit status and
  cancellation; the filesystem daemon supervises no commands. See
  [execution ownership](engine/AGENTS.md#filesystem-access-and-execution-ownership).
- **Mount is cheap.** Initial full-root acquisition is explicit. Mount binds
  the complete root with no whole-tree scan, copy, materialization or
  dependency restore; the only file it creates is the Workspace's overlay
  database, copied from a template built before readiness and deleted at
  terminal unmount. Demand-loaded metadata and content still pay real I/O.
- **Workspaces share nothing mutable.** A Workspace's metadata, payload and
  operation records live only in its overlay file; its open-file,
  directory-position and kernel-reference state lives in daemon memory.
  Workspaces share no overlay connection, writer, page cache or memory budget;
  the daemon shares only committed immutable content and the global Store.
  One lock guards a Workspace's connection: hold it for one short atomic job,
  never across Store I/O, a whole Exec or a whole Commit.
- **Commit captures the published frontier**, which may hold several calls'
  changes however their processes were launched; never filter by Exec
  registration or completion. Retain stable input without a bulk overlay copy.
  A known install advances the base while preserving later mutations and the
  live view. UpToDate need not create a new Commit; invocation auditing is
  separate.
- **Outcomes are not inferred.** A lost reply does not remove a published
  mutation. Bash exit does not prove that descendants, descriptors, dirty
  mappings or requests are finished.
- **FUSE** preserves permissions, stable identity, coherent caches and exact
  request/open/lookup ownership; qualify both frequent fresh mounts and
  sustained same-mount calls and Commits. Kernel writeback is off by
  default; a Workspace may opt in per mount (`--writeback`), and its
  Commit, status and normal unmount drain the kernel's dirty pages first.
- **No artificial caps.** Large files, huge namespaces and mutation bursts use
  indexed or backed state, bounded windows, streaming and backpressure;
  resident containers and transport frames impose no total file, edit,
  Workspace, Commit, flow or time cap. Physical capacity, platform and format
  limits and explicit admission remain. The one resident exception is a
  Workspace's open state, which grows with open files and the files the
  kernel references.
- **Reclamation is automatic and bounded**, after last-owner release, during
  activity and idle time; a Commit's own reclamation follows its answer
  (owner approval, 2026-11-07). Terminal unmount drains requests, closes the
  overlay connection and deletes its file. Neither deletes global history.
- **History is not a checkpoint of everything.** Immutable objects support
  reuse and distribution; authority, reference closure, mutable history,
  durability and safe GC still need exact contracts. Filesystem history is not
  a process, memory, socket or stdout/stderr checkpoint.

## Where calls run

Per-call routes are in
[Where each call runs](docs/architecture/control/README.md#where-each-call-runs),
machines in [Platforms](docs/architecture/control/machines/platforms.md) and
workers in [Workers and reach](docs/architecture/control/machines/workers-and-reach.md).

- **Store calls never run in the daemon.** Every daemon opens the global Store
  directly and reads, saves and publishes in-process (owner, 2026-10-07;
  revised 2026-10-18). A sqlite Store's calls run on the Store's kernel: in
  the caller on a local `native` machine, else in that machine's worker.
  PostgreSQL Store calls and bucket (s3) I/O run in the caller's process on
  any OS (owner, 2026-11-02, #533 G2). Workspace calls (mount, Exec, Commit,
  status, unmount) go to the daemon. Project Init into an existing Store is a
  live add (2.0, #533).
- **One kernel, local filesystem.** A sqlite Store's openers share one kernel
  and a local ext4, xfs or btrfs (Linux) or apfs or hfs (macOS) filesystem
  (`kernel_guard`, #427); another kernel reaches it only through that
  machine's worker. Anywhere else sqlite Store calls fail `Unsupported`, with
  no fallback.
- **Routes come from the home's records** (machines, owner 2026-11-02, #533
  G2; `native` on macOS, 2026-11-01, #527 D5; `native` on Windows through a
  WSL2 worker, 2026-10-22). Both Store kinds work on every machine (owner,
  2026-11-03, #535 D9): a sqlite Store is on exactly one machine, and a
  PostgreSQL Store is usable from the machines it is attached to
  (`store.attach`, each checked from that machine; supersedes #535 G3) where
  the support table (`layerfs-machine` `table/support.rs`, `control/SUPPORT.json`)
  allows, and refused elsewhere with the table's reason.
- **Workers** listen on loopback only, behind a secret; one attempt per call,
  no retry and no replay; an uncertain outcome is reported, never resent.
- **Secrets:** a PostgreSQL password is resolved only in the caller and travels
  only in one worker request and the Sandbox's private daemon setup file.
- **Plugin-neutral** (owner, 2026-10-24): LayerFS reads `LAYERFS_ROOT` and the
  trace settings only; no adapter name, integration check or code that names a
  plugin. An integration maps its own prefixed names (such as `DSH_*`).
- **Removed stays removed** (owner, 2026-11-08): Firecracker, Microsandbox and
  SSH machines are gone with their code; no setting or flag brings one back
  without a new owner decision and source change.
- **One database per Store, one writer, short holds** (owner, 2026-10-18). A
  Store's committed state lives in one database (a SQLite file, or one
  PostgreSQL database, #506): no sharding, second database, concurrent-writer
  engine or objects outside it. Writes go one at a time through SQLite's
  single-writer rule, the Linux directory lock across writer processes, the
  in-process admission queue and the publication lane (head check, merge,
  publish as one step). These locks stay; they replace `Busy` failures under
  the no-retry rule. Heavy work happens before the lane, only the atomic
  publish holds it, and reads never take it. Concurrent Commits are expected
  to be uncommon: optimize the uncontended Commit and keep contention correct
  and bounded. Work inside the lane that grows with tree size, history or
  Branch count is a defect. See the
  [Store concurrency model](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/architecture/83-store-concurrency-model.md).
- Design references: the
  [integration contract](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/303/06-cluster-one-integration.md),
  [direct Store access](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/352/DIRECT_STORE.md),
  [#533](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/README.md),
  [#535](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/535/README.md)
  and the [proposal](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/proposals/host-platform-connections.md).

## Read first

| Task | Read |
| --- | --- |
| Any implementation | the two cluster-one handbooks and the [architecture guide](docs/architecture/README.md): the layer page and every topic the change touches |
| Cluster two | also [Workspace](docs/architecture/engine/workspace/README.md), [Overlay](docs/architecture/engine/overlay/README.md), [Commit](docs/architecture/engine/commit/README.md), [Kernel routes](docs/architecture/engine/kernel-routes/README.md), [Daemon](docs/architecture/engine/daemon/README.md), [Bridge](docs/architecture/engine/bridge/README.md) |
| Documentation or a release | [documentation policy](docs/policy/documentation-policy.md), [release policy](docs/policy/release-policy.md) |
| A pull request or issue | [code review and triage policy](docs/policy/code-review.md) |
| Code that reads or writes the Store (Commit, Init, file and history calls) | the architecture page it touches, and every lesson in [docs/lesson/store-access/](docs/lesson/store-access/) |
| Running tests outside CI (PostgreSQL-backed binaries or a full pass) | every lesson in [docs/lesson/testing/](docs/lesson/testing/) |
| Reviewing, triaging or measuring a performance issue | the [lesson index](docs/lesson/README.md)'s symptom table, then every lesson in [docs/lesson/store-access/](docs/lesson/store-access/) and [docs/lesson/measurement/](docs/lesson/measurement/) |
| A measurement | [measurement workflow](docs/policy/agent-measurement-policy.md), [benchmark rules](docs/policy/benchmark_rules.md), [report template](docs/policy/benchmark_agent_report.md), the owning harness contract, and every lesson in [docs/lesson/measurement/](docs/lesson/measurement/) |
| Developing LayerFS: a task Branch, builds in a Sandbox, a host mount (LayerFS Branches replace git worktrees) | the [develop-in-layerfs skill](skills/develop-in-layerfs/SKILL.md), then its [Rust example](skills/develop-in-layerfs/examples/rust-layerfs.md) and [work](skills/develop-in-layerfs/references/work.md); [multi-agent](skills/develop-in-layerfs/examples/multi-agent.md) when several agents change it |

**Keep task Branches as the record** (owner, 2026-12-06). When developing
inside LayerFS, do not remove finished task, probe, measurement or build
Branches and do not run `store compact`, unless the owner asks. Clean up
what is not a record: commit intended changes before unmounting your Workspaces, and remove your own containers, volumes and other scratch
resources. Keep every Branch, plumbing included (`sync-`, `-pub`, `push-`, `pr-`,
`check-`, probes): Branches are the record for later audit and analysis, and
keeping one costs no space (a removed one stays in the Store until
compaction anyway). A new step takes a fresh name. A removed Branch is only
soft-removed until the next compaction, but no call brings it back: `branch
fork --at` takes only a Commit in a live Branch's history, and the old name
stays taken. Restoring one is the owner's, in the Store's database.

Lessons are short rules learned in merged work or measured findings; the
[lesson index](docs/lesson/README.md) lists them by category and by symptom.

## GitHub issue assignment

1. Before moving a parent issue, read its GitHub sub-issue tree, including
   nested sub-issues. Record the sprint, release label and immediate parent
   of each issue in the move. A blocker or related issue is in scope only if
   it is in the sub-issue tree or the user explicitly includes it.
2. Apply the requested move to the parent and every sub-issue unless the user
   explicitly gives a sub-issue a different assignment. Set the **Track**
   field in the LayerFS GitHub Project for a sprint move. For a release move,
   apply the target version label and remove the superseded release label.
   Change only the assignment fields the user requested and preserve the
   existing parent links.
3. Read back the sprint, release label and parent link of every issue in the
   move. Confirm the requested assignments, the prior value of any assignment
   field outside the move, and each sub-issue's link to its immediate parent.
   Report the parent, how many sub-issues moved, and any exceptions or
   incomplete updates by issue number.

## GitHub issue completion

After closing an issue as completed or merging a pull request that closes one,
apply the [LayerFS project workstream closure rule](https://github.com/Ephemeral-AI-Lab/layerfs-project#closing-a-workstream)
before handing off. Verify the parent's GitHub state after closing it.

## Measurements

The [measurement workflow](docs/policy/agent-measurement-policy.md) owns these
rules under the same numbers; moving them out of this file does not weaken
them. In short:

1. **A warm cache never credits a measured phase.** Each phase pays for its
   own work from an equally declared and enforced cache state; unknown or
   mismatched cache state is INCOMPLETE/INELIGIBLE, not PASS.
2. **Reuse setup, never measurement.** Use `--setup clone` for
   post-initialization cases where supported; a clone is an independent
   writable copy, not a cold claim. Never reuse a mutated sample.
3. **Run once, pinned and bounded.** One sample per case and arm; fresh
   append-only outputs, keeping failed, ineligible and unrun selections; pinned
   identities; a lock and target private to the run; a complete performance
   command within 15 s (declared exceptions up to 25 s, independent proofs
   under 10 s), with no timeout, workload or cache change to turn a miss into
   PASS. One construction producer per Commit, capture or snapshot (Namespace
   Init keeps its parallel profile). A
   Commit's one producer runs on its own thread and hands objects through one
   bounded queue to the calling thread, which keeps the one Save and publishes
   (owner approval, 2026-11-07; [Commit construction](docs/architecture/engine/commit/construction.md)).
   Measure speed and storage; reject about 50% speed loss for about 5% storage.

**Exception for `perf/`** (owner, 2026-12-27). A mini benchmark in `perf/`
compares two builds, and one run cannot tell a small gain from noise. So a
script there:

- runs three pairs, `main` and the change taking turns to go first, and
  reports the median and every pair;
- is first run with `main` as both builds, to show the noise;
- may be run once by each reviewer, on a copy: that checks the author's
  numbers and never replaces them;
- stops itself after two minutes, in place of the 15 s limit.

The number of pairs is fixed before the run, and nobody runs again to get a
better number. Rule 1 still holds: both builds start from the same stated cache
state. Everything outside `perf/` keeps one sample.

The workflow's §5 keeps the cache-credit failure these rules came from.

## 4. Code, build and docs

- **One attempted operation.** No automatic retry, busy handler,
  refresh/reprepare or failed-operation replay; readiness waits are not
  retries. The one exception is a SQLite write's `BEGIN IMMEDIATE`, which
  waits up to 1 second in all when SQLite is busy, with the writer lane held.
  Preserve exact failure, uncertainty and custody: no guessed resend,
  deletion or success.
- **No test command runs longer than 2 minutes.** Build first (`--no-run`) so
  compilation is not mistaken for a slow test, then run each selection under
  an explicit wall timeout of at most 120 s, per package when the suite cannot
  fit. Never leave a test running, background it to wait it out or wrap it in
  a repeat loop. Reaching the ceiling is a FAILED hang: diagnose it from source
  and bounded output before any rerun, and report it. Write tests that cannot
  wait forever (bounded waits; a thread's exit must not depend on another
  thread finishing without panicking). The §3 budgets stay stricter.
- **Scope each loop's tests to the change.** After a fix, run what the diff
  can reach; run the full covering checks once, at final identity. How to
  select and group them: [test speed-ups](docs/develop/test-speed.md).
- **A test that fails by chance holds nothing** (owner, 2026-12-28). A failure
  that `main` shows too, or that the change cannot reach, is named in the
  pull request, and the merge goes on. A flaky test gets one fix; if it still
  fails, delete it or its flaky check and say what is no longer covered. Never
  add a retry, a sleep or a longer limit. A small change after the final checks
  repeats only the checks it reaches:
  [what holds a merge](docs/develop/test-speed.md#what-holds-a-merge).
- **There is no CI** (owner: off since 2026-10-23, on every branch since
  2026-12-02; the GitHub Actions workflows were removed on 2026-12-05).
  Nothing builds or tests on a push, a pull request or a schedule, and
  nothing gates a merge. The one workflow, `triage` (owner, 2026-12-12),
  reads issue and pull request bodies and labels and labels and comments
  ([intake](docs/policy/code-review.md#issue-intake-and-planning)); it never
  runs contributed code. Verify the changed scope with the
  [product checks](engine/AGENTS.md#checks-and-completion) and report checks
  and gaps. [tools/run_tests.py](tools/run_tests.py) runs the
  [three test tiers](docs/develop/test-speed.md#1-three-tiers) locally and
  [tools/ci/test_store_ext4.sh](tools/ci/test_store_ext4.sh) a local Store
  harness. The retired pre-push gate (removed 2026-12-28) stays retired;
  restore no equivalent wrapper. An empty guard scan proves no implementation.
- **Refactors delete tests rather than nurse them** (owner, 2026-10-18). A test
  tricky to adapt (it drives a removed route, internal type or retired model,
  or needs scaffolding the new design lacks) is deleted, not patched; keep or
  move a test only when it checks surviving behaviour cheaply. Where a deleted
  test guarded a fix or contract that still holds, cover it on the new code.
  List deleted tests in the commit message and the pull request or issue.
  Never weaken a surviving assertion to make it pass.
- **Dependencies.** No new dependency when an existing crate covers the need.
  Never patch, fork, vendor, replace or edit third-party code or registry
  packages; the one exception is the owner's
  [fuser Git fork](engine/AGENTS.md#fuser-git-source) at its pinned revision.
  Use locked builds; report an incompatible required dependency with evidence.
- **Build the current product.** Preserve unrelated work. Build the current
  implementation, not legacy aliases, source includes or error-driven
  substitutes; keep platform cfgs. Keep the
  [repository ARM64 build inputs](.cargo/config.toml): explicit RUSTFLAGS
  repeat the profile.
- **Claim only real guarantees.** Persistence profiles are scoped to their
  Store. No `fsync`/`fdatasync`/`sync_data`/`sync_all` on disposable Workspace
  backing and no space reserved ahead of use on it. Memory hints are not
  evidence of resident bounds.
- **Independent E2E runs** own their writable Stores, SDK homes, containers and
  traces; keep a test's intentional multi-daemon shared Store.
- **Source shape.** New core, engine, control and API production files obey
  the 999-line and 200-line `lib.rs`/`mod.rs` ceilings in the
  [engine guide](engine/AGENTS.md#production-file-size-and-responsibility).
- **Docs.** Update affected architecture and API documentation in the same
  commit, as the [architecture doc update policy](docs/policy/architecture-doc-update.md)
  sets out; keep proposal, research, implemented and measured claims distinct.
  Format changed Python tools with Ruff (`ruff.toml` names the version, scope
  and command).
- **Pull requests.** Contributors submit a fresh `Agent review report` for the
  current PR head before maintainer review. Documentation-only PRs are exempt
  from code review, the agent report and the review record. Changes to
  owner-only documents still require owner approval. Follow the
  [code review policy](docs/policy/code-review.md) for tiers, evidence and
  performance checks.
- **No AI attribution in commits** (owner, 2026-12-06). A commit's author is
  a person, and its message carries no `Co-authored-by:` line naming an AI
  tool or bot (Claude, Codex, Devin, Cursor, Copilot, Gemini or any
  `[bot]` account): GitHub credits those lines in the contributors graph.
  Turn the tool's attribution off ([`.claude/settings.json`](.claude/settings.json)
  does it for Claude Code) and delete such lines from a squash-merge message.
  `python3 -B tools/check_product_boundary.py --ai-co-authors` checks the
  commits in `origin/main..HEAD` (or the range or message file given after
  it); run it before every push and treat any finding as a blocker.
- **Local tools are optional.** The
  [cleanup script](docs/develop/cleanup.md) is a local tool; disk thresholds,
  check cadence and cleanup authorization belong in the user's own agent
  instructions, not here.

### Production LOC comparison for every commit

Every commit records **production lines of code before, after and the signed
delta**. It is a source-size comparison, not a performance claim.

- **What counts:** nonblank, non-comment lines of first-party product
  implementation, including shipped runtime SQL and other shipped
  implementation outside Rust `src/`; imports, declarations and forwarding
  count, and a line with code and a comment counts once. Tests (including
  inline test modules and test-only branches), fixtures, mocks, examples,
  benchmark harnesses, tools, docs, manifests, lockfiles, third-party code and
  generated artifacts do not. Never use raw line totals or Git statistics.
- **What is compared:** the first parent against the committed tree (an empty
  tree for an initial commit; the first parent for a merge, declared). Prepare
  it from the parent and the final staged tree before committing, confirm the
  commit matches, and exclude unstaged and untracked work. Recompute after an
  amendment, rebase or any change to the staged source.
- **Same method both sides:** the same counter and version, scope, exclusions
  and handling of inline test code; record the command. Review classification
  when files move or new product paths appear; never drop code silently.
- **Honest migration:** while old and new implementations coexist, report each
  total and the combined one; include application-adapter code. Label
  relocation, duplication and retirement; a scope change or the reference's
  deletion is not an algorithmic simplification. Report the reference as
  `reference absent (retired R9c; last counted 65,417 at tree 498dd1917812)`,
  never as a bare 0.
- **Report:** in the commit message and handoff, the headline
  `Production LOC: <before> -> <after> (delta <signed difference>)`, then one
  line for each of `core`, `engine`, `control` and `api` in that order, even
  when unchanged, so they sum to the headline; after a changed scope, each
  crate or package whose count moved with its delta. Then the reference line
  and the method. Scopes and crates are the ones
  `tools/production_loc.py --detail` prints. A move between scopes or crates
  is labelled relocation. Several commits give one block each, plus one for
  the range. A test or docs-only commit still reports the unchanged total and
  delta 0.

  ```text
  Production LOC: 163,645 -> 163,685 (delta +40)
    core     39,787 -> 39,795 (+8)   layerfs-history +8
    engine   74,997 -> 75,029 (+32)  layerfs-persistence +7, layerfs-store-service +25
    control  42,777 -> 42,777 (0)
    api       6,084 ->  6,084 (0)
    reference absent (retired R9c; last counted 65,417 at tree 498dd1917812)
    Method: tools/production_loc.py --detail on parent 99ffd262a3 and the staged tree
  ```

Growth is allowed when the product change justifies it. Never remove required
validation, compress code into dense lines or move implementation out of scope
to improve the number, and never estimate it.

### File and folder layout listings

A plan, handoff, review or reply that shows a source layout uses one vertical
listing per crate in a fenced `diff` block:

```diff
  construction/                       [793]
    mod.rs                               4
    records.rs                         247
+   driver.rs                            —   new
    captured/                         [502]  (existing constructor, reused)
      owner.rs                         256
      scan.rs                          246
-   legacy.rs                           40   (removed: driver.rs replaces it)
+   scratch/                             —   cond.
+     records.rs                         —
```

- Column 1 is the marker: `+` a path that does not exist yet, `-` one this
  change removes, a space one that stays (unchanged, edited or moved in; say
  where from). A listing of the current tree has a space on every line.
- One path per line, two spaces per directory level; directories end in `/`
  and list their files before their subdirectories; no joined siblings or
  brace groups.
- Each existing file shows its production LOC from
  `tools/production_loc.py --files` at a stated commit, right-aligned; each
  directory shows the bracketed sum of the files listed beneath it, removed
  files included (say so when only part is shown). A file that does not exist
  shows `—` with `new` or `cond.` (added only if existing code cannot cover
  the need); never an estimate.
- Annotations are short, in parentheses, after the number. State the commit,
  counter and included crates above the listing.

A listing is a snapshot: it does not make a planned name a requirement, and
the source and `Cargo.toml` still decide what is built.
