# LayerFS documentation

> **Status:** Current documentation entry point; LayerFS 2.0 is out as `v2.0.2`.

## LayerFS 2.0 (`v2.0.2`)

- [2.0.2 release record](release-notes/2.0.2/README.md): fewer Workspace
  states, speed on PostgreSQL, compatibility and known problems
- [2.0.1 release record](release-notes/2.0.1/README.md): what changed since
  2.0.0, the PostgreSQL Store upgrade, checks and known problems
- [2.0.0 release record](release-notes/2.0.0/README.md): what changed since
  1.1.0, compatibility, checks and what is still open; the
  [GitHub release](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0)
- [Install](install/README.md): install and check LayerFS on macOS, Linux and Windows (WSL2)
- [LayerFS vs Cloudflare Computer](cloudflare-computer.md) compares 20 workloads, including concurrent edits, branch storage and recovery.
- [Prior art](prior-art.md): what LayerFS shares with overlayfs, Btrfs, Git worktrees and others, and where it differs
- [2.0.0 manual](versioned/2.0.0/README.md): one home, machines and Stores, one call table
- [The API packages](../api/README.md): the `layerfs` command, `@layerfs/node` and the MCP server
- [Architecture](architecture/README.md): how 2.0 is built, one page per
  component in core, engine, control and api, plus flows across them
- [Lessons](lesson/README.md): short rules learned in merged work, by category
- [Recursive development](../skills/develop-in-layerfs/SKILL.md): building projects inside
  LayerFS (LayerFS itself included), a skill with measured examples
- [Contributing from LayerFS](../skills/contribute-to-layerfs/SKILL.md): issues and pull requests
  developed inside LayerFS, with evidence generated from the call log
- [Use case: Quarry v4](use_case/quarry_v4/README.md): eleven agents build a SQLite-compatible engine inside LayerFS; storage, workflow and speed, measured
- [Use case: LayerFS in LayerFS since December 2](use_case/layerfs_in_layerfs_since_dec2/README.md): ten days of developing LayerFS inside itself, with a source Store and a build Store; storage, measured
- [Use case: the LayerFS lab after its reset](use_case/layerfs_lab_reset_dec13/README.md): one day on two PostgreSQL Stores; the kept Rust build, its cost and compactions, and seven contributor pull requests gated inside LayerFS
- [Work order](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/README.md) and [decisions](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/DECISIONS.md)

## LayerFS 1.1.0

- [Release record, compatibility and the owner waiver](release-notes/1.1.0/README.md)
- JavaScript packages wiki and how-to guides: `api/README.md` and `api/docs/` at the
  [v1.1.0 tag](https://github.com/Ephemeral-AI-Lab/layerfs/tree/v1.1.0/api) (replaced in 2.0)

## Use LayerFS v0.1.7

- [Manual](versioned/0.1.7/README.md)
- [SDK and terminal UI guide](versioned/0.1.7/sdk-and-ui.md)
- [SDK reference](versioned/0.1.7/sdk-reference.md)
- [Release record, compatibility and waivers](release-notes/0.1.7/README.md)
- Next: [LayerFS 1.0.0 plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/1.0/README.md) (archived; see [removed roadmap](#removed-roadmap-and-raw-evidence))

## Historical LayerFS 0.1.6

- [Manual](versioned/0.1.6/README.md)
- [Quickstart](versioned/0.1.6/quickstart.md)
- [CLI reference](versioned/0.1.6/cli.md)
- [Rust SDK reference](versioned/0.1.6/sdk.md)
- [Container runtime](versioned/0.1.6/container-runtime.md)
- [Release record and accepted limitations](release-notes/0.1.6/README.md)
- [Owner acceptance, waivers and issue disposition](release-notes/0.1.6/acceptance.md)
- [Sandbox-local state and unchanged Store format](versioned/0.1.6/storage-format.md)
- [Honest limitations](versioned/0.1.6/limitations.md)
- [Every measured v0.1.6 selection](release-notes/0.1.6/benchmark-closeout.md)

## Historical LayerFS 0.1.5

- [Manual](versioned/0.1.5/README.md)
- [Release record](release-notes/0.1.5/README.md)
- [Every v0.1.5 benchmark family and case](release-notes/0.1.5/benchmark-closeout.md)

## Historical LayerFS 0.1.4

- [Manual](versioned/0.1.4/README.md)
- [Release record](release-notes/0.1.4/README.md)
- [Every v0.1.4 benchmark family and case](release-notes/0.1.4/benchmark-closeout.md)

## Historical LayerFS 0.1.3

- [Manual](versioned/0.1.3/README.md)
- [Quickstart](versioned/0.1.3/quickstart.md)
- [Product specification](versioned/0.1.3/specification.md)
- [CLI reference](versioned/0.1.3/cli.md)
- [Rust SDK reference](versioned/0.1.3/sdk.md)
- [Container runtime](versioned/0.1.3/container-runtime.md)
- [Storage format](versioned/0.1.3/storage-format.md)
- [Limitations](versioned/0.1.3/limitations.md)
- [Release record](release-notes/0.1.3/README.md)

## Plan and build

- [Roadmap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/README.md), [0.1.1 history](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/0.1.1/README.md), [0.1.3 completed checkpoint](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/0.1.3/README.md) and [0.1.x development](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/0.1/development.md): archived, see [removed roadmap](#removed-roadmap-and-raw-evidence)
- [Complete cluster-two implementation plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/IMPLEMENTATION-PLAN-S7-S13-20261007.md): current S7–S13 ordering, iterative exits, optimization decisions, FUSE experiment readiness and expected source structure
- [Cluster-two performance acceptance](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PERFORMANCE-ACCEPTANCE-S7-S12-20261007.md): existing numerical gates, required work/resource bounds, prospective registration and retained failures
- [Historical S7–S9 continuation prompt](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/HANDOFF-S7-S9.md): retained source and stopping-boundary context; use the complete plan for current remaining-work ordering
## Use and set up

- [Install](install/README.md), [Windows with WSL2](install/windows-wsl2.md): build and check LayerFS; WSL2 prerequisites, host-mode FUSE, root `namespaces` Sandboxes, limits and troubleshooting
- [Back up a Store to MinIO or Cloudflare R2](install/backups-minio-r2.md): tested setup, commands, limits, permissions, troubleshooting and cleanup
- [SQLite in macOS NFS Workspaces](install/sqlite-on-network-filesystems.md): imported WAL databases, local conversion and cache placement
- [Core concepts](concepts.md) and [prior art](prior-art.md)
- [Plugin listings](plugins/README.md): how a plugin built on LayerFS is listed in `plugins/<plugin-id>/`, with the template to copy and the checker

## Policies

- [Code review and triage policy](policy/code-review.md): PR tiers P0–P3, gate risks, evidence, issue priority and labels
- [Architecture doc updates](policy/architecture-doc-update.md)
- [Measurement workflow](policy/agent-measurement-policy.md), [benchmark rules](policy/benchmark_rules.md) and the [benchmark report template](policy/benchmark_agent_report.md)
- [Release policy](policy/release-policy.md)
- [Documentation policy](policy/documentation-policy.md)

## Develop LayerFS

- [Cluster-one handbook](develop/cluster_one_handbook.md) and [CAS/CDC/delta handbook](develop/cas_cdc_deltaencoding_handbook.md): the core algorithms with engine Persistence and Project Init
- [Optimization](develop/optimization.md): the binding performance-engineering rules, the working procedure (diagnostic groups, counters, scaling checks, candidate list) and the per-iteration checklist
- [Test speed-ups](develop/test-speed.md): loop runs scoped to the diff, the full run once at final identity, grouped test commands and warm caches
- [Development workspace cleanup](develop/cleanup.md): ownership checks, verified recovery, evidence retention, and disk-space reporting
- [Publishing the LayerFS packages to npm](develop/npm-release.md): `@layerfs/node` and `@layerfs/cli`: release build, tarball checks, the first prerelease, verification and rollback

## Explore

- [Research and historical design material](research/README.md)
- Archived design notes, readable at commit `9df2eabf67`: [Sandbox cache design](https://github.com/Ephemeral-AI-Lab/layerfs/blob/9df2eabf674974ddf6ffe3643d9235158493f17b/docs/general/sandbox-cache-design.md), [Workspace filesystem view](https://github.com/Ephemeral-AI-Lab/layerfs/blob/9df2eabf674974ddf6ffe3643d9235158493f17b/docs/general/workspace-filesystem-view.md), [Workspace symlink hard links](https://github.com/Ephemeral-AI-Lab/layerfs/blob/9df2eabf674974ddf6ffe3643d9235158493f17b/docs/general/symlink-hardlinks.md)

The directory classes are deliberately small:

```text
versioned/    immutable released manuals
architecture/ maintained design reference, one page per component
install/      install guide and setup notes
policy/       binding rules: review, measurement, release, documentation
develop/      how to work on LayerFS itself
lesson/       short rules learned in merged work
plugins/      the plugin listing guide, its template and checker
research/     informative studies and historical design material
assets/       images used by maintained documentation
```

Release announcements, proof, artifacts, limitations, and performance evidence
remain under [`docs/release-notes/`](release-notes/).

## Removed core/docs

Issue #671 removed all of `core/docs/` from the tree: issue records and their
receipts, the numbered architecture papers, benchmark notes, the old API
notes and proposals. The maintained design reference is
[`docs/architecture/`](architecture/README.md); the fuser patch decision
records remain at [the pre-fork dependency snapshot](https://github.com/Ephemeral-AI-Lab/layerfs/tree/8cfb6e273470d0bb2a4ec5a9256fcf4972441eb5/engine/patches/fuser-0.18.0/records/).
The current [FUSE dependency](architecture/engine/kernel-routes/fuse.md#fuser-git-dependency)
is a pinned Git fork; the local vendor and patch mechanism have been removed.
Nothing was rewritten in history. Every removed file is at commit
[`af2ad92bce`](https://github.com/Ephemeral-AI-Lab/layerfs/tree/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs),
and links that pointed into it now use pinned URLs at that commit.

## Removed roadmap and raw evidence

Issue #398 (2026-10-22) removed from `main`, to cut the checkout size:

- all of `docs/roadmap/` (plans, release checklists, proposals, development
  guides, dated checkpoints and the 0.1.x evidence campaigns);
- raw run output (`.json`, `.jsonl`, `.stderr`, `.stdout`, `.log`, `.txt`,
  `.csv`, `.tsv`, `.gz`, `.sqlite`) under `core/docs/issues/`,
  `core/docs/architecture/proposal/` and `core/docs/api/evidence/`. Their `.md`
  records, scripts, patches and checksum files remain. Issue #352's records and
  the three files `benchmark/fs-bench-pro` reads were kept.

Nothing was rewritten in history. Every removed file is at commit
[`792715f00a`](https://github.com/Ephemeral-AI-Lab/layerfs/tree/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap),
also tagged `docs-raw-sqlite-final`. Older documents that link into the removed
paths resolve there. To restore a file or directory locally:

```bash
git restore --source=792715f00a -- <path>
```
