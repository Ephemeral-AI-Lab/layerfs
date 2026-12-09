# Several repositories and several agents

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. How to lay out
> and run work on LayerFS (Rust), dsh-layerfs (its TypeScript plugin for
> DeepSeek Harness), or both, with one agent or many. Built from the
> single-repository measurements in [rust.md](rust.md) and [node.md](node.md);
> a run across both repositories has not been measured yet.

## One Store, one project per repository

| Store | Project | Layout |
| --- | --- | --- |
| `<store>` | `<store>/layerfs` | Rust source ([rust.md](rust.md)) |
| `<build>`, a second Store | `<build>/layerfs-target` | Rust build output: `base`, `mac-base` ([rust.md](rust.md)) |
| `<store>` | `<store>/dsh-layerfs` | Node, one project: source and `node_modules`, with `/.lww` = `%include .gitignore`; `lib/` is rebuilt in each mount, never committed ([node.md](node.md)) |

Do not give each repository its own Store:

- Every Store runs its own daemon (90–270 MB) in each Sandbox that mounts
  it; projects in one Store share one daemon.
- A Node repository's `node_modules` changes only with its dependencies and
  deduplicates across Branches, so it needs no separate history or reset.
- Rust build output is the exception: it grows with every build and is
  mounted most of the time, so it gets a second Store from the start
  ([rust.md](rust.md#why-target-gets-its-own-project-and-its-own-store)).

Import each repository once from a fresh clone (`project init`). For a Node
repository, add `/.lww` in one Commit and list `.lww` in the clone's
`.git/info/exclude` so git does not show it as untracked.

## Which repositories a task touches

| Task | Projects to fork | Builds | Where the consumer gets LayerFS |
| --- | --- | --- | --- |
| **LayerFS only** | `layerfs`, `layerfs-target` (`base` and/or `mac-base`) | [rust.md](rust.md): Linux in a Sandbox, macOS on a host mount, privileged tests on an export | not applicable |
| **dsh-layerfs only** | `dsh-layerfs` | Node on the macOS host mount ([node.md](node.md)) | the installed runtime it already pins, or `DSH_LAYERFS_CLI`/`_DAEMON`/`_BUNDLE` pointed at a LayerFS build of `main` |
| **Both** | all three | both of the above | `DSH_LAYERFS_*` pointed at the LayerFS task Branch's build |

A LayerFS-only change that alters the call surface (`calls.json`, answer
shapes, refusals) can still break dsh-layerfs: read how dsh-layerfs uses the
changed call (`layerfs file grep <store>/dsh-layerfs main <call name> /src`)
before deciding it is LayerFS only.

## Splitting work between agents

Use as many agents as the task has independent pieces: pieces that touch
different files and do not need each other's results. One agent is right for
a small or tightly coupled change.

- **Branches: own or shared.** The lead forks the task Branch (`<task>`).
  Each agent either forks its own from it (`<task>-<piece>`) in every project
  its piece touches, or co-develops `<task>` with another agent: Commits
  merge with what the other committed, source conflicts surface for reading,
  and generated paths go through `/.lww` (for Rust build output, see
  [two agents on one Branch](rust.md#two-agents-on-one-branch)).
- **Sandboxes are shared.** One Sandbox holds Workspaces of every project in
  its Stores, 16 per daemon by default (`sandbox create --workspaces`, 1 to
  256), so several agents can work in one. Each agent keeps its own stable
  Workspace names (`<agent>-src`, `<agent>-target`, `<agent>-dsh`). Agents
  read each other's work with `file read` and `file grep`.
- **Contract first.** When one piece consumes what another defines (a call's
  arguments and answer, a file format), the lead writes that contract onto
  `<task>` before the pieces fork. A consumer reads the producer's current
  state straight from the Store, with no mount and no copy:

  ```text
  layerfs file read <store>/layerfs <task>-<piece> <path>
  ```

- **Integrate on the task Branch.** As each piece is done, the lead merges it
  in and builds the result once:

  ```text
  layerfs branch merge <store>/<repo> <task> <task>-<piece> -m 'merge <piece>'
  ```

  Source conflicts surface for reading; generated paths decide themselves
  through `/.lww`. For Rust build output, either merge it the same way (each
  piece built in its own folder, [rust.md](rust.md#two-agents-on-one-branch))
  or rebuild on `<task>` from a fork of `base`. Sync an existing Workspace
  before building ([rust.md](rust.md#keep-it-small-and-warm)). Unmount a
  piece's Workspaces as soon as it is merged.
- **Shared limits.** Heavy Linux builds share one Docker VM's memory: admit
  them by its free memory ([rust.md](rust.md#keep-it-small-and-warm)). On a macOS host only one task can use the fixed
  `mac-base` folders at a time; others use their own folders and pay a small
  first rebuild ([rust.md](rust.md#on-a-macos-host-mount)).

## Running a multi-agent task

S1 (#896, 2026-12-03) ran eight agents in one shared Sandbox for about two
hours and stopped on the usage budget before integration. What to set up
from the start:

- **The brief every piece gets** states: its Branch names and Workspace
  names; source only through `file` calls; the build commands with their
  environment; when to commit build output and when to `--discard`; the
  build timestamp guidance in [rust.md](rust.md#keep-it-small-and-warm);
  the build slot for compiles and for measurements (a result says whether
  other builds ran while it was measured), waited for in the background;
  what to do when its Sandbox is lost (recreate it at once,
  [workflow.md](workflow.md#when-a-sandbox-is-lost)); its own scratch folder outside every mount (pieces that
  shared one put helpers beside each other's files); and where to log
  friction.
- **A friction log** in one shared file: time, piece, call, what happened,
  and a class (product bug, usability, known issue, agent mistake). It is the
  run's main output for the tool, so record awkward calls instead of quietly
  working around them.
- **A handoff file kept current from the start** (each piece's Branch heads,
  merged or not, what passed, what remains, what is mounted, the commands to
  resume), so stopping early costs nothing.
- **Size the run to the budget.** Keep room for integration (merges, one
  build, the tests), the proofs, the review and the pull request; with too
  little left, stop pieces early, commit what they have, and hand off.
- **Close the run**: unmount everything, keep the task Branches as the
  record (no `branch remove` or `store compact` unless the owner asks), and
  post the storage numbers and the friction log by class on the
  tracking issue.

## The loop for a change in both repositories

1. **Fork the same task name** in every project it touches:

   ```text
   layerfs branch fork <store>/layerfs        <task> main
   layerfs branch fork <build>/layerfs-target <task> base
   layerfs branch fork <build>/layerfs-target <task>-mac mac-base
   layerfs branch fork <store>/dsh-layerfs    <task> main
   ```

2. **Contract first** in the LayerFS Branch: the changed calls in
   `calls.json` and their architecture pages.
3. **LayerFS side** as in [rust.md](rust.md). It hands the Node side three
   artifacts: the macOS `layerfs` and `layerfs-daemon`, and the Linux bundle
   (`tools/linux_bundle.py seal --dest <build folder>`, which needs Docker
   and a git checkout root, so run it on the host mount).
4. **dsh-layerfs side on the host mount.** Its live tests need the CLI and a
   LayerFS home, and its end-to-end tests need its dev server, Playwright and
   a browser:

   ```text
   DSH_LAYERFS_CLI=<built layerfs> DSH_LAYERFS_DAEMON=<built layerfs-daemon> \
   DSH_LAYERFS_BUNDLE=<bundle>/<version>/linux-<arch>/ \
   DSH_LAYERFS_FOLDER=<private folder> node scripts/dev.mjs --port <private port>
   ```

   Use a private folder and port, never the running app's.
5. **Iterate against one build.** Change LayerFS, rebuild the CLI and daemon
   (a warm `mac-base` fork rebuilds a small change in seconds), rerun the
   dsh-layerfs tests the change touches. Source edits are already on both
   Branches, since each `file` call is a Commit; unmount the build mounts
   with `--discard` ([node.md](node.md#the-loop)). The two Branch heads
   together record which LayerFS build the UI was tested with.
6. **Deliver in order.** Publish the LayerFS task to `<store>/layerfs`
   `main` first (with its Linux mount proof when it touches mount code),
   then the dsh-layerfs one, which records the LayerFS commit it was tested
   with. Each publish merges onto the latest `main`, adds one git commit and
   publishes with `--expected`; GitHub then follows each project by
   fast-forward, LayerFS first
   ([sync-and-publish.md](sync-and-publish.md#publish-a-branch-to-main)).

## Pitfalls

- **`node_modules` is platform-specific.** dsh-layerfs depends on esbuild,
  which installs a binary for the platform that ran the install. A
  `node_modules` committed from macOS fails in a Linux Sandbox and the
  reverse. Install, build and test it on one platform: the macOS host mount,
  since its tests need it anyway.
- **Two builds in one Rust build folder.** A newer-write-wins merge of one
  shared folder can leave files from both builds; Cargo usually rebuilds what
  is stale. Give each agent its own folder and merge those instead.
- **Memory.** The Node dev server and browser run on the host; Rust builds
  run in the Docker VM.
