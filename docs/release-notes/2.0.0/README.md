# LayerFS 2.0.0 (v2.0.0)

> **Status:** Released record for LayerFS 2.0.0, published as the GitHub
> release [`v2.0.0`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0)
> (2026-12-12). The tag points at the `main` commit that adds this record.
> It is source-only. The owner released it with the open
> [release requirements](#release-requirements) waived, not run
> ([owner waiver](#owner-waiver-2026-12-12)). It follows the GitHub
> pre-release [`v2.0.0-rc.2`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0-rc.2)
> (2026-12-01 16:47 UTC), which points at `ae1fa30241`, the merge of #869
> into `main` that promoted `layerfs_v2_0_0` (at `f766f5eb1a`, merge of #868)
> to `main`.

## What 2.0.0 is

LayerFS 2.0 is the work of
[#533](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/README.md)
and the call-surface-2-0 specification, plus everything merged into
`layerfs_v2_0_0` after v1.1.0: 2,465 commits from `v1.1.0` (`9f97a7ec95`,
2026-10-24) to `f766f5eb1a`, then promoted to `main` by #869. It is a new major version: it breaks 1.1.0 code,
homes and Stores on purpose, with no conversion (owner, 2026-11-19; no backward
compatibility in 2.0).

2.0.0 adds the work merged into `main` between `v2.0.0-rc.2` and the
`v2.0.0` tag. The [release requirements](#release-requirements) are not all
met: the owner waived the open ones for this release. How to use it is the
[2.0.0 manual](../../versioned/2.0.0/README.md); what it does not do is its
[limitations](../../versioned/2.0.0/limitations.md).

## What changed since 1.1.0

### One call table, four front ends

- **85 calls in ten families**: `home` 6, `project` 8, `branch` 6, `commit` 3,
  `file` 14, `sandbox` 7, `workspace` 8, `machine` 14, `store` 13 and
  `backup` 6 (counted from `api/crates/layerfs-api/src/families/*/mod.rs`).
  One Rust library (`layerfs-api`) owns each call's arguments, answer and
  refusals.
- **Front ends over that one table**: the native `layerfs` command
  (`layerfs-cli`, also packaged as npm `@layerfs/cli` for Linux x64), the
  Node package `@layerfs/node` (ES module, Node 22 or later, exact large
  integers), the Python package `layerfs` (sync and `layerfs.aio`), and a
  private stdio MCP server `@layerfs/mcp` with `work` and `admin` profiles.
  Front-end parity is checked by the coverage matrix
  ([coverage](../../architecture/api/calls/coverage.md)).
- **Uniform answers**: a short form by default, the long form with
  `--detail`, one `state` per thing, a refusal as one of thirteen codes with a
  `fix` line where one exists, and progress on long calls (`on_progress`,
  `--progress`).
- **Projects are `<store>/<project>`**, with no default project. Init imports
  a host folder into an existing Store.
- **Doctors** check without changing anything: `home`, `project`, `sandbox`,
  `machine`, `store` and `backup` doctor calls, with a fix only where it is
  safe for that cause and redacted evidence on every finding
  ([#806](https://github.com/Ephemeral-AI-Lab/layerfs/pull/806)).
- 1.1.0's `fs.*` calls are the `file.*` family; every renamed call is in the
  [migration guide](../../versioned/2.0.0/migration.md#calls-and-options-renamed-in-20).
  New calls include `workspace.changes`, `workspace.cancel`,
  `store.compact`, `store.upgrade` and the doctors.

### Home, machines, Stores and Sandboxes as records

- **One home** in the LayerFS root (`LAYERFS_ROOT`, default `~/.layerfs`).
  The 1.1.0 platform settings are gone ([the home](../../versioned/2.0.0/home.md)).
- **Machines**: `macos-host` / `linux-host` and `docker` are built in;
  `apple-container` and `lima` VMs are created by name. Firecracker,
  Microsandbox and SSH machines were removed with their code (owner,
  2026-11-08; [#616](https://github.com/Ephemeral-AI-Lab/layerfs/pull/616),
  [#617](https://github.com/Ephemeral-AI-Lab/layerfs/pull/617)). Images can be
  loaded into a machine (`machine.load_image`,
  [#738](https://github.com/Ephemeral-AI-Lab/layerfs/pull/738)).
- **Sandboxes are named environments bound to no project**: each mount starts
  or reuses the daemon of its project's Store, one daemon per Store
  ([#859](https://github.com/Ephemeral-AI-Lab/layerfs/pull/859)). Each
  namespaces Sandbox has a network of its own
  ([#777](https://github.com/Ephemeral-AI-Lab/layerfs/pull/777)), and
  `sandbox.get` reports per-Workspace CPU, memory and pids
  ([#725](https://github.com/Ephemeral-AI-Lab/layerfs/pull/725)).
- **Host mode**: `workspace mount <project> <branch> --host` mounts on this
  host as this user with no Sandbox (macOS over loopback NFS, Linux over FUSE
  through `fusermount3`); its daemon ends itself after 60 s with no mounted
  Workspace ([#859](https://github.com/Ephemeral-AI-Lab/layerfs/pull/859)).
- **Exec cancel**: `workspace.cancel`
  ([#603](https://github.com/Ephemeral-AI-Lab/layerfs/pull/603)).

### Stores

- **PostgreSQL Stores**, alongside SQLite: connected with a saved login,
  usable from any machine they are attached to
  ([#733](https://github.com/Ephemeral-AI-Lab/layerfs/pull/733),
  [#786](https://github.com/Ephemeral-AI-Lab/layerfs/pull/786)), built into
  every artifact. A Workspace Commit is one message, 54 round trips down to 3
  ([#803](https://github.com/Ephemeral-AI-Lab/layerfs/pull/803)); mount and
  unmount take two and one writer messages
  ([#797](https://github.com/Ephemeral-AI-Lab/layerfs/pull/797),
  [#805](https://github.com/Ephemeral-AI-Lab/layerfs/pull/805)); the writer
  reopens after a quarantine
  ([#817](https://github.com/Ephemeral-AI-Lab/layerfs/pull/817)).
- **Backups** of SQLite Stores to R2 or MinIO buckets, with progress
  ([#579](https://github.com/Ephemeral-AI-Lab/layerfs/pull/579)), and
  `store.move` between this computer and a machine.
- **Garbage collection and compaction**: `store.compact`, with bounded memory
  and no Store-format change
  ([#711](https://github.com/Ephemeral-AI-Lab/layerfs/pull/711),
  [#734](https://github.com/Ephemeral-AI-Lab/layerfs/pull/734),
  [#735](https://github.com/Ephemeral-AI-Lab/layerfs/pull/735),
  [#740](https://github.com/Ephemeral-AI-Lab/layerfs/pull/740),
  [#783](https://github.com/Ephemeral-AI-Lab/layerfs/pull/783),
  [#787](https://github.com/Ephemeral-AI-Lab/layerfs/pull/787)).
- **Explicit format upgrade**: `store.upgrade` converts an older 2.0
  development format in place; an open never converts
  (#804, [#807](https://github.com/Ephemeral-AI-Lab/layerfs/pull/807)).
- **Normal profile**: every SQLite Store opens with WAL and
  `synchronous=NORMAL`, the only SQLite profile (owner, 2026-11-17; the
  Disposable profile was removed 2026-11-23). PostgreSQL `synchronous_commit`
  defaults to `local`.

### Filesystem and speed

- **macOS loopback NFS** for host-mode Workspaces (`layerfs-nfs`,
  [#604](https://github.com/Ephemeral-AI-Lab/layerfs/pull/604)–[#607](https://github.com/Ephemeral-AI-Lab/layerfs/pull/607)),
  on one shared kernel-route layer (`layerfs-vfs`).
- **FUSE**: a scattered-edit Commit cache, off-path overlay reclamation and
  opt-in kernel writeback per mount (`--writeback`, off by default)
  ([#849](https://github.com/Ephemeral-AI-Lab/layerfs/pull/849),
  [#852](https://github.com/Ephemeral-AI-Lab/layerfs/pull/852)).
- Faster Commit and Exec
  ([#610](https://github.com/Ephemeral-AI-Lab/layerfs/pull/610),
  [#612](https://github.com/Ephemeral-AI-Lab/layerfs/pull/612)), storage
  optimizations
  ([#581](https://github.com/Ephemeral-AI-Lab/layerfs/pull/581)–[#595](https://github.com/Ephemeral-AI-Lab/layerfs/pull/595)),
  and a faster first call through the CLI worker
  ([#835](https://github.com/Ephemeral-AI-Lab/layerfs/pull/835),
  [#837](https://github.com/Ephemeral-AI-Lab/layerfs/pull/837)).

### Repository

- A fourth layer, `control/` (home, machine, store, sandbox, workspace,
  inspect), between engine and api; the tree reorganized by purpose with area
  test binaries ([#838](https://github.com/Ephemeral-AI-Lab/layerfs/pull/838)).
- `core/docs/` removed (readable at `af2ad92bce`); maintained design pages in
  [docs/architecture](../../architecture/README.md) and short rules in
  [docs/lesson](../../lesson/README.md).
- fuser comes from the owner's pinned Git fork
  ([#686](https://github.com/Ephemeral-AI-Lab/layerfs/pull/686)).

## Compatibility

Every row breaks 1.1.0 code or data. The row-by-row mapping is the
[migration guide](../../versioned/2.0.0/migration.md).

| Area | 1.1.0 | 2.0.0 |
| --- | --- | --- |
| Packages | `@layerfs/agent`, `@layerfs/backend`, `@layerfs/runtime`, the Node `@layerfs/cli` | `@layerfs/node`, Python `layerfs`, the native `layerfs` command (npm `@layerfs/cli` wraps it) |
| Entry points | `LayerFS.open`, `LayerFS.init`, `LAYERFS_*` settings | a client on a home, `store.create`, `project.init`; settings from `LAYERFS_ROOT` and the home's records |
| Names and arguments | `fs.*`, one implicit project per client, camelCase results | `file.*`, `"<store>/<project>"` in every call, snake_case results, options after positionals; old names are refused, with no alias |
| Sandboxes and Workspaces | numbered Sandbox per project; `workspace.mount(sandbox, branch)` | named Sandbox bound to no project; `workspace.mount(project, branch, { sandbox \| host })`; mounting `main` is refused |
| Homes | 1.1.0 layout | **not converted**: refused with `mv <home> <home>.old && layerfs home init` |
| Stores | schema version 1 (SQLite `user_version` 16–18, 22–24) | **refused at open** (`SchemaVersion1`); nothing converts it. New Stores are schema version 5 (`user_version` 96–98, 102–104; PostgreSQL schema version 6), which records each Commit's caller (#1104). Schema versions 2, 3 and 4 (PostgreSQL 3, 4 and 5), written by earlier 2.0 development builds, are refused with the fix `layerfs store upgrade <store>` ([store format](../../architecture/engine/store/README.md#format-upgrade)) |
| Store profile | Disposable (`synchronous=OFF`) | Normal (`synchronous=NORMAL`); no power-loss guarantee is claimed (below) |
| Backend facade, background processes, trace feed | `@layerfs/backend`, `process.*`, event streams | removed; `workspace.status`, doctors and `on_progress` remain |
| Platforms (`control/SUPPORT.json`) | Linux in-process; macOS and Windows through a worker | macOS: `macos-host` (NFS), `docker`, `apple-container`, `lima`. Linux: `linux-host`, `docker`. Windows: Store calls through a WSL2 worker, **no Sandbox** ("docker through WSL2 is not designed yet") |
| Attempts | one attempt, no replay | unchanged |

**Version matching.** The command, the Node addon, the Python module, the
daemon bundle and the Sandbox runtime image must all come from the same
build.

**Store profile.** Normal was enabled ahead of its safety and performance
gate (layerfs-project#155 §7.5, §7.6), which has not run; Store files written
outside SQLite (install, move, restore) are not synchronized. Use LayerFS for
agent work and its history, not as the only copy of data you cannot rebuild.
Durable: `NOT_RUN — disabled by owner until explicit reauthorization`.

## Verification evidence

| Evidence | Source | Covers the candidate? |
| --- | --- | --- |
| #533 step-19 terminal pass: the twelve cells 12/12 on all seven machine kinds of that time and two Linux rows, on one Mac, debug builds; R2, Windows and Durable NOT_RUN ([record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/TERMINAL-PASS.md)) | `6837bcfce2`, 2026-11-02 | **No.** It predates PostgreSQL attach, GC, the Normal profile, the #838 restructure, host mode and the FUSE changes, and three of its machine kinds are removed |
| 2.0.0 interface report ([report](interface-report.md)) and artifact qualification ([report](artifact-qualification.md)) | merge of #584 and later, early November | **No.** Dated records; some of their gaps are fixed since |
| Per-PR checks, recorded in each pull request | each PR's head | Partly: each covers its own change at its own base |
| GitHub Actions lanes | none | **No.** No lane ran on `layerfs_v2_0_0` (CI ran only for `main`, owner 2026-11-16 and 2026-11-24), and CI is off on every branch since 2026-12-02: a lane runs only when started by hand |

## Release requirements

From the [release policy](../../policy/release-policy.md#release-requirements).
Each item not PASS needs a fix and a rerun, or an owner waiver recorded here
before the tag. A waiver records a gate that was not met; it does not make it
a pass.

| Requirement | Status | Notes |
| --- | --- | --- |
| The workspace builds and all tests pass | WAIVED (owner, 2026-12-12) | Build with `--no-run`, then each package within the 120 s ceiling, on Linux and macOS; the Linux FUSE mount binaries; the Node, Python and MCP suites under `api/` (CI runs none of them) |
| Formatting, warning-denying Clippy and `git diff --check` | WAIVED (owner, 2026-12-12) | `cargo +1.85.1 fmt --all -- --check`, `clippy --locked --all-targets -- -D warnings`, Ruff for `tools/` |
| The public SDK and CLI reference match the exported surface | WAIVED (owner, 2026-12-12) | `node api/scripts/coverage-doc.mjs --check`. The family table in `api/README.md` was brought up to the 85 calls of the source after the tag |
| The SQLite schema and static SQL manifest pass their structural tests | WAIVED (owner, 2026-12-12) | `layerfs-persistence` tests; `tools/store_format.py verify-hashes` |
| Supported FUSE and container-runtime gates pass on a capable host | WAIVED (owner, 2026-12-12) | The twelve cells on every remaining machine kind (`macos-host`, `linux-host`, `docker`, `apple-container`, `lima`) at the candidate |
| The versioned manual and limitations are complete | WAIVED (owner, 2026-12-12) | [docs/versioned/2.0.0](../../versioned/2.0.0/README.md) exists. At the tag its pages still said "Proposal" and "nothing published", and the limitations page described the step-19 pass of 2026-11-02 as the release state; corrected on `main` after the tag. Its pages were not re-run against `v2.0.0` either |
| Every published benchmark links raw evidence and the exact source | WAIVED (owner, 2026-12-12) | The README and [layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/) results were measured on `main` at `c85cef5569` (release build, SQLite, harness layerfs-benchmark `adfa4f402`), not on the `v2.0.0` commit; their raw-evidence links were not checked for this record. `v2.0.0-rc.2` published no benchmark |
| The release tag resolves to the reviewed source tree | WAIVED (owner, 2026-12-12) | For `v2.0.0-rc.2` it passed: `git rev-parse v2.0.0-rc.2^{tree}` is `a59d47e61c81`, the tree of #869's reviewed head `88f2ad3b05`. `v2.0.0` points at `main` as it is, which includes commits pushed without a pull request; no review covers its whole tree |
| No S1 issue open against the release | WAIVED (owner, 2026-12-12) | On 2026-12-01 no open issue in this repository carries the `P0` label; the open issues were not triaged for this record |

## Owner waiver (2026-12-12)

The owner released 2.0.0 with every requirement above that is not PASS
waived, without running it. The waiver covers the `v2.0.0` tag only. It
records gates that were not met; it does not make any of them a pass, and it
claims nothing those gates would have shown.

- **Scope:** the workspace build and tests, formatting and Clippy, the SDK and
  CLI reference check, the schema and SQL manifest tests, the FUSE and
  container-runtime cells on each machine kind, the manual's re-check, the
  benchmark evidence links, the reviewed-tree check and the S1 triage.
- **Residual risk:** a failure any of these gates would have found can be in
  2.0.0. Each merged pull request was checked against its own base only, and
  CI is off on every branch (owner, 2026-12-02).
- **What still holds:** the [known limits](#known-limits) and the
  [limitations page](../../versioned/2.0.0/limitations.md); no power-loss
  guarantee is claimed.

## Known limits

The full list is the [limitations page](../../versioned/2.0.0/limitations.md).
The ones a user meets first:

- No power-loss guarantee (Normal profile ahead of its gate, above).
- `workspace exec` output arrives after the command ends; a stream over
  1 MiB is answered as its last 1 MiB plus the file that holds all of it.
- A cancelled call runs to its end on its native thread; a cancel a worker
  takes and never answers has no time limit.
- No Sandbox on Windows. Host mode is refused on Windows and as root;
  `--host --writeback` is refused on macOS.
- Backups of PostgreSQL Stores are not built (use PostgreSQL's own tools).
- Linux artifacts need glibc 2.39 or later; the npm packages are Linux x64
  only.
- Kernel writeback is opt-in and stays off by default.

## Production LOC

`tools/production_loc.py --detail` (the candidate's copy) on `v1.1.0` and on
the candidate tree. This is a source-size comparison, not a performance claim.

```text
Production LOC: 102,160 -> 250,668 (delta +148,508)
  core      38,241 ->  47,688 (+9,447)
  engine    43,936 -> 113,244 (+69,308)
  control   12,318 ->  77,785 (+65,467)
  api        7,665 ->  11,951 (+4,286)
  reference absent (retired R9c; last counted 65,417 at tree 498dd1917812)
  Method: tools/production_loc.py --detail on git archive of v1.1.0 (9f97a7ec95) and f766f5eb1a
```

The `v2.0.0-rc.2` tag adds only documentation and workflow triggers on top of
`f766f5eb1a`, so its production total is the same 250,668.

At `v2.0.0`, counted the same way on `v1.1.0` and the tagged tree:

```text
Production LOC: 102,160 -> 280,824 (delta +178,664)
  core      38,241 ->  49,547 (+11,306)
  engine    43,936 -> 126,553 (+82,617)
  control   12,318 ->  90,253 (+77,935)
  api        7,665 ->  14,471 (+6,806)
  reference absent (retired R9c; last counted 65,417 at tree 498dd1917812)
  Method: tools/production_loc.py on git archive of v1.1.0 (9f97a7ec95) and the v2.0.0 tree
```

The largest growth is PostgreSQL Store support in `layerfs-persistence`
(about 43,700 lines at the candidate) and the new control layer.

## Decisions at the tags

At `v2.0.0` (owner, 2026-12-12):

1. **Tag `v2.0.0`, a GitHub release marked Latest**, on `main` as it stands
   with this record.
2. **Source-only, as before.** No package, binary or image is published with
   the tag. On npm, `@layerfs/node` is still `2.0.0-rc.1` (built
   2026-11-08 from older source) and no 2.0 `@layerfs/cli` is published; the
   workspace's own version strings read `2.0.0`.
3. **Open requirements waived**, as [recorded above](#owner-waiver-2026-12-12).

At `v2.0.0-rc.2` (owner, 2026-12-02):

1. **Tag `v2.0.0-rc.2`, a GitHub pre-release** (owner, 2026-12-02). It does
   not take "Latest": that stays v1.1.0. `rc.1` was skipped because npm already
   holds `@layerfs/node@2.0.0-rc.1`, published 2026-11-08 from older source.
2. **Source-only.** No package, binary or image is published with the tag;
   the workspace's own version strings read `2.0.0`.
3. **No waivers.** The requirements above that are TO RUN, TO CHECK or
   PARTIAL were not met and are not waived: the pre-release was published
   with them open, and its release body says so. They stayed open until the
   owner waived them for 2.0.0.

## Still open

- The waived release requirements above have still not run on Linux or macOS
  at `v2.0.0` (CI is off on every branch, owner 2026-12-02, so nothing runs
  them automatically).
- Decide what 2.x publishes (npm `@layerfs/node` and `@layerfs/cli` for
  Linux x64 with glibc 2.39, a PyPI wheel, binaries on the release), and set
  the version strings to match.
- The plugin listings in `plugins/` still describe the 1.1.0 packages; they
  belong to their authors.
