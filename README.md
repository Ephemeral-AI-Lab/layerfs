<p align="center">
  <a href="https://layerfs.ai/"><img src="docs/assets/readme/layerfs-mark.svg" alt="LayerFS" width="112"></a>
</p>

<h1 align="center">LayerFS</h1>

<p align="center"><strong>Ephemeral Workspaces. Durable Shared History.</strong></p>

<p align="center">
  LayerFS is the substrate under your agents. Each one mounts a complete, writable
  Workspace over shared committed history, does its work, commits what it changed,
  and goes away.
</p>

<p align="center">
  <a href="#get-started"><b>Get started</b></a> ·
  <a href="https://layerfs.ai/"><b>Website</b></a> ·
  <a href="https://layerfs.ai/docs/"><b>Docs</b></a> ·
  <a href="https://layerfs.ai/benchmarks/"><b>Benchmarks</b></a> ·
  <a href="https://layerfs.ai/video/layerfs-v1.0.0-release.mp4"><b>Video</b></a> ·
  <a href="https://github.com/Ephemeral-AI-Lab/dsh-layerfs#readme"><b>LayerFS × DSH</b></a> ·
  <a href="#community"><b>Community</b></a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license"></a>
  <a href="https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0-rc.2"><img src="https://img.shields.io/badge/version-2.0.0--rc.2%20pre--release-2f6fde.svg" alt="2.0.0-rc.2 pre-release"></a>
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows%20via%20WSL2%20(no%20Sandbox)-555.svg" alt="Linux and macOS; Windows through WSL2 for Store calls, with no Sandbox">
  <a href="https://discord.gg/8mmAMCDc2"><img src="https://img.shields.io/badge/Discord-join-5865F2.svg?logo=discord&logoColor=white" alt="Discord"></a>
</p>

https://github.com/user-attachments/assets/70c25887-86a1-4d81-bd78-571cf1c09a18

> **Status:** this is **LayerFS 2.0.0, out as the pre-release
> [`v2.0.0-rc.2`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0-rc.2)**
> ([release record](docs/release-notes/2.0.0/README.md)). Not every release gate has run
> yet; the record says what was verified and what was not. 2.0 breaks 1.1.0 code, homes
> and Stores, with no conversion: see the [migration guide](docs/versioned/2.0.0/migration.md).
> The last stable release is [LayerFS 1.1.0](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v1.1.0).
>
> A SQLite Store opens with the Normal profile (WAL, `synchronous=NORMAL`), whose safety
> gate has not run, so no power-loss durability is claimed: use LayerFS for agent work and
> its history, not as the only copy of data you cannot rebuild.

## What's new in 2.0

- **Machines: your host, Docker, Apple container and Lima.** Sandboxes run on this host
  with no VM, in Docker, or in Apple container and Lima VMs that LayerFS creates, starts
  and stops by name, each with its own CPUs, memory and disk (macOS). One `machine`
  family covers them all: images, usage, logs, files and a doctor.
- **A control plane with no server.** Machines, Stores, projects, Sandboxes and backups
  are records in one home. Every call finds its route from those records: Store calls
  run in your process or in the right machine's worker, Workspace calls reach the right
  daemon, and workers and daemons start when a call needs them.
- **Two Store backends: SQLite and PostgreSQL.** A SQLite Store is one file, opened
  in-process with no database server. A PostgreSQL Store is one shared database that
  every attached machine works on, with a Workspace Commit in 3 round trips. Projects,
  Branches, files and Workspaces work the same on both.
- **Compaction.** `store compact` rebuilds a Store from its live history and gives back
  its dead bytes, on SQLite and PostgreSQL alike, in bounded memory, with progress, and
  without changing the Store format.
- **Backups to Cloudflare R2 and MinIO.** Back up a SQLite Store to a bucket from
  whichever machine holds it, and restore it on this host; the restore verifies what it
  downloaded before installing it, and a doctor checks each bucket.
- **Host mode.** `workspace mount <project> <branch> --host` mounts a full writable
  Workspace on this host as you, with no Sandbox to start: loopback NFS on macOS, FUSE
  on Linux.
- **Sandboxes as named environments.** A Sandbox is bound to no project and runs one
  daemon for each Store mounted in it. It reports CPU, memory and pids per Workspace,
  cancels running commands on request, and every Sandbox outside `macos-host` gets a
  network of its own.
- **One call table, every language.** 85 calls in ten families with the same arguments,
  answers and refusals in the native `layerfs` command, Node (`@layerfs/node`) and an
  MCP server ([`api/`](api/README.md)). The 2.0.0 release also shipped a Python package;
  it has since been removed. A
  refusal comes with its fix where there is one, and six doctors check a home without
  changing it.

The [2.0.0 manual](docs/versioned/2.0.0/README.md) has the details, and its
[limitations](docs/versioned/2.0.0/limitations.md) what is not built or not verified.

<a id="get-started"></a>
## Get started

Build the `layerfs` command from this checkout (`cargo +1.85.1 build -p layerfs-cli`),
then, in a private root:

```bash
export LAYERFS_ROOT=/tmp/demo
layerfs home init
layerfs store create shop
layerfs project init shop/api /tmp/demo/src          # import a folder as project api of Store shop
layerfs branch fork shop/api agent main
echo "# Shop API" | layerfs file write shop/api agent /README.md -m "Update the title"
layerfs workspace mount shop/api agent --host        # a full writable tree, no Sandbox
layerfs workspace exec host:agent 'echo hello > out.txt'
layerfs workspace commit host:agent -m "test output"
layerfs workspace unmount host:agent
layerfs branch publish shop/api agent
```

Every call answers JSON; `layerfs help` lists them all. The
[quickstart](docs/versioned/2.0.0/quickstart.md) walks through the same steps with their
answers, Sandboxes, and the same flow in JavaScript and Python. Host mode and Sandboxes
need the LayerFS daemon of the same build. On Windows, run LayerFS inside WSL2: see
[Run LayerFS on Windows with WSL2](docs/general/windows-wsl2.md).

### Try it with LayerFS × DSH

<p align="center">
  <a href="https://github.com/Ephemeral-AI-Lab/dsh-layerfs#readme"><img src="docs/assets/readme/layerfs-x-dsh.svg" alt="LayerFS × DSH: the LayerFS logo and the DeepSeek Harness logo" width="220"></a>
</p>

To see agents use it, try **LayerFS × DSH**, the `dsh-layerfs` plugin for
[DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness). Agents in a dsh
session fork Branches, test them in Sandboxes, merge and publish, and the **Work** and
**History** tabs show every agent's Branch, live.

<p align="center">
  <a href="https://github.com/Ephemeral-AI-Lab/dsh-layerfs#readme"><img src="https://img.shields.io/badge/Try%20LayerFS%20%C3%97%20DSH-install%20guide%20%E2%86%92-7C3AED.svg?style=for-the-badge" alt="Try LayerFS × DSH: install guide"></a>
</p>

## Core ideas

<table>
  <tr>
    <td width="33%" valign="top">
      <a href="https://layerfs.ai/docs/core-ideas/#idea-ephemeral"><img src="docs/assets/readme/idea-01-ephemeral.svg" alt="fs calls go straight into the Store as Commits; each Bash call mounts a Workspace, runs, commits and unmounts" width="100%"></a><br>
      <img src="docs/assets/readme/icon-ephemeral.svg" width="16" height="16" alt=""> <b>01 · Ephemeral Computing</b><br>
      Compute exists only while a command runs.
    </td>
    <td width="33%" valign="top">
      <a href="https://layerfs.ai/docs/core-ideas/#idea-decentralized"><img src="docs/assets/readme/idea-02-decentralized.svg" alt="Four agents, each on its own computer, read and commit to one shared Store" width="100%"></a><br>
      <img src="docs/assets/readme/icon-decentralized.svg" width="16" height="16" alt=""> <b>02 · Decentralized Agents</b><br>
      Agents on different computers share one serverless Store.
    </td>
    <td width="33%" valign="top">
      <a href="https://layerfs.ai/docs/core-ideas/#idea-coordination"><img src="docs/assets/readme/idea-03-coordination.svg" alt="Main with two Branches, three agents on each; a commit to a file that already changed is refused with a Conflict" width="100%"></a><br>
      <img src="docs/assets/readme/icon-coordination.svg" width="16" height="16" alt=""> <b>03 · Multiagent Coordination</b><br>
      One project, many Branches. One Branch, many agents.
    </td>
  </tr>
  <tr>
    <td width="33%" valign="top">
      <a href="https://layerfs.ai/docs/core-ideas/#idea-recursive"><img src="docs/assets/readme/idea-04-recursive.svg" alt="Agents fork instantly into new Branches, recursively; each Branch is scored and the best one is kept" width="100%"></a><br>
      <img src="docs/assets/readme/icon-recursive.svg" width="16" height="16" alt=""> <b>04 · Recursive Filesystem</b><br>
      Fork recursively any Commit, at any depth.
    </td>
    <td width="33%" valign="top">
      <a href="https://layerfs.ai/docs/core-ideas/#idea-storage"><img src="docs/assets/readme/idea-05-storage.svg" alt="Four agents commit the same packages; the first stores every chunk and each later Commit adds only what is new" width="100%"></a><br>
      <img src="docs/assets/readme/icon-storage.svg" width="16" height="16" alt=""> <b>05 · Ultra Storage Optimization</b><br>
      157 snapshots of a real project in 100 MB, 19.9× smaller than Btrfs + zstd.
    </td>
    <td width="33%" valign="top">
      <a href="https://layerfs.ai/docs/core-ideas/#idea-bootstrap"><img src="docs/assets/readme/idea-06-bootstrap.svg" alt="Without ignored files the tests fail until packages are installed; with LayerFS the mount already has them" width="100%"></a><br>
      <img src="docs/assets/readme/icon-bootstrap.svg" width="16" height="16" alt=""> <b>06 · Instant Bootstrap</b><br>
      Dependencies come with every mount. No time lost reinstalling.
    </td>
  </tr>
</table>

**And underneath them**

| | Supporting idea | In one line |
| --- | --- | --- |
| <img src="docs/assets/readme/icon-checkpoints.svg" width="16" height="16" alt=""> | **[07 · Auto Checkpoints](https://layerfs.ai/docs/core-ideas/#idea-checkpoints)** | Every step an agent takes is a checkpoint to return to. |
| <img src="docs/assets/readme/icon-immutable.svg" width="16" height="16" alt=""> | **[08 · Append-only Objects](https://layerfs.ai/docs/core-ideas/#idea-immutable)** | Saved objects are never rewritten. The Store only grows. |
| <img src="docs/assets/readme/icon-lww.svg" width="16" height="16" alt=""> | **[09 · Conflict Rules (`.lww`)](https://layerfs.ai/docs/core-ideas/#idea-lww)** | Name the files that should never conflict. The newest edit wins. |
| <img src="docs/assets/readme/icon-bigfile.svg" width="16" height="16" alt=""> | **[10 · Big File, Small Edit](https://layerfs.ai/docs/core-ideas/#idea-bigfile)** | An edit costs the size of the edit, not the size of the file. |

## See it run

<p align="center">
  <img src="https://raw.githubusercontent.com/Ephemeral-AI-Lab/layerfs/333ce373d20c657702b73cd0462812bf9f139283/docs/assets/official_release/page3-demo.gif" alt="The LayerFS demo: agents on several Branches run tool calls in Sandboxes and fs, each call becomes a Commit, and the history tree grows" width="100%">
</p>
<p align="center"><sub>Agents fork Branches, work in Workspaces inside Sandboxes, commit, merge and publish to <code>main</code>. The history grows as they go.</sub></p>

## Results (1.0.0)

Every suite ran once on `main` at `e5c7aaae05` through the 1.0.0 JavaScript SDK, with
the then-Disposable Store profile (`synchronous=OFF`). They have not been re-run on 2.0,
which makes no new performance claim. Each row links to its method, environment and
receipts.

| Suite | What it measures | LayerFS 1.0.0 |
| --- | --- | --- |
| [fs-bench](https://layerfs.ai/benchmarks/fs-bench/) | Cloudflare Computer's own twelve-scenario filesystem benchmark, unchanged, same image | **5.20 s vs 8.88 s, 1.71× faster**; faster in 10 of 12 scenarios |
| [dsh-dedup](https://layerfs.ai/benchmarks/dsh-dedup/) | A real project's history, 157 snapshots (4.94 GB of trees), kept as mountable Commits | **100.1 MB vs 1,994.6 MB, 19.9× smaller** than Btrfs + zstd; 156/156 read back |
| [pjdfstest](https://layerfs.ai/benchmarks/pjdfstest/) | POSIX conformance, 8,798 assertions, against kernel overlayfs | **0 unexpected failures**; keeps 76% of overlayfs's passes, every other failure a deliberate format limit |
| [fsx](https://layerfs.ai/benchmarks/fsx/) | Random reads, writes, mapped I/O and truncates, every byte checked | **14/14 pass**, 3.06 M ops, 0 miscompares |
| [fsstress](https://layerfs.ai/benchmarks/fsstress/) | Four concurrent processes, then Commit, remount and compare | **3,755/3,755 entries identical**; 5.21 GB captured by one Commit in 4.9 s |
| [smallfile](https://layerfs.ai/benchmarks/smallfile/) | 100,000 files of 4 KiB, four threads, against libfuse passthrough | **Faster in 9 of 9 operations**, 1.27×–10.71× |
| [mdtest](https://layerfs.ai/benchmarks/mdtest/) | Metadata create, rename and remove, against libfuse passthrough | 0.86–1.28× with 1 process, 1.21–4.22× with 4 |
| [fio](https://layerfs.ai/benchmarks/fio/) | Data I/O bandwidth, against libfuse passthrough | Random read/write mixes 1.49–2.23×; **slower** on sequential write (0.31×), sequential read (0.81×) and random write (0.40×) |

<sub>One sample per case, seed 1, no best-of. Host: arm64 Mac, Docker Desktop
linux/arm64, 8 CPUs, 8.3 GB; host load is recorded per suite. These are release
measurements, not a guarantee for your workload. Earlier fs-bench-pro results:
[v0.1.4](docs/release-notes/0.1.4/benchmark-closeout.md) ·
[v0.1.5](docs/release-notes/0.1.5/benchmark-closeout.md) ·
[v0.1.6](docs/release-notes/0.1.6/benchmark-closeout.md).</sub>

## How it works

```text
agent tool call
 ├─ file tool (read, write, edit, grep …) ── file calls ───────────► Store
 └─ Bash ── mount ─► exec ─► commit ─► unmount                       ▲
             └─ Workspace: a FUSE or NFS view served by the daemon ───┘
                of its Store, in a Sandbox or on the host
                (committed root + its own overlay)
```

- **Store.** One database holds every Branch, Commit and content object: a SQLite
  file on one machine, or a PostgreSQL database. Daemons and callers open it
  directly; a SQLite Store needs no database server.
- **Machine and Sandbox.** A machine is where commands run: this host, `docker`,
  or an Apple container or Lima VM. A Sandbox is a named environment on a machine;
  host mode mounts with no Sandbox.
- **Branch, Commit, Layer.** A Branch is a writable line of Commits. Publishing a
  Branch to `main` adds a Layer. Content is chunked and stored once.
- **Workspace.** A mount binds the whole committed tree without copying it. Writes
  go to the Workspace's own overlay until a Commit saves them. Unmount deletes
  the overlay, never history.
- **Conflict.** Two Commits that change the same file are refused with
  `Conflict`, unless a `.lww` rule says the newest edit wins. Publishing a
  stale Branch is different: it may skip newer `main` Layers; merge `main` into
  the Branch first ([publish semantics](docs/architecture/api/sdk/branch.md#branchpublish)).

## Prior art

LayerFS builds on well-known ideas: layered and union filesystems, copy-on-write
snapshots, content-addressed storage and throwaway execution environments. What
it adds is putting them together for agents: every tool call gets a full
writable tree, and every result becomes a Commit on a Branch in one shared Store.

| Prior work | What it shares with LayerFS | Where LayerFS differs |
| --- | --- | --- |
| **overlayfs, UnionFS, container image layers** | A read-only lower tree with a writable upper layer, which is also where the "layer" name comes from | The upper layer is not just thrown away or kept as a directory: Commit turns it into an immutable snapshot on a Branch, with history, merge and `Conflict`. overlayfs is in the kernel and more complete; LayerFS's FUSE view deliberately omits FIFOs, sockets, device nodes, set-id bits and separate atime/ctime ([pjdfstest](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/blob/main/data/pjdfstest/README.md)) |
| **Btrfs and ZFS snapshots, reflinks** | Cheap copy-on-write snapshots that share unchanged data | Sharing is by content, not by extent, so a file that is rewritten in full still stores only its new chunks. On a small-file history of 157 snapshots that gives [19.9× less space than Btrfs + zstd](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/blob/main/data/dsh-dedup/README.md). Btrfs and ZFS also stay cheap for in-place edits of large files, and they are durable, mature kernel filesystems; LayerFS is not ([why Btrfs used more space here](docs/research/layerfs-vs-btrfs-157/REPORT.md#3-why-btrfs-used-more-storage-in-this-workload)) |
| **Git worktrees** | One repository, many working copies and branches | A Workspace holds the whole tree, including `.git`, ignored files, dependencies and build output, so a new mount needs no reinstall. Commits happen per tool call, not when someone runs `git commit` |
| **[try](https://github.com/binpash/try)** | Run a command against an overlay of your system, then inspect, apply or discard what it changed | `try` works on one machine with one overlay at a time. LayerFS keeps every result as a Commit, and lets many agents branch from any of them and share one Store |
| **Apiary and virtual layered file systems** (Potter and Nieh, [USENIX ATC 2010](https://www.usenix.org/conference/usenix-atc-10/apiary-easy-use-desktop-application-fault-containment-commodity-operating), [LISA 2011](https://www.usenix.org/legacy/event/lisa11/tech/full_papers/Potter.pdf)) | Ephemeral containers that start instantly over shared layered filesystems | Apiary isolates desktop applications. LayerFS's target is agent tool calls whose results are kept, branched and merged as history |

**Use something else** if you need power-loss durability (the Store's Normal
profile claims none yet), full POSIX node types, or top sequential I/O
bandwidth ([fio](https://layerfs.ai/benchmarks/fio/)). For a few long-lived
checkouts on one machine, Btrfs snapshots or Git worktrees may be all you need.

## Learn more

| | |
| --- | --- |
| 2.0 | [Manual](docs/versioned/2.0.0/README.md) · [Quickstart](docs/versioned/2.0.0/quickstart.md) · [All calls](docs/versioned/2.0.0/calls.md) · [Limitations](docs/versioned/2.0.0/limitations.md) · [Migrating from 1.1.0](docs/versioned/2.0.0/migration.md) · [Node, Python and the command](api/README.md) |
| Docs | [LayerFS × DSH guide](https://github.com/Ephemeral-AI-Lab/dsh-layerfs#readme) · [layerfs.ai/docs](https://layerfs.ai/docs/) · [Core ideas](https://layerfs.ai/docs/core-ideas/) · [Architecture](docs/architecture/README.md) |
| Concepts | [Core concepts](docs/general/concepts.md) · [Documentation index](docs/README.md) |
| Benchmarks | [layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/) |
| Release | [2.0.0 pre-release record](docs/release-notes/2.0.0/README.md) · Previous: [1.1.0 release record](docs/release-notes/1.1.0/README.md); [1.0.0 release](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v1.0.0) and its [plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/1.0/README.md); [0.1.7 release record](docs/release-notes/0.1.7/README.md) and its [manual](docs/versioned/0.1.7/README.md) |

## Community

Report product bugs and request features in [LayerFS Issues](https://github.com/Ephemeral-AI-Lab/layerfs/issues/new/choose).
Maintainers file internal implementation, verification and planning work in
[layerfs-project](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/new/choose).
See the [issue intake policy](docs/policy/code-review.md#issue-intake-and-planning).

Questions, ideas and show-and-tell are welcome in either place.

<table>
  <tr>
    <td align="center" valign="top" width="50%">
      <b>Discord</b><br><br>
      <a href="https://discord.gg/8mmAMCDc2"><img src="https://img.shields.io/badge/Discord-join%20the%20server-5865F2.svg?logo=discord&logoColor=white&style=for-the-badge" alt="Join the LayerFS Discord"></a><br><br>
      <a href="https://discord.gg/8mmAMCDc2">discord.gg/8mmAMCDc2</a>
    </td>
    <td align="center" valign="top" width="50%">
      <b>WeChat · LayerFS的好朋友</b><br><br>
      <img src="docs/assets/readme/wechat-group.png" alt="QR code for the LayerFS WeChat group" width="220"><br>
      <sub>Scan in WeChat to join the group.</sub>
    </td>
  </tr>
</table>

## License

LayerFS is licensed under the [MIT License](LICENSE).
