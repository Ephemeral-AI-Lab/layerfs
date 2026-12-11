# Setup: the choices, once per project

> **Status:** Current general guide. Suggestions, not rules; the user
> decides. The answers are written into
> [`assets/PROJECT.md`](../assets/PROJECT.md) in one Commit. Numbers are one
> lab's observations, cited with their date.

Setup is a checklist, not a script. Run it the first time you touch a
project, and again only when a choice changes.

**Contents:** [The four questions](#1-the-four-questions-for-the-user) · [Where commands run](#2-where-commands-run) · [The build profile](#3-the-build-profile-four-questions) · [The setup, in order](#4-the-setup-in-order) · [Budgets](#5-budgets-worth-recording)

## 1. The four questions for the user

| Question | Suggested default | Other option | What it costs |
| --- | --- | --- | --- |
| Where the Store lives | **SQLite, unless the user asks for PostgreSQL.** SQLite is for local work: one machine, a file, nothing to administer | PostgreSQL for distributed work, together with local work: the same Branches mounted from different machines | PostgreSQL: a server the user runs, a login saved in this home, and a URL every attached machine reaches |
| One Store or two | one Store for the project | a second Store for build output | a second Store: one more Store daemon in each Sandbox (90–270 MB; #887, 2026-12-02), and no deduplication between Stores |
| Dependencies | commit them when installing them is the slow part | install per mount from a warm cache | committing them: a dependency tree of 968 MB in 70,732 files, and the Store grew 363 MB (lab, 2026-12-03) |
| What stays warm | nothing; a mount rebuilds | build output kept in a project of its own, one writer, fixed Workspace names | output kept warm: a 28 GB test target and a cold build over 7 minutes (lab, 2026-12-08) |

Who decides is not a question: LayerFS upgrades, Branch removal, compaction
and backups are the user's; the agent proposes them with numbers.

Propose each answer with the measured cost for *this* project, ask, and
record it. When the answer is unknown, measure once (a cold install, a cold
build) and ask again.

## 2. Where commands run

**Pick the machine first.** Use the machine the user names. Otherwise:

| This computer | Machine for Sandboxes | Note |
| --- | --- | --- |
| macOS | **`docker`** (Docker Desktop's VM) | the default when the user does not say |
| macOS, user prefers it or Docker is not there | `apple-container` or `lima` (`layerfs machine create <name> apple-container\|lima`) | each is a Linux VM; check it with `machine list` and `sandbox doctor` |
| Linux | `docker` when it is installed | the same reasons: Linux Sandboxes, isolated from the host |

**Be careful with the native host** (`host`, a host mount with `--host`):
commands run directly on the user's computer, with the user's files,
processes and credentials, and nothing isolates them. Use it only for what
needs that platform or host tools (a macOS toolchain, git, a pull request),
or when the user asks.

- **macOS host mounts** are served over NFS:
  - `--host --writeback` is refused (`Unsupported`).
  - A build target inside a macOS host mount fails under parallel builds. Rust's `E0463` reproduced at `-j 4` (lab, 2026-12-09).
  - Build into a local folder, and copy the result in if it must be kept.
- **Linux host mounts** need FUSE, and are refused as root.

`layerfs home get --with platforms` shows what this computer supports;
`machine list` shows the machines and their state.

| Work | Where | Why |
| --- | --- | --- |
| reading, searching, editing | `file` calls on a Branch | no mount; each change is a Commit |
| builds and tests whose target is the Sandbox's platform | `workspace exec` in a Sandbox | isolated files, processes and network |
| host-only platforms, host toolchains, git, a pull request | `workspace mount … --host --path <empty folder>` | the host's tools and credentials |
| tests that need root, a kernel feature or a device | outside a Sandbox, from an exported tree or a privileged container | a Sandbox command is not root and has no capabilities |

A Workspace mounts a Branch in **one** Sandbox or **one** host at a time.
The host mount is refused on Windows and as root; on Linux it needs FUSE.

## 3. The build profile: four questions

| Question | How to answer | What it decides |
| --- | --- | --- |
| Which is the slow part: installing dependencies, or building? | Time one cold install and one cold build, and write both down | what is committed, and what is rebuilt |
| What does the build tool use to decide freshness? | file times, content hashes, absolute paths, flags, features | whether a freshness step is needed on mount ([work](work.md#freshness)) |
| Which platform must build it? | the target platform of the artifact | a Sandbox (on `docker` by default); a host mount only when the artifact must be built for this host's platform |
| What must never be committed? | secrets, local caches, per-platform artifacts, throwaway test output | `.gitignore`, the prune step, `/.lww` |

Two profiles cover most projects:

| Profile | What is kept | When | Cost |
| --- | --- | --- | --- |
| **Committed dependencies** | source and dependencies in one project | installing is slower than building, or the project cannot find its dependencies elsewhere | large Commits when the lockfile changes; install once per platform |
| **Build output in its own project** | source in the project, output in a project of its own (`<store>/<project>-target`, or one in a second Store) | building is the slow part | one writer, fixed Workspace names, a freshness step, pruning before each commit |

**Both profiles in one project** (one part of the tree with expensive
dependencies, another with expensive build output): apply each rule to its
part of the tree; a Commit can hold either, but keep generated output in a
Commit of its own.

A second Store for the build output, with what it costs, is worked through
in [two Stores](../examples/two-stores.md).

## 4. The setup, in order

1. **The home.** `layerfs home get`; if it answers `broken`/`missing`,
   `layerfs home init` makes the home. Keep the default root: front ends that
   use it then show the same Stores. Give a setup a private root
   (`LAYERFS_ROOT`) only when it needs isolation, and set it on every call.
2. **The machines.** Pick one as in [Where commands run](#2-where-commands-run)
   (on macOS `docker` unless the user says otherwise). `layerfs machine
   list`; start one that is stopped (`machine start <machine>`); `layerfs
   home get --with platforms` shows what this computer supports.
3. **The Store.** SQLite unless the user asks for PostgreSQL. A SQLite Store: `layerfs store create <store>`, or
   `--machine <machine>` to make it there directly. A PostgreSQL Store:
   `layerfs store connect <store> <url> --user <user> --password-stdin`, then
   `layerfs store attach <store> --machine <machine> --dry-run` and without
   `--dry-run` for every machine that runs Sandboxes. The URL is dialled
   exactly as written from every attached machine: no loopback when a
   Sandbox is another machine or VM, and an address that will not change
   (a lab's DHCP address changed on 2026-12-03 and blocked its Store).
4. **The project.** Put `/.lww`, `.gitignore` and `PROJECT.md` in the clean
   folder, then [import it](init-export.md#after-import-main-is-read-only)
   once; `main` is read-only from then on.
5. **The Sandbox.** `layerfs sandbox create <name> --machine <machine>`
   (about 0.2 s once its image is unpacked; #887, 2026-12-02); share one
   Sandbox between agents instead of making one each; `--workspaces K`
   sets how many Workspaces each of its daemons holds (1 to 256; the
   machine's setting when left out, else 16).
   Record its image: recreating a lost Sandbox with the same image is
   cheaper than another one.
6. **The first build.** On the `setup` Branch (or in the source folder
   before `project init`), run the build once cold and write down what it
   took; `main` cannot be mounted. Commit its output only when the profile
   says so.
7. **The budgets.** `layerfs machine stats <machine> --with space`;
   record processors, memory, free disk and the Store's size, with the date.
   Decide how many builds may run at once from the free memory, not from the
   core count.
8. **The record.** Fill in `PROJECT.md` and commit it on the `setup` Branch
   (or put it in the source folder before `project init`); a project with
   several agents also gets a `BRIEF.md` per piece
   ([template](../assets/BRIEF.md)).

**An existing project with no `PROJECT.md`:** create it on a `setup` Branch
(or in the source folder before the next import): copy
[`assets/PROJECT.md`](../assets/PROJECT.md), ask the four questions, fill it
in and commit it there. `main` is read-only: never write or mount it
([init and export](init-export.md#after-import-main-is-read-only)).

**Check:** `project get` is `ready`; `sandbox doctor <sandbox>` reports
`ok`; `home doctor` reports no errors; a mount and an exec of `true` work.

## 5. Budgets worth recording

| Number | Where it comes from | Why it matters |
| --- | --- | --- |
| processors, memory, free disk of each machine | `machine stats` | admission for parallel builds |
| data disk used by Stores and Sandboxes | `machine stats --with space` | an overlay takes its peak size until unmount |
| Store daemon memory per Sandbox | 90–270 MB (#887, 2026-12-02) | several Stores in one Sandbox add up |
| compiler memory per job | 0.5–1.2 GB (#887, 2026-12-02) | two builds can fill a small VM |
| the project's cold install and cold build | measured once | the profile's numbers, and the user's choice |
