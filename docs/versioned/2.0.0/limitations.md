# Limitations

> **Status:** Released for LayerFS 2.0.0 (GitHub release
> [`v2.0.0`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0), source-only).

Firecracker, Microsandbox and SSH machines were removed in 2.0 (owner,
2026-11-08); their code is gone. A record of one that a home still holds
shows in `machine list` and `machine get` as `state: "unsupported"` with
the reason (``platform `ssh` was removed in LayerFS 2.0``, or the same for
`firecracker` or `microsandbox`). Every other call on it is `Unsupported`
with that reason. `machine remove` removes the record only; nothing on its
host is touched, so remove a microsandbox VM yourself with
`msb remove --force <vm>` and `msb volume remove <vm>-data`, and a
firecracker microVM's files from its Lima host. See
[machines](machines-and-stores.md#removed-platforms-firecracker-microsandbox-and-ssh)
and [removed platforms](../../architecture/control/machines/platforms.md#removed-platforms-removed_platformsrs).

Part of the [2.0.0 manual](README.md). This page lists what is not built,
what the code refuses as `Unsupported`, and what was not verified on branch
`issue533-v2`. Sources: the "Implementation choices" of
[DECISIONS.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/DECISIONS.md), the refusals in
`engine/crates/layerfs-api/src/`, the step commits' checks, and the runs
for this manual.

## Release state

- 2.0.0 is out as the GitHub release `v2.0.0`, source-only; its open
  release requirements were waived by the owner, not run
  ([release record](../../release-notes/2.0.0/README.md)). It follows the
  pre-release `v2.0.0-rc.2` (2026-12-01). No package is
  published from it to npm, PyPI or crates.io; `@layerfs/node@2.0.0-rc.1` on
  npm was built from older source (2026-11-08).
- The work order's terminal pass (step 19, 2026-11-02, debug builds, one Mac)
  passed the twelve cells on all seven machine kinds of that time and on two
  Linux rows; R2, Windows and Durable were `NOT_RUN`. It predates most of 2.0
  and does not cover `v2.0.0`; Firecracker, Microsandbox and SSH were
  removed afterwards (2026-11-08). See
  [TERMINAL-PASS.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/TERMINAL-PASS.md).
- The workspace's Cargo version is `2.0.0` (since `085376a7a8`), as is
  the Python wheel; the Node package is `2.0.0-rc.1` for its first npm
  prerelease. There is no bundle or daemon cache
  place: a build holds its sealed bundle in `bundle/linux-<arch>/` beside
  its `bin/`.
- Every sqlite Store opens with WAL and `synchronous=NORMAL` (owner,
  2026-11-17), ahead of its safety and performance gate, which has not run:
  no power-loss guarantee is claimed. Files written outside SQLite (install,
  move, restore, snapshot) are not synchronized. Durable execution is
  `NOT_RUN — disabled by owner until explicit reauthorization`.
- Every call is one attempt. There is no retry, busy handler or replay.

## Not built (refused as `Unsupported`)

| What | Refusal |
| --- | --- |
| A machine, Sandbox or Store call on a removed platform's record (`firecracker`, `ssh`, `microsandbox`) | ``platform `<name>` was removed in LayerFS 2.0``; only `machine list`, `machine get` and `machine remove` (forgets the record) answer |
| A Sandbox on a platform and Store kind the support table refuses (`layerfs home get --with platforms`, `control/SUPPORT.json`): docker on Windows | the table's reason, word for word, such as "docker through WSL2 is not designed yet" |
| A Sandbox on a machine other than its sqlite Store's | names the Store's machine; `store move` moves the Store |
| `backup restore` over a Store that is not on the machine whose calls run in this process (`macos-host` on macOS and `linux-host` on Linux) | `store move <store> macos-host` first |
| `store create` without `--machine`, `store move` or `backup restore` on a host where no machine's calls run in this process (Windows) | `Unsupported`; no other machine is chosen |
| Resizing a VM with `machine update` | "not built yet; nothing was changed" (`InUse` first if Sandboxes run on it) |
| Creating a machine without the sealed Linux bundle | names the expected folder in `detail.missing` (`bundle:<folder>`); fetching the bundle into the cache is not built, a build places it |
| A machine kind whose tool is missing | `detail.missing`, such as `tool:limactl` |
| `machine` calls in a build without the `machine` feature (the guest worker's build) | names the #533 step |
| A `linux-host` Sandbox started by a non-root user | namespaces need root for FUSE; host mode (`workspace mount --host`) mounts as a non-root user through the setuid `fusermount3` instead |
| Host mode (`workspace mount --host`) on Windows or as root, and `--host --writeback` on macOS (NFS) | `Unsupported`, before any effect |
| A Store made without the acquisition tables projects are added through | LayerFS adds no tables to an existing Store |
| A folder that is not a LayerFS 2.0 home (a `layerfs.json` of another layout, or stray files and no `layerfs.json`) | not converted or written (owner, 2026-11-19); fix `mv <home> <home>.old && layerfs home init` |
| A real home whose data is there but whose `layerfs.json` is missing | not empty and not foreign: `Unsupported` with fix `layerfs home init --adopt`, which writes the marker and never moves or rewrites the data (layerfs-project#752, c6). An older backup's full `layerfs-exported-from` will not match the adopted id |
| A machine's data disk whose content is a worker's root | not a home: `Unsupported`, fix `unset LAYERFS_HOME`; never moved or initialized (layerfs-project#752, c5) |

Also not built:

- **Backups of PostgreSQL Stores** (`InvalidInput`: use PostgreSQL's own
  tools).
- **1.1.0's `local_folder` backup provider.** A 1.1.0 home's
  `local_folder` remote is kept only in `log/1.1.0/remotes`.
- **A live output stream for `workspace exec`.** Output reaches the
  answer, the `stdout` and `stderr` functions, `stream: true` and
  `--stream` after the command ends. A stream over 1 MiB is answered as its
  last 1 MiB, with the file that holds all of it (`stdout_file`,
  `stderr_file`, read with `sandbox files`; `workspace unmount` deletes it).
- **Cancelling a call.** `layerfs.aio` stops calling a cancelled call's
  functions, but the native call runs to its end on its thread; read the
  state again after a cancel.
- **A cancel that a worker takes and never answers has no time limit.**
  `workspace cancel` (and an unmount or `sandbox remove --force` that cancels first)
  waits for the worker's answer until its connection closes, then answers
  `unknown` and keeps the command's record; there is no operation timeout.
- **A cancel before a command starts, on a Sandbox this host reaches
  directly.** It answers `cancelled` (`SIGKILL`) at once; the exec's own
  process ends the command in the worker as it starts, in one attempt.
  If the worker cannot be reached for that one attempt, the command runs
  on although the cancel answered `cancelled`; cancel it again by its id.
- **A command's children on macOS `macos-host`.** `workspace cancel` ends
  the command's process group; a child that starts its own session
  (`setsid`) is not in it and keeps running. On Linux every command has its
  own cgroup and nothing it starts escapes.
- **`workspace cancel` on a Linux Docker Engine** was not run for this
  manual (no such host; layerfs-project#114). The docker machine on Docker
  Desktop (macOS) and `macos-host` were.
- **`backup list` of a Store not on the host machine.** Its heads are read on
  the host machine only, so its state is `unknown` with a `reason`; reading heads
  through the machine's worker is not built.
- **Background processes, operator and diagnostic calls, and the trace
  subscription** of 1.1.0's `@layerfs/backend` (O25, O26). Trace files
  under `trace/` are the feed.
- **An MCP server's HTTP transport, authentication and remote clients.** The
  private `@layerfs/mcp` package is a local stdio server over the Node package
  ([MCP](../../architecture/api/front-ends/mcp.md)); it needs the built addon,
  runs as the user who launched it and is not published. MCP was dropped from
  2.0 by O32 and reinstated by the assignee's instruction of 2026-11-07, to be
  confirmed by the maintainers. Folder scope remains a client option.
- **Moving a Sandbox's own state.** Daemon keys and mounts stay under the
  project's folder, as in 1.1.0; only the 2.0 record is under
  `machine/<machine>/sandbox/<name>/`.
- **Per-call `--text` layouts.** `--text` is one generic readable form.
- **macOS APFSX Workspace virtual disk capacity (`64 GiB`).** Each macOS APFSX
  Workspace mounts a sparse virtual volume with a `64 GiB` virtual cap by
  default (`16 GiB` only on older cached root images under
  `<machine>/apfs-cache/roots/`; legacy `< 64 GiB` `template-16k.raw` is
  skipped during pre-staging and auto-upgraded to `64 GiB` on mount). If a
  build inside the Workspace hits `No space left on device (os error 28)` while
  the host disk still has room, check `df -h <workspace_path>`, clean build
  artifacts (`target/`, `DerivedData`), redirect large caches outside the
  Workspace (`CARGO_TARGET_DIR`), or clear `<machine>/apfs-cache/roots/` after
  unmounting if `df -h` still shows `16Gi` on a cached root mount.

## Not verified

None of these was run on this branch, except where a line says what ran.
They are taken from the work order's "Not verified at writing" list and the
step commits.

- **VM kinds.** A `lima` (Lima 2.2.1, vz) and an `apple-container`
  (container 1.6.1) machine were created, started, stopped and started
  again on macOS with the release CLI, and ran the sqlite smoke and
  `workspace exec-cancel` (now `workspace cancel`; on Lima also stale and unreachable forwarded
  records); PostgreSQL Sandboxes on them were not run in that pass
  ([receipt](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/project-113/receipts/fb02aa0666/machines-live/RESULTS.md)). On macOS the `docker` machine's
  worker did run (a private test bundle, named by a since-retired test hook): `store push` (now `store move`) to
  `docker`, its Sandboxes and the twelve cells passed; see the terminal pass.
  That run used the retired docker backend: the `docker` machine running
  `namespaces` Sandboxes in its worker container (D-8) has not been run
  live.
- **Machine boot and worker start.** `machine start` and `machine stop`
  (#535 P1) and a worker call refused `Unavailable` on a stopped machine
  (D11, R1) were tested with stand-in tools and workers, and live on the
  `lima` and `apple-container` machines above; no Docker
  worker was started or stopped by them. There is no idle
  stop and no start on demand (D11). The start that replaces a worker of
  another build and closes the machine's Sandboxes, and the stop that
  closes them (one root, one build, 2026-12-09), are tested with stand-in
  workers and records only; neither has run live on a Lima, Docker or
  Apple container machine.
- **The docker default image** (#535 P5). Loading the bundle's
  `sandbox-image.tar` with `docker load` and running the worker container
  on the id it reports was tested with a stand-in `docker`
  only; a real Engine (Docker Desktop's classic or containerd image store)
  was not used.
- **Images from Docker** (`sandbox create --image <ref>`, `machine load-image`).
  Tested with a stand-in `docker` and live on the `docker` machine with
  Docker Desktop's containerd store. An image runs the daemon inside its
  own root, so images without glibc 2.34, libssl3 and bash (alpine,
  distroless, Debian bullseye) fail at start until the Sandbox runtime
  layer lands. Unpacked files are root-owned and lose setuid bits; the
  image's `Env`, `WorkingDir` and `User` are recorded but not applied.
  Copies over Lima and apple-container use one round trip per 1 MiB frame.
- **One worker serving several Stores** and the guest-to-host send speed.
- **Linux.** No Linux host was used. Linux namespaces Sandboxes, Init into
  `docker` on Linux, the Linux route of the `docker` machine (its worker,
  as on macOS: #535 G8) and the Linux arm64 wheel (O20) are `NOT_RUN`. A
  Linux x64 wheel, addon and command were built and installed outside the
  checkout (sqlite Stores; PostgreSQL Stores only in the opt-in feature build), in
  [the 2.0.0 artifact qualification](../../release-notes/2.0.0/artifact-qualification.md).
- **Windows** (O5). Native Windows has no host machine; its sqlite
  Stores and Init are meant to live in a WSL worker. Not run. The library
  does not build for Windows yet: `home/`, `store/`, `worker/`, `start.rs`
  and the Sandbox family use `std::os::unix` without a cfg gate (review
  P1-28, paused for the owner; a Windows `cargo check` on this Mac stopped
  earlier, at the `zstd-sys` and `blake3` build scripts, which need an MSVC
  C toolchain). Running LayerFS **inside WSL2** (as `linux-host`, with
  non-root `--host` FUSE mounts and root `namespaces` kernel checks) is
  documented and verified in
  [Run LayerFS on Windows with WSL2](../../install/windows-wsl2.md).
- **R2.** Backups were run against MinIO only; R2 is `NOT_RUN` (no
  credentials).
- **PostgreSQL.** `store connect`, Init and Sandboxes on the host machine and
  `docker` (macOS) ran against a throwaway `postgres:17` container. Init cost against a sqlite Init was
  not measured. The O6 handling of a LayerFS schema with another name is
  not visible in the connect code, which names only the schema `layerfs`.
- **Init on macOS's disk** against Init through Docker (owners, modes and
  name case) was not compared.
- **Deleted tests.** `layerfs-node`'s four Linux test files (21 tests) were
  deleted in step 14. The behaviours they guarded (#463 discovery reclaim,
  #508 admission and connection wait) are not re-covered on the 2.0 entry
  point. Step 14 also deleted the four 1.1.0 packages' 63 test files
  (listed in [HANDOFF.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/533/HANDOFF.md)).

## Observed in the runs for this manual

On macOS arm64, with the debug builds of `cs20-pkg-z` (from
`call-surface-2-0` at `61960e3f5f`), in private scratch homes:

- `file.read` of a 3-byte binary file answers `{"binary":true,"size":3}`
  (the long form has `text` null). Bytes can be written (`file.write` with
  a `Buffer` or `bytes`, or stdin in the shell), but no 2.0 call reads them
  back as bytes.
- **A path hidden after a Branch's head was written reads as a Workspace
  change.** After `project hide-path shop/api /x.txt`, a fresh mount of a
  Branch whose head holds `/x.txt` listed `{"path":"/x.txt","change":
  "removed"}` in `workspace status` with nothing done in it, and
  `workspace commit` committed that removal. Reported to the rollout as a
  possible defect of `workspace.status` (its row says uncommitted changes);
  not changed here.
- **`workspace commit` with nothing to commit on a fresh fork** answered
  `{"unchanged":true}`: its long form has `commit` null, where the row's
  short form always names `commit` (the head; on a fresh fork the Layer it
  was forked at, as `workspace mount` and `branch get` name it). On a Branch
  with a Commit of its own it answered the head with `unchanged`. Reported
  as a conformance failure; not changed here. Rerun at `c0df3f4046`
  (2026-11-30, Python), the same call on a fresh fork answered
  `{"commit": "32da2c3b…", "unchanged": true}`: the Layer it was forked
  at.
- A `--with` section a call does not take is a wrong command line (exit 2)
  in the shell and `InvalidInput` in Node and Python.

## Seen in the code, not tested

- Daemon liveness (one-root §3.4a, [the rule](machines-and-stores.md)):
  a daemon is gone only on a definitive answer, and no answer in time or a
  connection closed before a Hello is busy, refused `Busy`, so a slow or
  saturated daemon (an earlier build's at capacity included) keeps its
  Workspaces. A daemon that hangs for good stays busy until `workspace
  mount --force` ends it; on the host and on macOS one whose recorded
  process is gone is gone. Another LayerFS daemon on the recorded port
  that closes the connection after a failed handshake reads as busy, not
  gone (Linux namespaces Sandboxes; elsewhere its recorded process decides).
  A daemon this process already holds is asked on an idle pooled
  connection, else on a new one, at each call that checks it. Tested with
  stand-in daemons (`tests/lifecycle/host_daemon.rs`), not with a real
  daemon of an earlier build.
- `file.apply` changes use `op`, `path`, `from`, `to`, `content`,
  `old_string`, `new_string`, `replace_all`, `mode` and `recursive`; any
  other field is refused `InvalidInput` (run: `from_path` is refused), so a
  folder scope checks every path a change names.
- `workspace exec --stream` and the Node and Python `stdout`/`stderr`
  callbacks receive the output after the command ends, not live.
