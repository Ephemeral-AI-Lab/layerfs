# LayerFS v2.0.0 — Ephemeral Workspaces, durable shared history

> **Status:** Released for LayerFS 2.0.0 as the GitHub release
> [`v2.0.0`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0):
> the body as published on 2026-12-12. Everything below the rule is the body;
> GitHub shows the title above it. The body of the earlier pre-release
> `v2.0.0-rc.2` (2026-12-01) is in this file's history.

---

LayerFS 2.0 runs your agents' Workspaces on your host, in Docker, or in Apple container and Lima VMs; keeps their history in SQLite or PostgreSQL; compacts it; and backs it up to Cloudflare R2 or MinIO, all through one call table in the native `layerfs` command, Node, Python and MCP.

> **2.0 is a new major version, and it breaks 1.1.0 code, homes and Stores.** Nothing is converted: a 1.1.0 home is refused with a fix, and a 1.x Store is refused at open. The release gates were waived by the owner, not run; see [verification](#verification).

## What's new since v1.1.0

- **Machines: your host, Docker, Apple container and Lima.** Sandboxes run on this host with no VM, in Docker, or in Apple container and Lima VMs that LayerFS creates, starts and stops by name, each with its own CPUs, memory and disk (macOS). Firecracker, Microsandbox and SSH machines are removed.
- **A control plane with no server.** Machines, Stores, projects, Sandboxes and backups are records in one home, and every call routes itself from them: Store calls in your process or the right machine's worker, Workspace calls to the right daemon, started when a call needs them.
- **Two Store backends: SQLite and PostgreSQL.** One file opened in-process, or one shared database every attached machine works on, with a Workspace Commit in 3 round trips instead of 54.
- **Compaction.** `store compact` rebuilds a Store from its live history and gives back its dead bytes, on both backends, in bounded memory, without changing the Store format.
- **Backups to Cloudflare R2 and MinIO.** Back up a SQLite Store from whichever machine holds it and restore it on this host, verified before install.
- **Host mode.** `layerfs workspace mount <project> <branch> --host` mounts a full writable Workspace on this host as you: loopback NFS on macOS, FUSE on Linux.
- **Sandboxes as named environments**, bound to no project, with CPU, memory and pids per Workspace, `workspace cancel`, and a network of their own outside `macos-host`.
- **One call table, every language.** 85 calls in ten families, the same in the `layerfs` command, Node, the new Python package and MCP. Projects are `<store>/<project>`; a refusal comes with its fix where there is one; six doctors check a home without changing it.
- **Normal profile.** SQLite Stores open with WAL and `synchronous=NORMAL`; FUSE kernel writeback can be turned on per mount (`--writeback`).
- **`store upgrade`** converts Stores from earlier 2.0 development builds; 1.x Stores are refused.

## Compatibility

- **Code.** `@layerfs/agent`, `@layerfs/backend` and `@layerfs/runtime` are gone; old call names are refused with no alias. The [migration guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/versioned/2.0.0/migration.md) maps every package, constructor and call.
- **Homes.** A 1.1.0 home is not converted; move it aside and run `layerfs home init`.
- **Stores.** 1.x Stores are refused; nothing converts them.
- **Platforms.** macOS and Linux run Sandboxes. Windows runs Store calls through a WSL2 worker and has no Sandbox yet.
- **Durability.** The Normal profile was enabled before its safety gate ran, so no power-loss guarantee is claimed. Use LayerFS for agent work and its history, not as the only copy of data you cannot rebuild.
- **Version matching.** The command, the Node addon, the Python module, the daemon bundle and the Sandbox image must come from this release.

## Verification

The owner released 2.0.0 with the open release gates **waived, not run** (2026-12-12). A waiver records a gate that was not met; it is not a pass.

- **Tag:** `v2.0.0` points at `main` on 2026-12-12, which follows the pre-release `v2.0.0-rc.2` (`ae1fa30241`) with the work merged since.
- **Not run on this commit:**
  - the full build and test pass, Clippy and the Linux FUSE mount tests
  - the Node, Python and MCP suites
  - the Sandbox cells on each machine kind
- **CI** is off on every branch (owner, 2026-12-02), so no CI lane ran either.
- **Earlier evidence:**
  - Each merged pull request was checked against its own base.
  - The #533 terminal pass (2026-11-02, debug builds, one Mac) passed the twelve cells on every machine kind of that time. It predates most of 2.0, including PostgreSQL attach, compaction, host mode and the FUSE changes.
- **Source-only:** no package is published with this tag; [install](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/install/README.md) builds it from source. `@layerfs/node@2.0.0-rc.1` on npm was built from older source (2026-11-08). The workspace's own version strings read `2.0.0`.

The [release record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/release-notes/2.0.0/README.md#release-requirements) lists each requirement, its status and the owner waiver.

## Results

Measured on `main` at `c85cef5569` before the tag (release build, SQLite Store, one sample per row); every suite and how it was measured is on [layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/).

- **Storage:** 10 projects' `node_modules` in 166 MB vs 4.98 GB, 30.1× smaller than whole-file copies.
- **Lifecycle:** mount in 51.1 ms at 1,000 Branches; 1,000× the Branches, at most 1.6× the time.
- **Standard tools:** fio 1M write 421 MiB/s · mdtest create 4,490 ops/s · smallfile create 6,785 files/s.

## Links

- [2.0.0 manual](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/versioned/2.0.0/README.md) and its [limitations](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/versioned/2.0.0/limitations.md)
- [Release record](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/release-notes/2.0.0/README.md), with the checks, the waiver and open items
- [Install](https://github.com/Ephemeral-AI-Lab/layerfs/blob/v2.0.0/docs/install/README.md) from source on macOS, Linux and Windows (WSL2)
- [Docs](https://layerfs.ai/docs/) on layerfs.ai
- Community: [Discord](https://discord.gg/8mmAMCDc2)
