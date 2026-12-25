# Setup: once per project

Run this the first time you touch a project, and again only when a choice
changes. Add `--caller <caller>` to every call.

**Contents:** [Decide](#1-decide) · [In order](#2-in-order) · [The Sandbox's image and environment](#3-the-sandboxs-image-and-environment) · [Build profile and dependencies](#4-build-profile-and-dependencies) · [The `/.lww` file](#5-the-lww-file) · [The record](#6-the-record) · [This host](#7-this-host) · [Change the setup later](#8-change-the-setup-later)

## 1. Decide

Propose each answer with its cost, ask the user, and record it
([the record](#6-the-record)).

Two kinds of project have a decided answer: propose it, and change it only
when the user asks.

| Project | Stores | Dependencies | Build output |
| --- | --- | --- | --- |
| **Rust (cargo)** | **two**: source, and build output | the cargo cache in the Sandbox's home | **kept**: one stripped build of `main`, test executables kept, saved after `main` moves, at most once a day; every task mounts it warm, keeps it through its rounds and discards it ([Rust](../examples/rust-layerfs.md)) |
| **Node / TypeScript** | one | `node_modules` committed | rebuilt per mount ([TypeScript](../examples/node-typescript.md)) |

Other languages take the choices below. Python, for example: one Store;
dependencies installed per mount from the pip or uv cache in the Sandbox's
`$HOME`, or a `.venv` committed when installing is slow (built in the
Sandbox and always mounted under one fixed name, since its scripts hold
absolute paths); nothing to keep for build output.

| Choice | Default | Other option | Cost of the other option |
| --- | --- | --- | --- |
| Machine | the one the user names; else `docker` | `apple-container` or `lima` on macOS; this host only for what needs it ([this host](#7-this-host)) | a VM to create and start |
| Store | **SQLite**, unless the user asks for PostgreSQL | PostgreSQL: the same Branches mounted from several machines | a server the user runs, a login, a URL every machine reaches |
| One Store or two | one Store while build output is rebuilt per mount; **two** once it is kept (Rust: always): build output in its own Store, reset or dropped apart from the record, at one more daemon per Sandbox (90–270 MB) ([why](../experiments/rust-build-shape.md#decision)) | one Store with build output as a second project, for a small project whose build is cheap to redo | build history grows inside the record and cannot be dropped apart from it |
| Dependencies | committed, when installing is the slow part | installed per mount from a cache in the Sandbox's home | a large Commit whenever the lockfile changes |
| Build output | rebuilt per mount | kept on a build Branch, when building is the slow part | one writer per build Branch, fixed mount names, pruning |

A project delivered through git needs a host mount
([this host](#7-this-host)), and a SQLite Store's Workspaces mount only on
the Store's own machine: a SQLite Store on `docker` builds in an isolated
Sandbox but cannot be host-mounted for git. Choose one of these with the
user before the import:

| For git delivery | Cost |
| --- | --- |
| SQLite Store on this host (`linux-host`, `macos-host`) | its Sandboxes run on this host too, with no isolation |
| PostgreSQL Store attached to the Sandbox's machine and to this host | the PostgreSQL cost above |
| SQLite Store on `docker`; deliver and sync through a git clone outside LayerFS ([without a host mount](deliver.md#without-a-host-mount)) | an export per delivery; each sync is a patch applied with `file` calls |

A project whose build a program on this host loads (a plugin, an
extension, a desktop app) also settles, before the first task, the folder
it is exported to, what this host installs there itself, and which output
the Branch commits for it ([work](work.md#run-on-this-computer)). An
export works from any Store, SQLite on `docker` included.

Upgrades, Branch removal, compaction and backups are always the user's.

## 2. In order

Machine, then the Store on it, then a Sandbox on the same machine, then the
import: each step needs the one before.

1. **Home.** `layerfs home get`; if it answers `missing`, `layerfs home init`.
   Keep the default root (`~/.layerfs`).
2. **Machine.** `layerfs machine list --with live`; `layerfs machine start
   <machine>` for one that is stopped. If `docker` cannot start, the Docker
   engine is not running (Docker Desktop, OrbStack or Colima on macOS;
   `dockerd` on Linux and inside a WSL2 distribution; Docker Desktop for
   Linux and its WSL2 integration are not designed): ask the user to start
   it. For another VM:
   `layerfs machine create <name> apple-container|lima --cpus 4 --memory 8G
   --disk 60G`, then `machine start <name>`. Read the budgets:
   `layerfs machine stats <machine> --with space` (processors, memory, free
   disk). Plan one build per 2–4 GB of free memory.
3. **Store, on that machine.**
   - SQLite: `layerfs store create <store> --machine <machine>`.
   - PostgreSQL: `layerfs store connect <store> <url> --user <user>
     --password-stdin`, then `layerfs store attach <store> --machine
     <machine> --dry-run` and again without `--dry-run`. The URL must work
     from inside the machine's VM: no `localhost`, and an address that does
     not change.
   - Then `layerfs store doctor <store>`: no errors.
4. **Sandbox, on the same machine.** `layerfs sandbox create <sandbox>
   --machine <machine> --image <image>`, with an image that has the
   project's toolchain ([image and environment](#3-the-sandboxs-image-and-environment)).
   One Sandbox is shared by every agent on the project. When the project
   keeps build output, the build's fixed mount names fit once per Sandbox:
   each agent that builds at the same time as another gets its own, from
   the same image ([Rust example](../examples/rust-layerfs.md#a-tasks-build)).
   Check `machine stats <machine>` before adding one.
5. **Checks before import.** One tool call, all reads:

   ```bash
   layerfs machine list --caller <caller> --with live            # the machine is ready
   layerfs store get --caller <caller> <store> --with live        # ready, reached from the Sandbox's machine
   layerfs store doctor --caller <caller> <store>                 # no errors
   layerfs project get --caller <caller> <project>                # NotFound: the name is free
   layerfs machine stats --caller <caller> <machine> --with space # room for the import
   ```

   If one fails, fix it first.
6. **Import from a clean clone.** Clone into your own scratch folder; never
   import or edit the user's working folder:

   ```bash
   git clone --depth 1 <upstream url> <scratch>/<name>     # or: git clone <the user's folder> <scratch>/<name>
   git -C <scratch>/<name> remote set-url origin <upstream url>     # after a clone of the user's folder: origin was that folder
   layerfs project init --caller <caller> <project> <scratch>/<name> --progress
   layerfs project get --caller <caller> <project>         # ready
   ```

   The folder path is absolute. Everything in it comes across: `.git`,
   hidden files, symlinks, modes; `.gitignore` filters nothing. Sockets and
   devices are refused. After import, `main` is read-only. The git index is
   written for the mounts, so `git status` in a new Workspace reads no
   tracked file. A repository imported by a LayerFS older than this reads all
   of them once in every new Workspace: run `git status` once in a Workspace,
   commit it and publish that Branch.
7. **The `setup` Branch.** Fork it and add the setup files with `file`
   calls: `/.lww` ([below](#5-the-lww-file)), additions to `.gitignore`, and
   the record in the project's agent guide ([below](#6-the-record)).

   ```bash
   layerfs branch fork --caller <caller> <project> setup main || exit
   printf '%%include .gitignore\n' | layerfs file write --caller <caller> <project> setup /.lww --create -m 'setup: merge rules' || exit
   layerfs file edit --caller <caller> <project> setup /AGENTS.md --old-string '<last line>' --new-string '<last line><LayerFS section>' -m 'setup: LayerFS record' || exit
   ```

8. **First build, on `setup`.** Mount `setup` in the Sandbox, install
   dependencies and build once, cold; write down how long each took. Commit
   the install when dependencies are committed; otherwise unmount with
   `--discard`.
9. **Publish `setup`.** Show the user `layerfs commit diff <project> setup
   --from main` and ask to publish it: `layerfs branch publish <project>
   setup --expected <main's head>` (read the head with `branch get <project>
   main`). Until it is published, fork every task from `setup`, not `main`,
   so tasks see `/.lww` and the record. With a git upstream, `setup` is
   delivered like a task, by pull request
   ([deliver](deliver.md#how-main-moves)), and `main` takes it by a sync
   once upstream merges it; fork from `setup` until then.

**Check:** `project get` is `ready`; `sandbox doctor <sandbox>` is `ok`; a
mount and `workspace exec <ws> true` work; `home doctor` has no errors.

## 3. The Sandbox's image and environment

A Sandbox runs commands in its image as an ordinary user (not root), with a
home of its own on the Sandbox's disk.

- **Choose the image** for the toolchain: `node:22-bookworm`,
  `rust:1-bookworm`, `python:3.12-bookworm`. Copy it from the host's Docker
  with `layerfs machine load-image <machine> <image>`; `layerfs machine
  images <machine>` lists what is there. Without `--image` the Sandbox runs
  the machine's own image.
- **Check it once** after creating it, and record what you found:

  ```bash
  layerfs workspace exec --caller <caller> <ws> 'echo $PATH; command -v git node cargo python3 sqlite3; nproc; free -g; df -h / /tmp $HOME'
  ```

- **A tool is missing:** commands cannot install system packages (no root).
  Recreate the Sandbox with an image that has it, or install it into
  `$HOME` (rustup, a Node tarball) and accept that it is lost when the
  Sandbox is recreated.
- **A tool is installed but not found:** pass its path on every call:
  `workspace exec <ws> '<command>' --env PATH=<dir>:/usr/bin:/bin`.
- **`/tmp` may be a small memory disk.** Point build and test scratch at the
  Workspace or `$HOME`.
- **`$HOME` is lost when the Sandbox is recreated.** Caches there
  (`~/.cargo`, `~/.npm`) are rebuildable; never keep project state there.
  An archive made on macOS for seeding `$HOME` must be made with
  `COPYFILE_DISABLE=1 tar …`, or its `._*` files break builds.

## 4. Build profile and dependencies

| Question | How to answer | What it decides |
| --- | --- | --- |
| Which is slow, installing or building? | time one cold install and one cold build in the Sandbox | what is committed, what is rebuilt |
| What does the build tool use to decide what is stale? | file times, content hashes, absolute paths, flags | whether the freshness step is needed ([work](work.md#freshness)) |
| Which platform builds it? | the artifact's target | the Sandbox (Linux), unless it must be built for this host |
| What must never be committed? | secrets, caches, other platforms' artifacts, test output | `.gitignore`, pruning, `/.lww` |

| Profile | What is kept | Example |
| --- | --- | --- |
| **Committed dependencies** | source and installed dependencies, installed in the Sandbox on `setup`; reinstall after any merge that changed the lockfile | [TypeScript](../examples/node-typescript.md) |
| **Build output kept** | output in a second Store: one build Branch of `main` in `<build-store>/<name>`, saved after `main` moves (at most once a day) by one writer, fixed mount names; task builds mount it and discard, never save | [Rust](../examples/rust-layerfs.md) |

A project for build output: import a folder holding only a README as
`<build-store>/<name>`, the source project's name in the build Store, then
`branch fork <build-store>/<name> <build> main`. Adding the second Store to a project that has one:
[change the setup later](#8-change-the-setup-later).

## 5. The `/.lww` file

`/.lww` lists paths where, when both sides of a merge changed them, the
newer write wins instead of a conflict. `%include .gitignore` takes the
ignore file's patterns.

| Path | Merge | Why |
| --- | --- | --- |
| source, manifests, lockfile | normal: conflicts show | a person decides |
| installed dependencies | newer write wins | cannot be merged by hand; rebuilt from the lockfile |
| generated and build output | newer write wins | rebuilt, never hand-merged |

- Add the lockfile only if it keeps conflicting and a person has decided
  which side wins.
- Never put hand-written files under a rule: the older side's edits are
  lost silently.
- A rule applies from the next merge on. A merge answers `overwritten`: the
  paths a rule decided. Check that list.
- `/.lww` and `.gitignore` decide nothing about what a `workspace commit`
  records: a mount is committed whole.

## 6. The record

Write the answers where the project's agents already look: a "LayerFS"
section in its agent guide (`AGENTS.md`, `CLAUDE.md` or its equivalent;
create `AGENTS.md` with `file write` if there is none), committed on
`setup`. Keep it short:

```markdown
## LayerFS
- Project: lab/web (SQLite Store `lab` on `docker`)
- Sandbox: `work` on `docker`, image node:22-bookworm; git, node, npm on PATH; /tmp 4 GB
- Dependencies: node_modules committed (installed in the Sandbox); reinstall after a lockfile change
- Build output: rebuilt per mount; staleness by content (no freshness step)
- Never committed: dist/, coverage/, .cache/
- Runs on this host (if any): <program> loads an export of lib/ in <run folder>; npm ci there on this host
- Budgets: 12 CPUs, 12 GiB; 2 builds at once (measured 2026-12-11)
- Who decides upgrades, removals, compaction: <person>
```

Change an answer with a reviewed Commit.

## 7. This host

The Sandbox `host` (a mount with `--host --path <empty folder>`) runs
commands on the user's computer with the user's files and credentials, and
nothing isolates them. Use it only for git and a pull request. A program
or a check that must run on this host runs from an export instead
([work](work.md#run-on-this-computer)): a copy on local disk, no NFS,
nothing to unmount.

A host mount is refused for a SQLite Store on another machine (`Store <store>
is on machine docker; its Workspaces mount in a Sandbox there`, `Unsupported`):
see the git delivery choice in [Decide](#1-decide).

- macOS host mounts use NFS: `--writeback` is refused, and parallel builds
  inside one fail. Build in the Sandbox.
- Linux host mounts need FUSE and are refused as root.
- Tests that need root or a device cannot run in a Sandbox: export the tree
  ([work](work.md#run-on-this-computer)) to a privileged container.

## 8. Change the setup later

Every move below keeps every Branch and Commit; ask the user first, record
the new answer ([the record](#6-the-record)), and tell the agents that use
the Store.

**Add a build Store** to a project whose build output lives in its source
Store ([why two](../experiments/rust-build-shape.md#decision)):

1. Make the new Store: a second PostgreSQL database (`store connect
   <build-store> <url> --user <role> --password-stdin`, then `store attach
   <build-store> --machine <machine>` for each machine) or a SQLite Store.
2. `project init` a folder holding only a README as
   `<build-store>/<name>`; `branch fork <build-store>/<name> <build> main`.
3. Build the first `main` build into it ([Rust](../examples/rust-layerfs.md#the-main-build)).
   That build is the migration: nothing is copied from the old target.
4. The old build project in the source Store (often `<store>/<name>-target`)
   stays until the user decides.

**Rename a PostgreSQL Store:**

1. `sandbox get <sandbox>` for each Sandbox: one whose daemons list the
   Store must go, since `store disconnect` refuses while a daemon serves it
   (`InUse`) and no call stops one daemon. Ask its users, then
   `sandbox remove` it.
2. `store disconnect <old>`; rename the database (`ALTER DATABASE <old>
   RENAME TO <new>`, with nobody connected); `store connect <new> <url of
   the new name> --password-stdin`, the same password; `store attach` each
   machine; `store doctor <new>`.
3. Recreate the Sandboxes with the same image. Their `$HOME` starts empty:
   reinstall toolchain components and fetch dependencies again.
4. Every `<old>/<name>` is now `<new>/<name>`: update the record and any
   agent guide that names the old one.

**Move a Rust build to the current shape** (stripped profile, test
executables kept, saved at most once a day): build a new build Branch with the
[main build](../examples/rust-layerfs.md#the-main-build) and point the
record at it. Old build Branches stay as they are; their mounts would be cold
for the new profile anyway.
