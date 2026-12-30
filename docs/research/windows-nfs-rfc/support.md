# Windows NFS Workspace: support baseline

> **Status:** Research; informative and not a product contract.

The [machine support table](../../architecture/control/machines/platforms.md#support-table-supportrs)
and its [generated JSON](../../../control/SUPPORT.json) describe source routing,
not which artifacts ship or which runtime checks passed. The cited support and
release documents do not define platform tiers or a Windows GA commitment.
The comparison is to a first-class native host Workspace within a declared
scope, not WSL2 access or full platform equivalence. No build or live mount
was run for this note.

## Current routes and evidence

| Route | Documented offering and source contract | Public execution evidence |
| --- | --- | --- |
| macOS host | Native CLI and matching daemon. Ordinary `--host` uses the system NFSv3 client over loopback TCP; the `macos-host` Sandbox backend is separately `process`. See [NFS mount](../../architecture/engine/kernel-routes/nfs.md#mount-mountrs-daemon-exportrs) and [host mode](../../architecture/api/sdk/workspace.md#workspacemount). | The [2.0.0 quickstart](../../versioned/2.0.0/quickstart.md) records host-mode runs on macOS arm64 at `c0df3f4046` (rerun `2855e15c4b`), not qualification of the 2.0.1 artifacts. |
| Linux host | Native CLI; [install guide](../../install/README.md#what-you-need) calls for the matching sealed Linux bundle for host mounts. Ordinary `--host` uses `fuse-user` via `fusermount3`; root `namespaces` Sandboxes use the distinct [FUSE route](../../architecture/engine/kernel-routes/fuse.md). | The [2.0.1 record](../../release-notes/2.0.1/README.md#what-was-tested) reports Linux arm64 build and quick, slow (turn 1 of 5) and mount checks, with failures/setup gaps and unrun cells, including the macOS and x86_64 suites. |
| Windows via WSL2 | Linux binaries, `linux-host`, and Linux FUSE inside the distro. Home, SQLite Store and mount target stay on the Linux filesystem, not `/mnt/c` (9p). Windows apps can reach an opt-in guest mount via `\\wsl.localhost` and Linux `--allow-other` with `user_allow_other` configured; the Linux daemon still serves it. See the [WSL2 guide](../../install/windows-wsl2.md#opening-a-host-mount-from-windows-programs). | The guide [records](../../install/windows-wsl2.md#what-was-tested) non-root lifecycle and root namespace tests at `11ab049e0` on Ubuntu 22.04 x86_64 under WSL2; Docker and Node were `NOT_RUN` in that run. The [2.0.1 release](../../release-notes/2.0.1/github-release.md) announces Windows-app access through WSL2, not native NFS evidence. |
| Native Windows | No native product binary or host Machine; Windows `host` has null backend/kernel. `sqlite: worker` and PostgreSQL `store_calls: in_process` describe table routes, not usable native Store or mount paths. [Built-in names](../../../control/crates/layerfs-home/src/names.rs) and the [released limitations](../../versioned/2.0.0/limitations.md#not-verified) corroborate the boundary. | No native Windows qualification in these records, read-only or writable. |

The data-plane boundaries differ. [Linux host FUSE](../../architecture/api/sdk/workspace.md#workspacemount)
admits only the mounting UID by default; opt-in `--allow-other` admits other
identities under Linux permission checks. [macOS NFS](../../architecture/engine/kernel-routes/nfs.md#who-can-reach-an-export)
admits a loopback client by an unadvertised per-mount export path; that path
does not identify or authenticate the local user.

## What the comparison covers

- **Store and Branch entry.** The Unix [quickstart](../../versioned/2.0.0/quickstart.md)
  starts with `home init`, local SQLite `store create`, `project init`, and
  `branch fork`. The [Store guard](../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs)
  requires one kernel and private, supported local storage (APFS/HFS on macOS;
  ext4/xfs/btrfs on Linux; see the [install limits](../../install/README.md#troubleshooting)).
  With no in-process Machine, Windows has no default SQLite placement;
  `store move` and `backup restore` are refused in the
  [current call map](../../architecture/control/README.md#where-each-call-runs).
  A comparable native route would let a clean official install create/import
  or safely open an eligible local Store and obtain a mountable non-main Branch
  through public calls. A seeded fixture or a Store opened through WSL2 is not
  that path. Store kind, filesystem, placement and format refusals need an
  explicit boundary; the current guard does not qualify Windows local storage.
- **Ordinary Workspace lifecycle.** [Workspace calls](../../architecture/api/sdk/workspace.md)
  expose a complete writable Branch view with no whole-tree copy on mount.
  Any permitted native process can use the mount without `workspace exec`;
  the [engine guide](../../../engine/AGENTS.md#filesystem-access-and-execution-ownership)
  calls for evidence from a process launched outside Exec, through Commit and
  fresh mount. The comparison includes mounting with a matching native daemon,
  ordinary read/write and namespace changes, list/status/changes/doctor, Commit
  and remount, `Busy`/`Dirty`, explicit discard/force, stale-daemon cleanup and
  uncertain outcomes without replay. Recovery preserves published history; it
  does not promise to recover an ephemeral overlay after daemon loss. The
  [host execution tests](../../../api/crates/layerfs-api/tests/sandbox/host_mode.rs#L232-L285)
  and [host cancellation tests](../../../api/crates/layerfs-api/tests/sandbox/exec_background.rs#L154-L240)
  show the public `workspace.exec` and `workspace.cancel` paths separately from
  external application access. Compare their host behavior, not the host shell
  or OS process-control mechanism.
- **Scope differences.** Linux FUSE `--writeback` and host `--allow-other`,
  [macOS AppleDouble](../../architecture/engine/kernel-routes/nfs.md#appledouble-files-apple_doublers-apple_doubleeditrs-apple_doubleindexrs-apple_doublereclaimrs-apple_double_codecrs-apple_double_spillrs)
  and OS-specific mount/locking behavior are not common backend mechanisms.
  An explicit Windows matrix can disclose OS/client/CPU and filesystem
  differences (for example names, links, permissions and cache behavior)
  without treating common writes, Commit or recovery as optional. A host
  Workspace does not establish broader parity: native Machine and worker
  lifecycle, separate Sandbox execution, other Store kinds such as PostgreSQL,
  transfer and backup/restore, bindings and provider-specific backends are
  separate cells. The [platform table](../../architecture/control/machines/platforms.md#support-table-supportrs)
  already limits Docker routes, Apple Container and Lima by host.

## Release and regression comparison

[v2.0.1](../../release-notes/2.0.1/README.md) ships macOS/Linux x86_64 and arm64
prebuilts, not native Windows artifacts or npm packages. The [installer](../../install/README.md#install-a-release)
verifies checksums and runs `layerfs --version` before switching builds,
retains older builds for running machines and keeps user data on uninstall.
The [release policy](../../policy/release-policy.md#release-requirements)
requires builds/tests, format/Clippy/diff checks, matching public reference,
SQLite structural checks, capable-host FUSE/container-runtime gates, versioned
limits, source-pinned evidence for any benchmark, a reviewed release tag and
no open S1. Packaging or a nightly build is not a pass.

[Local test policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/43945559dc2b85749812ae59916b4fac4ec44c1e/docs/develop/test-speed.md#1-two-kinds-of-run) runs quick
checks on every change and slow and mount selections on new `main` and for
relevant pre-merge changes, without CI gating. [Review policy](../../policy/code-review.md#evidence-the-author-reports)
requires affected Linux `/dev/fuse` proof for P1 NFS and related changes. The
[NFS export tests](../../../engine/crates/layerfs-nfs/tests/export/main.rs) and
[live host API tests](../../../api/crates/layerfs-api/tests/sandbox/host_mode.rs)
are different checks; the latter report `NOT_RUN` without a live build.
A comparable Windows offering would add a maintained real-Windows-client
and public-artifact regression selection on each advertised configuration:
clean install, compatible upgrade/refusal, lifecycle and failure/recovery at
an exact build identity, with skipped cells recorded and existing Unix gates
kept. That is a comparison target, not an existing Windows gate.
