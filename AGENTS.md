# AGENTS.md

> **Status:** Current general guide.

Instructions for agents working in LayerFS. Also read the guide for each layer
you change: [core](core/AGENTS.md), [engine](engine/AGENTS.md),
[control](control/AGENTS.md), [API](api/AGENTS.md). Current owner instructions
govern. Full pre-condensation text and the ongoing new-feature log live in
[HISTORY.md](HISTORY.md); earlier agent-guide history is in
[docs/research/history/agents-guides/README.md](docs/research/history/agents-guides/README.md).

Before adding a helper, check [shared parts](docs/architecture/shared-parts.md)
and explain any second copy.

## Rules you must not break

Use a LayerFS Branch per task and a Sandbox Workspace for builds and tests.
Never create or use Git worktrees, separate development clones or editable
source copies, even for documentation. Use Git for upstream sync and delivery
only.

| Rule | Where |
| --- | --- |
| Normal / WAL / `synchronous=NORMAL` is the only SQLite Store profile; Durable execution is `NOT_RUN` | [Active persistence profile](#active-persistence-profile) |
| One attempted operation: no automatic retry, busy handler, refresh or replay | [§4](#4-code-build-and-docs) |
| Build tests with `--no-run` first; every test command stops at 120 s (hitting it is a hang) | [§4](#4-code-build-and-docs) |
| Flaky tests never hold a merge; a new one gets one fix, then delete it | [§4](#4-code-build-and-docs) |
| No CI on any branch; verify your own change and report checks and gaps | [§4](#4-code-build-and-docs) |
| No new dependency an existing crate covers; no third-party patch/fork/vendor except pinned `fuser` | [§4](#4-code-build-and-docs) |
| Refactors delete tricky tests; never weaken a surviving assertion | [§4](#4-code-build-and-docs) |
| Update architecture docs in the same commit; patch `HISTORY.md` for every new feature (`feat`) | [§4](#4-code-build-and-docs) |
| Record Production LOC (split by core, engine, control, api) in every commit | [Production LOC](#production-loc-comparison-for-every-commit) |
| No AI tool or bot as commit author or co-author | [§4](#4-code-build-and-docs) |
| Warm caches never credit a measured phase; one sample per case outside `perf/` | [Measurements](#measurements) |
| Retired stays retired; `fs-bench-pro` is frozen | [Retired and frozen](#retired-and-frozen) |
| Keep every Branch as the record; no `branch remove` or `store compact` unless the owner asks | [Read first](#read-first) |

## Layers

| Layer | Crates (root manifest) | Guide |
| --- | --- | --- |
| core | `layerfs-content`, `layerfs-history`, `layerfs-storage`, `layerfs-telemetry` | [core](core/AGENTS.md) |
| engine | `layerfs-daemon`, `layerfs-fuse`, `layerfs-nfs`, `layerfs-os`, `layerfs-overlay`, `layerfs-persistence`, `layerfs-project`, `layerfs-protocol`, `layerfs-store-service`, `layerfs-vfs` | [engine](engine/AGENTS.md) |
| control | `layerfs-home`, `layerfs-machine`, `layerfs-store`, `layerfs-sandbox`, `layerfs-workspace`, `layerfs-inspect` | [control](control/AGENTS.md) |
| api | `layerfs-api`, `layerfs-cli`, `layerfs-node`, and JS packages under `api/` (incl. MCP server) | [API](api/AGENTS.md) |

- **Dependencies point down:** `core < engine < control < api`, including dev
  dependencies and test includes. [Cargo.toml](Cargo.toml) decides membership.
- **Workstreams:** Cluster one (core algorithms, Persistence, Project Init)
  starts at [cluster-one handbook](docs/develop/cluster_one_handbook.md) and
  [CAS/CDC/delta handbook](docs/develop/cas_cdc_deltaencoding_handbook.md).
  Cluster two (Workspace, FUSE, daemon, Sandbox, API Exec, Commit) starts at
  [architecture guide](docs/architecture/README.md) and
  [flows](docs/architecture/flows/README.md).
- **Authority:** Source and public contracts establish implemented behaviour;
  owner instructions and proposals establish target behaviour; research does
  neither.

## Retired and frozen

Do not revive, extend, or restore any retired item (details and provenance in
[HISTORY.md](HISTORY.md)):

- v0.1.6 reference (`reference-v0.1.6-final`) and `core/docs/` (`af2ad92bce`; link by pinned URL only).
- `layerfs-server`, host-mediated SDK runtime, standalone HTML/TUI pages (`dsh-layerfs` owns the UI; `dsh-layerfs-demo` is disabled).
- Firecracker, Microsandbox and SSH machines.
- `fs-bench-pro` is frozen and left broken: do not edit, build, run, repair or adapt it without an explicit owner instruction, and leave it out of workspace builds and checks. Benchmarks live in [layerfs-benchmark](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark); only small PR scripts live in `perf/`.
- The removed Commit producer-count env var (one producer per Commit holds by [construction](docs/architecture/engine/commit/construction.md)). Run `python3 -B tools/check_product_boundary.py --retired-names` before every commit; any finding blocks.
- Archived prompts/research (e.g. Stage 0–6, `#303`) select no algorithm or scope unless the task asks for them.

## Active persistence profile

- **Normal / WAL / `synchronous=NORMAL` is the only SQLite Store profile**
  (legacy records labeled `disposable` read as `normal` and are never
  rewritten). Its safety/performance gate has not run: claim no power-loss
  guarantee. Non-SQLite Store file writes (install, transfer, restore) are
  unsynced.
- **Durable execution is disabled indefinitely.** Do not execute or fall back
  to it; report it as `NOT_RUN — disabled by owner until explicit reauthorization`.
- A Normal COMMIT does not checkpoint (`wal_autocheckpoint=0`); the writing session's thread
  checkpoints off the commit path
  ([SQLite checkpoints](docs/architecture/engine/store/sqlite.md#checkpoints)).
- PostgreSQL Stores have no profile; default `synchronous_commit` is `local`
  (existing Stores keep their recorded value).
- Each Workspace daemon overlay is a separate MEMORY/OFF/EXCLUSIVE file.

## LayerFS mental model

- **Complete mutable view:** A Workspace exposes the committed root including
  `.git`, ignored files, dependencies, symlinks, caches and output.
- **Free granularity:** Per-call and per-task both work; granularity, Exec
  duration and Commit cadence are independent. Ordinary Bash has no automatic
  timeout, restore/install, implicit Commit or unmount.
- **Filesystem access needs no Exec:** The Sandbox or external executor owns
  launch, streams, exit status and cancellation; the daemon supervises no
  commands ([execution ownership](engine/AGENTS.md#filesystem-access-and-execution-ownership)).
- **Cheap mount:** Bind the full root without scanning, copying or restoring;
  create only the Workspace overlay DB (copied from template, deleted on
  terminal unmount). Demand loads still pay real I/O.
- **No shared mutable state:** Workspaces share only immutable content and the
  global Store. One lock guards each Workspace's overlay connection: hold it
  for one short atomic job, never across Store I/O, Exec or Commit.
- **Commit captures the published frontier** regardless of Exec registration
  or completion. Avoid bulk overlay copies; known installs advance the base
  while preserving later mutations. UpToDate need not create a Commit.
- **Outcomes are not inferred:** A lost reply does not undo a published
  mutation; Bash exit does not prove descendants, descriptors or mappings
  finished.
- **FUSE** preserves permissions, stable identity, coherent caches and exact
  request/open/lookup ownership. Kernel writeback is opt-in (`--writeback`);
  Commit and status drain dirty pages first. Unmount drains nothing: it drops
  uncommitted work, pages still in the kernel cache included.
- **No artificial caps:** Use indexed/backed state, bounded windows, streaming
  and backpressure (physical/format limits and explicit admission remain). Only
  open-file and kernel-reference state is resident. Exception: a project import
  keeps its list of files in memory, at most 1 GiB, and refuses a larger source.
- **Automatic bounded reclamation** runs after release, during activity and
  idle time, and after a Commit's answer. Unmount skips what is queued and
  deletes the whole overlay. Neither deletes global history.
- **History is not a full checkpoint:** It does not snapshot processes,
  memory, sockets or stdout/stderr.

## Where calls run

Details: [Where each call runs](docs/architecture/control/README.md#where-each-call-runs),
[Platforms](docs/architecture/control/machines/platforms.md),
[Workers and reach](docs/architecture/control/machines/workers-and-reach.md).

- **Store calls never run in the daemon**; daemons open the global Store
  directly. SQLite Store calls run on the Store's kernel (caller on local
  `native`, else that machine's worker). PostgreSQL and S3 I/O run in the
  caller on any OS. Workspace calls go to the daemon. Project Init into an
  existing Store is a live add.
- **One kernel, local filesystem:** SQLite openers share one kernel and local
  ext4/xfs/btrfs (Linux) or apfs/hfs (macOS) via `kernel_guard`; elsewhere
  calls fail `Unsupported` with no fallback.
- **Routes come from home records** and the support table
  (`layerfs-machine` `table/support.rs`, `control/SUPPORT.json`). A SQLite
  Store lives on one machine; a PostgreSQL Store works on machines it is
  attached to (`store.attach`).
- **Workers** listen on loopback only, behind a secret; one attempt, no retry
  or replay; report uncertain outcomes.
- **Secrets:** Resolve PostgreSQL passwords only in the caller; transmit only
  in one worker request and the Sandbox's private daemon setup file.
- **Plugin-neutral:** Read `LAYERFS_ROOT` and trace settings only; no plugin
  names or integration-specific checks.
- **One database per Store, single writer, short lane hold:** No sharding,
  second DB, concurrent-writer engine or external objects. Serialize writes
  via SQLite's single-writer rule, Linux directory lock, in-process admission
  queue and publication lane (head check, merge and publish as one step). These
  locks stay. Heavy work stays outside the lane; reads never take it; lane
  work must not scale with tree, history or Branch count. Optimize the
  uncontended Commit and keep contention correct and bounded.

## Read first

| Task | Read |
| --- | --- |
| Any implementation | both cluster-one handbooks + [architecture guide](docs/architecture/README.md) |
| Cluster two | also [Workspace](docs/architecture/engine/workspace/README.md), [Overlay](docs/architecture/engine/overlay/README.md), [Commit](docs/architecture/engine/commit/README.md), [Kernel routes](docs/architecture/engine/kernel-routes/README.md), [Daemon](docs/architecture/engine/daemon/README.md), [Bridge](docs/architecture/engine/bridge/README.md) |
| Docs or release | [documentation policy](docs/policy/documentation-policy.md), [release policy](docs/policy/release-policy.md) |
| PR or issue | [code review policy](docs/policy/code-review.md) |
| Store-access code | touched architecture page + [docs/lesson/store-access/](docs/lesson/store-access/) |
| Tests outside CI | [docs/lesson/testing/](docs/lesson/testing/) |
| Performance triage/review | [lesson index](docs/lesson/README.md) + [store-access](docs/lesson/store-access/) + [measurement](docs/lesson/measurement/) |
| Measurements | [measurement workflow](docs/policy/agent-measurement-policy.md), [benchmark rules](docs/policy/benchmark_rules.md), [report template](docs/policy/benchmark_agent_report.md), [docs/lesson/measurement/](docs/lesson/measurement/) |
| Developing in LayerFS | [develop-in-layerfs](skills/develop-in-layerfs/SKILL.md), [Rust example](skills/develop-in-layerfs/examples/rust-layerfs.md), [work](skills/develop-in-layerfs/references/work.md), [multi-agent](skills/develop-in-layerfs/examples/multi-agent.md) |

**Keep every Branch as the record.** Do not remove task, probe, measurement,
build or plumbing Branches, and do not run `store compact`, unless the owner
asks. Commit intended changes before unmounting your Workspaces, and remove
only your own containers, volumes and other scratch, never another agent's. A
new step takes a fresh Branch name: removed Branches are soft-removed with no
restore call and their names stay taken; restoring one in the Store's
database is the owner's.

## GitHub issue assignment

1. Read the parent issue's full sub-issue tree (incl. nested) and record each
   issue's sprint, release label and parent. A blocker or related issue is in
   scope only if it is in that tree or the user explicitly includes it.
2. Apply requested changes to parent and sub-issues unless told otherwise
   (**Track** field for sprints; target release label replacing old one);
   preserve unrelated fields and parent links.
3. Read back all moved issues and report the parent, count moved, and any
   exceptions by issue number.

## GitHub issue completion

After closing an issue or merging a PR that closes one, apply the
[workstream closure rule](https://github.com/Ephemeral-AI-Lab/layerfs-project#closing-a-workstream)
and verify the parent's state.

## Measurements

Full rules: [measurement workflow](docs/policy/agent-measurement-policy.md).

1. **Warm caches never credit a measured phase.** Unknown or mismatched cache
   state is `INCOMPLETE`/`INELIGIBLE`, not `PASS`.
2. **Reuse setup, never measurement.** Use `--setup clone` where supported;
   never reuse a mutated sample.
3. **Run once, pinned and bounded.** One sample per case/arm, fresh
   append-only output, 15 s budget (25 s declared exception, <10 s proofs), no
   tuning to turn a miss into `PASS`. One construction producer per Commit,
   capture or snapshot (Namespace Init keeps its parallel profile), feeding
   one bounded queue to the calling thread's single Save/publish
   ([Commit construction](docs/architecture/engine/commit/construction.md)).
   Reject ~50% speed loss for ~5% storage gain.

**`perf/` exception:** Compare two builds with 3 fixed alternating pairs
(report median and every pair) after a `main`-vs-`main` noise check;
each reviewer may run it once, on a copy (never replacing the author's numbers); 2 min
cap instead of 15 s. Rule 1 still applies; no reruns for better numbers.

## 4. Code, build and docs

- **One attempted operation.** No automatic retry, busy handler,
  refresh/reprepare or failed-operation replay. Sole exception: SQLite write
  `BEGIN IMMEDIATE` waits up to 1 s total while busy under the writer lane.
  Readiness waits are not retries. Preserve exact failure, uncertainty and
  custody: no guessed resend, deletion or success.
- **Test timeout: 120 s max.** Build with `--no-run` first, then run each
  selection under an explicit ≤120 s wall timeout. Hitting it is a `FAILED`
  hang: diagnose before rerunning and report. Write bounded waits only. Never
  leave a test running, background it to wait it out or wrap it in a repeat
  loop.
- **Scope tests to the diff** during iteration; run full covering checks once
  at final identity ([test speed](docs/develop/test-speed.md)).
- **Flaky tests hold nothing.** Failures also on `main` or unreachable by the
  diff are named in the PR and do not block. Fix a new flaky test once; if it
  still fails, delete it or its flaky check and note the gap. Never add
  retries, sleeps or longer limits
  ([what holds a merge](docs/develop/test-speed.md#what-holds-a-merge)).
- **No CI.** Only the `triage` workflow runs (labels/comments, never code).
  Verify changed scope locally ([product checks](engine/AGENTS.md#checks-and-completion),
  [tools/run_tests.py](tools/run_tests.py),
  [tools/ci/test_store_ext4.sh](tools/ci/test_store_ext4.sh)). The pre-push
  gate stays retired; restore no equivalent wrapper.
- **Refactors delete tricky tests** (they drive a removed route, internal type
  or retired model, or need scaffolding the new design lacks) rather than
  nursing them; keep/move only
  cheap checks of surviving behaviour. Re-cover still-valid contracts on the
  new code, list deleted tests, and never weaken a surviving assertion.
- **Dependencies:** No new dependency when an existing crate covers it. No
  patching, forking, vendoring or editing third-party code except the pinned
  [fuser Git fork](engine/AGENTS.md#fuser-git-source). Use locked builds.
- **Build the current product:** Preserve unrelated work, platform cfgs and
  ARM64 inputs in [.cargo/config.toml](.cargo/config.toml).
- **Real guarantees only:** No `fsync`/`fdatasync`/`sync_data`/`sync_all` or
  space pre-reservation on disposable Workspace backing. Memory hints are not
  evidence of resident bounds.
- **Independent E2E runs** own their Stores, homes, containers and traces.
- **Source shape:** New production files obey the 999-line and 200-line
  `lib.rs`/`mod.rs` ceilings in
  [engine guide](engine/AGENTS.md#production-file-size-and-responsibility).
- **Docs and `HISTORY.md`:** Update affected architecture/API docs in the same
  commit ([architecture doc update policy](docs/policy/architecture-doc-update.md)).
  Keep proposal, research, implemented and measured claims distinct.
  **Every new feature change (`feat`) must patch [HISTORY.md](HISTORY.md) with
  a concise entry recording the change.** Format changed Python tools with
  Ruff (`ruff.toml`).
- **PRs:** Contributors submit a fresh `Agent review report` for the current head before
  maintainer review ([code review policy](docs/policy/code-review.md)).
  Docs-only PRs are exempt from code review, agent report and review record;
  owner-only docs still need owner approval.
- **No AI attribution in commits:** Author must be a person; no AI/bot
  `Co-authored-by:` lines. Run
  `python3 -B tools/check_product_boundary.py --ai-co-authors` before push;
  any finding blocks.

### Production LOC comparison for every commit

Record nonblank, non-comment first-party production LOC before, after and
signed delta (first parent vs. staged/committed tree; exclude tests,
fixtures, tools, docs, manifests, lockfiles, third-party and generated files).
Recompute after amend/rebase. Use `tools/production_loc.py --detail`; never
estimate. Several commits give one block each, plus one for the range. Keep method identical both sides; label
relocation, duplication and retirement honestly. For the retired reference,
always write
`reference absent (retired R9c; last counted 65,417 at tree 498dd1917812)`.
Test/docs-only commits still report `delta 0`.

```text
Production LOC: 163,645 -> 163,685 (delta +40)
  core     39,787 -> 39,795 (+8)   layerfs-history +8
  engine   74,997 -> 75,029 (+32)  layerfs-persistence +7, layerfs-store-service +25
  control  42,777 -> 42,777 (0)
  api       6,084 ->  6,084 (0)
  reference absent (retired R9c; last counted 65,417 at tree 498dd1917812)
  Method: tools/production_loc.py --detail on parent 99ffd262a3 and the staged tree
```

Never weaken validation, compress lines or shift scope to alter the count.

### File and folder layout listings

Show source layouts with one vertical fenced `diff` block per crate (column 1:
`+` new, `-` removed, space kept; 2 spaces/level; trailing `/` for dirs,
files before subdirs; right-aligned LOC from `tools/production_loc.py --files`
and bracketed dir sums; `—` with `new` or `cond.` for nonexistent files).
State the commit, counter and included crates above the block.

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
