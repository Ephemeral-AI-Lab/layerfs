# Setup: once per project

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. Suggestions,
> not rules: the user decides, and the answers go into a "LayerFS" section
> of the project's agent guide ([the record](#7-the-record)). Numbers are one lab's
> observations, cited with their date.

Setup is a checklist, not a script. Run it the first time you touch a
project, and again only when a choice changes.

**Contents:** [Decide](#1-decide-with-the-user) · [Machines](#2-machines) · [Build profile](#3-the-build-profile) · [The setup, in order](#4-the-setup-in-order) · [The Sandbox's environment](#5-the-sandboxs-environment) · [Budgets](#6-budgets) · [The record](#7-the-record)

## 1. Decide, with the user

| Choice | Suggested default | Other option | What the other option costs |
| --- | --- | --- | --- |
| Machine for Sandboxes | the one the user names; else `docker` (on macOS Docker Desktop's VM) | `apple-container` or `lima` on macOS; this host only for what needs it ([machines](#2-machines)) | a VM of your own to create and start |
| Where the Store lives | **SQLite, unless the user asks for PostgreSQL**: local work, one machine, a file, nothing to administer | PostgreSQL for distributed work: the same Branches mounted from different machines, together with local work | a server the user runs, a login saved in the home, a URL every attached machine reaches |
| One Store or two | one Store; source and build output as two projects in it | a second Store for build output, when it must be compacted, backed up or dropped apart from the source | one more Store daemon in each Sandbox (90–270 MB; #887, 2026-12-02), no deduplication across Stores, a backup decision of its own |
| Dependencies | commit them when installing is the slow part | install per mount from a warm cache in the Sandbox's home | committed: 968 MB in 70,732 files, the Store grew 363 MB (lab, 2026-12-03) |
| What stays warm | nothing; a mount rebuilds | build output on a build Branch of `<project>-target`, one writer, fixed Workspace names | a 28 GB test target, a cold build over 7 minutes (lab, 2026-12-08) |

Propose each answer with the measured cost for *this* project, ask, and
record it. When the cost is unknown, measure once (a cold install, a cold
build) and ask again. Upgrades, Branch removal, compaction and backups are
not questions: they are the user's, and the agent proposes them with
numbers.

## 2. Machines

| This computer | Sandboxes run on | How |
| --- | --- | --- |
| macOS | **`docker`** unless the user says otherwise | Docker Desktop running; `layerfs machine list` shows it |
| macOS, the user prefers it or Docker is absent | `apple-container` or `lima` | `layerfs machine create <name> apple-container\|lima [--cpus N] [--memory 8G] [--disk 60G]`, then `machine start <name>` |
| Linux | `docker` when it is installed | the same reasons: Linux Sandboxes, isolated from the host |

**Be careful with this host** (the Sandbox `host`, a mount with `--host`):
commands run on the user's computer with the user's files, processes and
credentials, and nothing isolates them. Use it only for git, a pull
request, or a check that needs this host's platform, or when the user asks.

- **macOS host mounts** are served over NFS: `--writeback` is refused
  (`Unsupported`), and a build target inside one fails under parallel builds
  (Rust `E0463` at `-j 4`, lab, 2026-12-09). Build in the Sandbox.
- **Linux host mounts** need FUSE and are refused as root.
- Tests that need root, a kernel feature or a device run outside a Sandbox
  (a Sandbox command is not root and has no capabilities): export the tree
  to a privileged container.

`layerfs home get --with platforms` shows what this computer supports.

## 3. The build profile

| Question | How to answer | What it decides |
| --- | --- | --- |
| Which is slow: installing dependencies, or building? | time one cold install and one cold build in the Sandbox | what is committed, what is rebuilt |
| What does the build tool use for freshness? | file times, content hashes, absolute paths, flags, features | whether a freshness step is needed ([work](work.md#freshness)) |
| Which platform builds it? | the artifact's target platform | the Sandbox (Linux), unless the artifact must be built for this host |
| What must never be committed? | secrets, local caches, other platforms' artifacts, test output | `.gitignore`, the prune step, `/.lww` |

| Profile | What is kept | When | Cost |
| --- | --- | --- | --- |
| **Committed dependencies** | source and dependencies in one project | installing is slower than building | a large Commit when the lockfile changes; install on one platform ([example](../examples/node-typescript.md)) |
| **Build output in its own project** | output on a build Branch of `<store>/<project>-target` (or a project in a second Store) | building is the slow part | one writer, fixed names, a freshness step, pruning before each commit ([example](../examples/rust-layerfs.md)) |

Both in one project: apply each rule to its part of the tree, and keep
generated output in a Commit of its own.

## 4. The setup, in order

Machine first, then the Store on it, then a Sandbox on the same machine,
and only then the import: each step needs the one before it, and a missing
tool or a full disk shows up before the import rather than after it.

1. **Decide with the user** ([decide](#1-decide-with-the-user)): machine,
   Store, dependencies, what stays warm.
2. **The home.** `layerfs home get`; if it is `missing`, `layerfs home init`.
   Keep the default root (`~/.layerfs`); set `LAYERFS_ROOT` on every call
   only when a setup needs isolation.
3. **The machine.** As in [machines](#2-machines): `layerfs machine list
   --with live`; `layerfs machine start <m>` for one that is stopped. Read
   its [budgets](#6-budgets) now with `layerfs machine stats <m> --with
   space`: they decide how many builds fit, and whether the import fits.
4. **The Store, on that machine.** SQLite:
   `layerfs store create <store> --machine <m>`. PostgreSQL:
   `layerfs store connect <store> <url> --user <user> --password-stdin`, then
   `layerfs store attach <store> --machine <m> --dry-run`, and again without
   `--dry-run`, for every machine that runs Sandboxes. The URL is dialled as
   written from every attached machine: no loopback when the Sandbox is in a
   VM, and an address that does not change (a lab's DHCP address changed on
   2026-12-03 and blocked its Store). Then `layerfs store doctor <store>`.
   A second Store for build output is made the same way, under another name.
5. **The Sandbox, on the same machine.** `layerfs sandbox create <name>
   --machine <m> [--image I]` (about 0.2 s once the image is unpacked; #887,
   2026-12-02). Share one between agents; `--workspaces K` sets how many
   Workspaces each daemon holds (default 16). Check
   [its environment](#5-the-sandboxs-environment) before going on.
6. **The import.** Put `/.lww`, `.gitignore` and the agent guide's LayerFS
   section in the clean folder, run
   [the checks before import](init-export.md#before-the-import), then
   [import it](init-export.md#import-project-init) once; `main` is
   read-only from then on. With build output kept, also import a
   `<project>-target` project (a folder holding a short README) and fork its
   build Branch.
7. **The first build.** On a `setup` Branch: mount in the Sandbox, build
   cold, write down what it took. Commit output only when the profile keeps
   it.
8. **The record** ([below](#7-the-record)), on the `setup` Branch.

**Check:** `project get` is `ready`; `sandbox doctor <sandbox>` is `ok`;
`home doctor` reports no errors; a mount and `workspace exec <ws> true` work.

## 5. The Sandbox's environment

A Sandbox runs commands in its image as an ordinary user, with a home of its
own. Check once, record it, and do not assume:

```text
layerfs workspace exec <sandbox>:<n> 'echo $PATH; command -v cargo node git sqlite3; nproc; free -g; df -h / /tmp $HOME'
```

- **Tools on `PATH`.** An image's own environment settings may not reach the
  command; in one run the Rust toolchain was installed but not on `PATH`, and
  `sqlite3` was absent (Quarry, F01/F02). Pass what is missing with
  `--env K=V` on every `exec`, or set it at the start of the command.
- **`/tmp` may be a small tmpfs** (3.9 GB in that run). Point build and test
  scratch at the Workspace or the Sandbox's home instead.
- **The home is the Sandbox's disk.** Package caches there (`~/.cargo`,
  `~/.npm`) are rebuildable and are lost when the Sandbox is recreated;
  never keep project state there. A seed tar made on macOS must be made with
  `COPYFILE_DISABLE=1`, or its `._*` files break a cold build.
- **Record the image.** A lost Sandbox is recreated with the same name and
  image ([diagnose](diagnose.md#common-failures)).

## 6. Budgets

| Number | Where from | Why |
| --- | --- | --- |
| processors, memory, free disk of each machine | `layerfs machine stats <m> --with space` | how many builds and test runs fit at once |
| Store daemon per Sandbox | 90–270 MB (#887, 2026-12-02) | several Stores in one Sandbox add up |
| compiler memory per job | 0.5–1.2 GB (#887, 2026-12-02) | two parallel builds can fill a small VM |
| the cold install and cold build | measured once | the profile's numbers and the user's choice |

Decide how many builds run at once from free memory, not the core count.

## 7. The record

The answers go where the project's agents already look: a "LayerFS" section
of its agent guide (`AGENTS.md`, `CLAUDE.md` or its equivalent; create
`AGENTS.md` if there is none), committed with the setup. Keep it short:

| Line | Example |
| --- | --- |
| Project and Store | `shop/web`, SQLite on `docker` |
| Sandbox | `web` on `docker`, image `<image>`; `PATH` and `/tmp` as checked |
| Build profile | dependencies committed / output on build Branch `<b>` of `shop/web-target`; freshness by content hash / file times |
| Platform | Linux in the Sandbox; host mount only for git and the pull request |
| Never committed | `dist/`, `coverage/`, `.cache/` |
| Budgets | 12 CPUs, 12 GiB, 2 builds at once (measured 2026-12-11) |
| Who decides | `<person>`: upgrades, removals, compaction, backups |

Change an answer with a reviewed Commit, never in the background.
