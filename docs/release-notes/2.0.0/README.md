# LayerFS 2.0.0 (pre-release)

> **Status:** Release candidate for LayerFS 2.0.0, pre-release. Draft: not
> tagged, and the candidate is not merged into `main` yet. The candidate is
> branch `layerfs_v2_0_0` at `f766f5eb1a` (merge of #868, 2026-12-01). The tag
> name is an [open decision](#open-decisions-before-the-tag); this record says
> "the pre-release" until it is chosen. Every check below that says TO RUN has
> not been run for this candidate.

## What this pre-release is

LayerFS 2.0 is the work of
[#533](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/README.md)
and the call-surface-2-0 specification, plus everything merged into
`layerfs_v2_0_0` after v1.1.0: 2,465 commits from `v1.1.0` (`9f97a7ec95`,
2026-10-24) to the candidate. It is a new major version: it breaks 1.1.0 code,
homes and Stores on purpose, with no conversion (owner, 2026-11-19; no backward
compatibility in 2.0).

It is a **pre-release**: the [release requirements](#release-requirements)
are not all met, and the pre-release exists so that the merged 2.0 tree gets
its first installs from published packages and outside use before 2.0.0
itself. How to use it is the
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
| Stores | schema version 1 (SQLite `user_version` 16–18, 22–24) | **refused at open** (`SchemaVersion1`); nothing converts it. New Stores are schema version 3 (`user_version` 56–58, 62–64). Schema version 2, written by earlier 2.0 development builds, is refused with the fix `layerfs store upgrade <store>` ([store format](../../architecture/engine/store/README.md#format-upgrade)) |
| Store profile | Disposable (`synchronous=OFF`) | Normal (`synchronous=NORMAL`); no power-loss guarantee is claimed (below) |
| Backend facade, background processes, trace feed | `@layerfs/backend`, `process.*`, event streams | removed; `workspace.status`, doctors and `on_progress` remain |
| Platforms (`control/SUPPORT.json`) | Linux in-process; macOS and Windows through a worker | macOS: `macos-host` (NFS), `docker`, `apple-container`, `lima`. Linux: `linux-host`, `docker`. Windows: Store calls through a WSL2 worker, **no Sandbox** ("docker through WSL2 is not designed yet") |
| Attempts | one attempt, no replay | unchanged |

**Version matching.** The command, the Node addon, the Python module, the
daemon bundle and the Sandbox runtime image must all come from the same
pre-release build.

**Store profile.** Normal was enabled ahead of its safety and performance
gate (layerfs-project#155 §7.5, §7.6), which has not run; Store files written
outside SQLite (install, move, restore) are not synchronized. Use LayerFS for
agent work and its history, not as the only copy of data you cannot rebuild.
Durable: `NOT_RUN — disabled by owner until explicit reauthorization`.

## Verification evidence

| Evidence | Source | Covers the candidate? |
| --- | --- | --- |
| #533 step-19 terminal pass: the twelve cells 12/12 on all seven machine kinds of that time and two Linux rows, on one Mac, debug builds; R2, Windows and Durable NOT_RUN ([record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/TERMINAL-PASS.md)) | `6837bcfce2`, 2026-11-02 | **No.** It predates PostgreSQL attach, GC, the Normal profile, the #838 restructure, host mode and the FUSE changes, and three of its machine kinds are removed |
| 2.0.0 interface report ([report](../../general/interface-report-2.0.0.md)) and artifact qualification ([report](../../general/artifact-qualification-2.0.0.md)) | merge of #584 and later, early November | **No.** Dated records; some of their gaps are fixed since |
| Per-PR checks, recorded in each pull request | each PR's head | Partly: each covers its own change at its own base |
| GitHub Actions lanes | none | **No.** No lane ran on `layerfs_v2_0_0` (CI ran only for `main`, owner 2026-11-16 and 2026-11-24), and CI is off on every branch since 2026-12-02: a lane runs only when started by hand |

## Release requirements

From the [release policy](../../general/release-policy.md#release-requirements).
Each item not PASS needs a fix and a rerun, or an owner waiver recorded here
before the tag. A waiver records a gate that was not met; it does not make it
a pass.

| Requirement | Status | Notes |
| --- | --- | --- |
| The workspace builds and all tests pass | TO RUN | Build with `--no-run`, then each package within the 120 s ceiling, on Linux and macOS; the Linux FUSE mount binaries; the Node, Python and MCP suites under `api/` (CI runs none of them) |
| Formatting, warning-denying Clippy and `git diff --check` | TO RUN | `cargo +1.85.1 fmt --all -- --check`, `clippy --locked --all-targets -- -D warnings`, Ruff for `tools/` |
| The public SDK and CLI reference match the exported surface | TO RUN | `node api/scripts/coverage-doc.mjs --check`; `api/README.md` lists fewer calls than the table (it lacks at least `store.upgrade`, `store.repair_mount_holders` and `workspace.changes`) |
| The SQLite schema and static SQL manifest pass their structural tests | TO RUN | `layerfs-persistence` tests; `tools/store_format.py verify-hashes` |
| Supported FUSE and container-runtime gates pass on a capable host | TO RUN | The twelve cells on every remaining machine kind (`macos-host`, `linux-host`, `docker`, `apple-container`, `lima`) at the candidate |
| The versioned manual and limitations are complete | PARTIAL | [docs/versioned/2.0.0](../../versioned/2.0.0/README.md) exists. Its pages say "Proposal", say nothing is published (npm holds `@layerfs/node@2.0.0-rc.1`), and the limitations page describes the step-19 pass of 2026-11-02 |
| Every published benchmark links raw evidence and the exact source | Not applicable | This pre-release publishes no benchmark. The README results are 1.0.0's, measured at `e5c7aaae05` with the Disposable profile |
| The release tag resolves to the reviewed source tree | After tagging | The GitHub release body records `git rev-parse <tag>^{tree}` against the merge into `main` |
| No S1 issue open against the release | TO CHECK | On 2026-12-01 no open issue in this repository carries the `P0` label; 56 issues are open and were not triaged for this record |

## Known limits

The full list is the [limitations page](../../versioned/2.0.0/limitations.md).
The ones a pre-release user meets first:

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

The largest growth is PostgreSQL Store support in `layerfs-persistence`
(about 43,700 lines at the candidate) and the new control layer.

## Open decisions before the tag

1. **The tag name.** npm already holds `@layerfs/node@2.0.0-rc.1`, published
   2026-11-08 from older source, so a tag `v2.0.0-rc.1` would not match it.
   The next prerelease that publishes packages needs a new identifier (for
   example `v2.0.0-rc.2`), with the Cargo, Python and npm versions set to it.
2. **What is published.** `@layerfs/node` and `@layerfs/cli` on npm (Linux
   x64, glibc 2.39), the Python wheel on PyPI (not published yet), the native
   binary on the GitHub release, or a source-only pre-release as 1.1.0 was.
3. **Waivers** for each requirement above that is not PASS at the tag.

## Before the tag

- Merge `layerfs_v2_0_0` into `main`: #869 carries it, with a merge of
  `main` that keeps this tree (`git merge -s ours`), because `main`'s five
  extra commits (the README note pointing at `layerfs_v2_0_0`, CI for `main`
  only, the lessons pointer) are covered or replaced here. CI is off on every
  branch (owner, 2026-12-02).
- The root README is updated for the pre-release (badges, status, what's new,
  a 2.0 quickstart, the 1.0.0 results labelled as such). Point its badge at the
  GitHub release once the tag exists. The [documentation index](../../README.md)
  links this record.
- Bring the manual's banners and its "nothing published" and step-19 lines up
  to date, and the family table in `api/README.md`.
- Run the requirements above at the merge commit and fill in their status.
- Write the GitHub release body from [github-release.md](github-release.md).
