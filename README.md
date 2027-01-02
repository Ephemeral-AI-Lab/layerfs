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
  <a href="#install"><b>Install</b></a> ·
  <a href="https://layerfs.ai/docs/"><b>Docs</b></a> ·
  <a href="https://layerfs.ai/benchmarks/"><b>Benchmarks</b></a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license"></a>
  <a href="https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.2"><img src="https://img.shields.io/badge/version-2.0.2-2f6fde.svg" alt="version 2.0.2"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows%20(WSL2)-555.svg" alt="macOS, Linux, and Windows through WSL2">
  <a href="https://discord.gg/8mmAMCDc2"><img src="https://img.shields.io/badge/Discord-join-5865F2.svg?logo=discord&logoColor=white" alt="Discord"></a>
</p>

> [!WARNING]
> **Machine management and built-in SQLite backups are planned for removal in a later release.**
>
> They keep working in LayerFS 2.0.2, and the CLI warns when you use one. Most of their replacements are
> not available yet. We will announce a removal date once they are.
>
> - If you use **Lima or Apple container**, start new work on Docker for isolated Sandboxes, or use `workspace mount --host` to run directly on the host without isolation.
> - For **S3 or R2 backups**, keep using `backup` for now. `store export` and `store import` will replace it in a later release.
>
> **We no longer accept feature requests or pull requests to extend these features.**
> [See affected commands and replacements](#planned-removals) or [tell us what blocks your migration](https://github.com/Ephemeral-AI-Lab/layerfs/discussions).

https://github.com/user-attachments/assets/ea320422-531f-4719-85ad-18a53286c23e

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

Four more underneath them: Auto Checkpoints, Append-only Objects, Conflict Rules (`.lww`) and
Big File, Small Edit. All ten are explained at [layerfs.ai/docs/core-ideas](https://layerfs.ai/docs/core-ideas/).

> **Status:** LayerFS 2.0.2 is out: [`v2.0.2`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.2), with
> prebuilt binaries for macOS and Linux ([release record](docs/release-notes/2.0.2/README.md): what was tested and what was not).
> 2.0 breaks 1.1.0 code, homes and Stores ([migration guide](docs/versioned/2.0.0/migration.md)).
> No power-loss durability is claimed yet: keep data you cannot rebuild somewhere else too.

<a id="install"></a>
## Install

On macOS, Linux or Windows (inside WSL2):

```sh
curl -fsSL https://raw.githubusercontent.com/Ephemeral-AI-Lab/layerfs/main/install.sh | sh
```

Or hand this prompt to your coding agent:

```text
Install LayerFS by following the guide at
https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/install/README.md
```

[The install guide](docs/install/README.md) has the options, the checks after it and
the build from source.

## Agent skills

Three skills teach your coding agent to use LayerFS:

| Skill | What it does |
| --- | --- |
| [`develop-in-layerfs`](skills/develop-in-layerfs/SKILL.md) | Works on any project inside LayerFS: imports it once, then gives each task its own Branch, builds and tests in a Sandbox, and delivers to `main` |
| [`contribute-to-layerfs`](skills/contribute-to-layerfs/SKILL.md) | Files an issue or opens a pull request on a LayerFS repository, with evidence from the call log; builds on `develop-in-layerfs` |
| [`maintain-layerfs`](skills/maintain-layerfs/SKILL.md) | Reviews a change to a LayerFS repository, for a contributor before the pull request opens or for a maintainer who lands it |

How to add and use them: [install guide, step 6](docs/install/README.md#6-add-the-agent-skills).

## Basic syntax

```text
layerfs <family> <call> <arguments> [--options]
```

Every call names its caller (`--caller <name>` or `LAYERFS_CALLER`) and answers in text,
or JSON with `--json`. `layerfs help` lists every call (`layerfs help <family> <call>` for
one). The families are `home`, `machine`, `store`, `backup`, `project`, `branch`,
`commit`, `file`, `sandbox` and `workspace`.

| Thing | Written as |
| --- | --- |
| Project | `<store>/<project>`, such as `shop/api` |
| Branch | a plain name, such as `main` or `agent` |
| Workspace | `<sandbox>:<name>`, or `host:<name>` in host mode |

A first session, in a private root on a local disk. On Linux, use ext4, xfs or
btrfs: if `/tmp` is tmpfs, `home init` can succeed there but `store create`
will refuse the SQLite Store. The example assumes your home directory is on
a [supported disk](docs/install/README.md).

```bash
demo=$(mktemp -d "$HOME/lfs.XXXXXXXX") || exit 1
export LAYERFS_ROOT="$demo/root" LAYERFS_CALLER="user_$USER"
mkdir -p "$demo/src" && echo "# api" > "$demo/src/README.md"
layerfs home init
layerfs store create shop
layerfs project init shop/api "$demo/src"          # import a folder as project api of Store shop
layerfs branch fork shop/api agent main
echo "# Shop API" | layerfs file write shop/api agent /README.md -m "Update the title"
layerfs workspace mount shop/api agent --host        # a full writable tree, no Sandbox
layerfs workspace exec host:agent 'echo hello > out.txt'
layerfs workspace commit host:agent -m "test output"
layerfs workspace unmount host:agent
layerfs branch publish shop/api agent
layerfs file read shop/api main /out.txt            # hello
```

The [quickstart](docs/versioned/2.0.0/quickstart.md) walks through the same steps with their
answers, then Sandboxes, and the same flow in JavaScript. It is the 2.0.0 manual: since
then `workspace exec --stream` is gone (#1276). The command's output is in the answer only,
and the text form still writes its stdout and stderr and exits with its code
([`workspace.exec` output](docs/architecture/api/calls/errors-and-events.md#workspaceexec-output)).
The same calls are in Node
(`@layerfs/node`) and an MCP server: see [api/](api/README.md).

## Platform support

| Machine | macOS | Linux | Windows (WSL2) |
| --- | --- | --- | --- |
| `host` (your computer) | ✓ | ✓ | ✓ |
| `docker` | ✓ | ✓ | ✓ |
| `apple-container` | ✓ | — | — |
| `lima` | ✓ | — | — |

| Store | What it is |
| --- | --- |
| SQLite | One file on one machine, no database server |
| PostgreSQL | One shared database for every attached machine |

<sub>On Windows, LayerFS runs inside WSL2 as a Linux host; there is no native Windows build yet.
Details: [Machines and Stores](docs/versioned/2.0.0/machines-and-stores.md) ·
[Limitations](docs/versioned/2.0.0/limitations.md).</sub>

## Planned removals

Everything below still works in LayerFS 2.0.2. The CLI warns on stderr when you
use one of these commands or options, and names a replacement when there is one.
A later release will remove them. The removal date is open: we will announce it
once the replacements are available, so you have time to migrate.

| If you use | What to do now | Planned replacement |
| --- | --- | --- |
| `machine doctor` | Use `home doctor --full`. | Available |
| `--machine` on `sandbox list`, `store list` | Leave the option out. | Available |
| Other `machine` commands, `--machine` on `sandbox create`, `store create` and `store doctor` | Keep using them. | A choice between the host and a Docker Sandbox, with `home` commands for Docker startup, shutdown, logs, stats and socket settings |
| Lima or Apple container | Start new work on Docker or on the host. Keep the old environment until you can export its SQLite Stores. | `store export` and `store import` |
| Host-backed Sandboxes or the `host` entry in `sandbox list` | Use Docker for isolation. For direct host access use `workspace mount --host` and find mounts with `workspace list`. | Available |
| `machine images`, `machine load-image`, `machine prune` | Keep using them. | An image named when creating a Sandbox, and automatic cleanup of unused copies |
| `backup` commands for SQLite, `store move` | Keep using them. | `store export` and `store import`, with your own tool for S3 or R2 transfers |
| `store attach` and `store detach` | Keep using them. | A connection check when you mount |

Removing these features will leave your VMs, Docker volumes and bucket files intact.

## Results (2.0)

| Suite | Result |
| --- | --- |
| [Storage](https://layerfs.ai/benchmarks/fs-storage/) | 10 projects' `node_modules` in **166 MB vs 4.98 GB**, 30.1× smaller than whole-file copies |
| [Lifecycle](https://layerfs.ai/benchmarks/fs-workspace-lifecycle/) | Mount in **51.1 ms** at 1,000 Branches; 1,000× the Branches, at most 1.6× the time |
| [Standard tools](https://layerfs.ai/benchmarks/fs-basic/) | fio 1M write **421 MiB/s** · mdtest create **4,490 ops/s** · smallfile create **6,785 files/s** |

<sub>SQLite Store, one sample per row, release build of `main` at `c85cef5569`. Every suite and how it was measured:
[layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/).</sub>

### LayerFS vs Cloudflare Computer

**32 scripted coding agents finished in 3.34 s on LayerFS and 47.49 s on Cloudflare Computer.**
Both systems retained all 32 changesets. The 14.2× difference includes workspace setup,
Computer’s initial sync and verification. Publishing the edits alone took 0.78 s and 1.55 s, respectively.

| Workload | LayerFS 2.0.1 | Computer 0.11.6 |
| --- | ---: | ---: |
| Warm workspace to first sample check (10,000 files + 250 MB) | **79.48 ms** | 5,640.90 ms |
| Publish 128 independent edits from 128 writers | **1.79 s** | 3.44 s |
| Read a remote edit with 80 ms of added round-trip latency | 4.75 s | **0.87 s** |

When eight agents edited the same line, both systems kept one edit in the shared file.
LayerFS reported seven conflicts. Computer reported eight completed syncs.
The other seven edits remained available locally on both systems.

LayerFS also retained **1,024 branches of a 1 GiB file** with a different 4 KiB edit on each branch.
Encoded data grew by 5.29 MiB and the SQLite file grew by 13.11 MiB. These measurements overlap.

<sub>One local run per configuration, with native FUSE mounts and a local Durable Object.
The multi-writer comparisons use Computer’s primed sync path.</sub>

[Explore all 20 workloads](https://ephemeral-ai-lab.github.io/layerfs-vs-cloudflare-computer/) ·
[Scripts and evidence](https://github.com/Ephemeral-AI-Lab/layerfs-vs-cloudflare-computer/tree/15e07853c0310773977593ea9b05f38c65660556)

## Maintainers

In order of commits to this repository.

<table>
  <tr>
    <td align="center" valign="top" width="14%"><a href="https://github.com/yifanxuaaa"><img src="https://github.com/yifanxuaaa.png?size=128" width="64" height="64" alt="yifan"><br><sub><b>yifan</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/jiangkoumo"><img src="https://github.com/jiangkoumo.png?size=128" width="64" height="64" alt="jiangkoumo"><br><sub><b>jiangkoumo</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/mengmengmengqiang"><img src="https://github.com/mengmengmengqiang.png?size=128" width="64" height="64" alt="rain"><br><sub><b>rain</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/Mola-maker"><img src="https://github.com/Mola-maker.png?size=128" width="64" height="64" alt="mola"><br><sub><b>mola</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/scarletkc"><img src="https://github.com/scarletkc.png?size=128" width="64" height="64" alt="kc"><br><sub><b>kc</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/aotenjou"><img src="https://github.com/aotenjou.png?size=128" width="64" height="64" alt="AzrMedit0x"><br><sub><b>AzrMedit0x</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/NanamiKite"><img src="https://github.com/NanamiKite.png?size=128" width="64" height="64" alt="NanamiKite"><br><sub><b>NanamiKite</b></sub></a></td>
  </tr>
  <tr>
    <td align="center" valign="top" width="14%"><a href="https://github.com/nanami-0713"><img src="https://github.com/nanami-0713.png?size=128" width="64" height="64" alt="nanami"><br><sub><b>nanami</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/inschrift-spruch-raum"><img src="https://github.com/inschrift-spruch-raum.png?size=128" width="64" height="64" alt="inschrift-spruch-raum"><br><sub><b>inschrift-spruch-raum</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/Raiden-MeixElysia"><img src="https://github.com/Raiden-MeixElysia.png?size=128" width="64" height="64" alt="Raiden-MeixElysia"><br><sub><b>Raiden-MeixElysia</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/runyuan-wang"><img src="https://github.com/runyuan-wang.png?size=128" width="64" height="64" alt="Runyuan"><br><sub><b>Runyuan</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/songguomix"><img src="https://github.com/songguomix.png?size=128" width="64" height="64" alt="Pinecone"><br><sub><b>Pinecone</b></sub></a></td>
    <td align="center" valign="top" width="14%"><a href="https://github.com/yhcedpn"><img src="https://github.com/yhcedpn.png?size=128" width="64" height="64" alt="yhcedpn"><br><sub><b>yhcedpn</b></sub></a></td>
  </tr>
</table>

## Learn more

| | |
| --- | --- |
| 2.0 | [Manual](docs/versioned/2.0.0/README.md) · [Quickstart](docs/versioned/2.0.0/quickstart.md) · [All calls](docs/versioned/2.0.0/calls.md) · [Limitations](docs/versioned/2.0.0/limitations.md) · [Migrating from 1.1.0](docs/versioned/2.0.0/migration.md) · [Node, MCP and the command](api/README.md) |
| Platforms | [Machines and Stores](docs/versioned/2.0.0/machines-and-stores.md) · [Windows with WSL2](docs/install/windows-wsl2.md) |
| Docs | [layerfs.ai/docs](https://layerfs.ai/docs/) · [Core ideas](https://layerfs.ai/docs/core-ideas/) · [Core concepts](docs/concepts.md) · [Architecture](docs/architecture/README.md) · [Documentation index](docs/README.md) |
| Background | [Prior art](docs/prior-art.md) · [What's new in 2.0](docs/release-notes/2.0.0/README.md) |
| Benchmarks | [layerfs.ai/benchmarks](https://layerfs.ai/benchmarks/) · [layerfs-benchmark](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark) |
| Release | [2.0.2 release record](docs/release-notes/2.0.2/README.md) · Previous: [2.0.1 release record](docs/release-notes/2.0.1/README.md); [2.0.0 release record](docs/release-notes/2.0.0/README.md); [1.1.0 release record](docs/release-notes/1.1.0/README.md); [1.0.0 release](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v1.0.0) and its [plan](https://github.com/Ephemeral-AI-Lab/layerfs/blob/792715f00a2dbfcf0cb8435ae84862cce972dc90/docs/roadmap/1.0/README.md); [0.1.7 release record](docs/release-notes/0.1.7/README.md) and its [manual](docs/versioned/0.1.7/README.md) |
| Contribute | [Contributing guide](CONTRIBUTING.md) · [Issues](https://github.com/Ephemeral-AI-Lab/layerfs/issues/new/choose) · [contribute-to-layerfs skill](skills/contribute-to-layerfs/SKILL.md) |

## License

LayerFS is licensed under the [MIT License](LICENSE).
