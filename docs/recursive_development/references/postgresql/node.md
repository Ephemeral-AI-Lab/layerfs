# Node: one project with `node_modules`

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. Measured on
> dsh-layerfs (TypeScript, built with esbuild) in the #887 lab: a PostgreSQL
> Store, a macOS host mount, LayerFS 2.0, on 2026-12-03 and 2026-12-04.
> pnpm, Yarn Plug'n'Play and frameworks with large build caches have not been
> measured.

## Why one project

Node finds packages by looking for `node_modules` in the importing file's
folder and each folder above it, so `node_modules` must sit inside (or
above) the source tree. There is no setting like Cargo's `CARGO_TARGET_DIR`,
and a Sandbox cannot mount one Workspace inside another, so `node_modules`
cannot come from a second project. `NODE_PATH` serves only CommonJS
`require`, not ES modules or most bundlers.

Keeping it in the project is cheap:

- It changes only when dependencies change, not on every build, so most
  Commits do not touch it.
- The same package versions repeat across Branches and are stored once, so a
  fork costs nothing and a lockfile change adds only the changed packages.
- Every tool finds it where it expects it, and a mount comes with its
  dependencies installed.

## Measured on dsh-layerfs

| Step | Result |
| --- | --- |
| Import from a fresh clone after `npm ci` | `node_modules` is 968 MB in 70,732 files; with `.git`, the Store grew 363 MB |
| Fork | no bytes: a fork shares every object with `main` |
| Sync from GitHub, no dependency change | 16 s |
| Host mount | 1 s |
| `node scripts/build.mjs`, which writes `lib/` | 1 s; `lib/` is 9 files, 6.2 MB |
| `tsc` | 11 s |
| The Doctor page's tests | 3 s |
| One whole task (#76: 37 source paths changed, several build and review rounds, one delivery) | the Store grew 13.5 MB, other lab work in the same window included |

`node_modules` is the only large part, and it is stored once. Build output
is small and rebuilds in about a second, so keeping it in the Store, or in a
second Store as Rust does, would gain nothing.

## Layout

| Path | Committed | Merge |
| --- | --- | --- |
| source, `package.json`, the lockfile | yes | normal; add the lockfile to `/.lww` only if it keeps conflicting |
| `node_modules/` | yes, by the install step only | newer-write-wins through `/.lww` |
| build output (`lib/`, `dist/`) and test output | no: each mount rebuilds it in seconds | newer-write-wins through `/.lww`, if one is ever committed |
| `.gitignore` | yes | normal |
| `/.lww` | yes | normal; one line: `%include .gitignore` |

Create `.gitignore` (`node_modules/`, `lib/`, `dist/`, `build/`,
`coverage/`, `.cache/`, `*.log`) and `/.lww` in the project's first step,
before any parallel work, and list `.lww` in the clone's `.git/info/exclude`
so git does not show it as untracked. See the
[merge rules](../../../../.agents/skills/layerfs-js-sdk/references/rules/lww.md).

**Nothing keeps build output out of a Commit except how you work.** A
`workspace commit` saves everything the mount changed. `.gitignore` and
`/.lww` filter nothing: `/.lww` changes only how those paths merge. Commit
build output only if it takes minutes to rebuild and a later step needs it,
and then in a Commit of its own.

## The loop

Edit with `file` calls, and build in a mount you then discard:

```text
layerfs branch fork <store>/<repo> <task> main
layerfs file edit <store>/<repo> <task> /src/app.ts --old-string … --new-string … -m …
layerfs workspace mount <store>/<repo> <task> --host --path <empty folder> --name <task>
(cd <empty folder> && node scripts/build.mjs && npm test)
layerfs workspace unmount host:<task> --discard   # drops lib/ and test output; the edits are already on the Branch
```

For the next edit, edit and mount again: the mount takes about a second.

**Never commit a mount that has built.** A mounted Workspace sees `file`
edits made after the mount only at its next `workspace commit`
([rule 5](../../SKILL.md#rules)), and that commit also saves `lib/` and the
test output. That is how a task once swept `lib/` into its Branch and its
first delivery Branch. To keep a mount for a run of edits (a dev server, for
example), remove what the build wrote (`rm -rf lib`) and check that
`workspace changes` lists only paths you mean to save before each
`workspace commit`.

Install dependencies in a mount of their own:

```text
layerfs workspace mount <store>/<repo> <task> --host --path <empty folder> --name <task>-install
(cd <empty folder> && npm ci)                       # first time, or after a lockfile change
layerfs workspace changes host:<task>-install       # node_modules/ and the lockfile only
layerfs workspace commit host:<task>-install -m 'install dependencies'
layerfs workspace unmount host:<task>-install
```

Before the git commit at delivery, check that
`layerfs commit diff <store>/<repo> <task>-pub --from main` lists only
source paths ([sync-and-publish.md](sync-and-publish.md#publish-a-branch-to-main)).

## Where to build

Packages with native binaries (esbuild, sharp, koffi and others) install
for the platform that ran `npm ci`, so a `node_modules` committed from macOS
fails in a Linux Sandbox, and the reverse. Install, build and test on one
platform:

- **dsh-layerfs: the macOS host mount**, since its tests need macOS anyway
  ([multi-repo.md](multi-repo.md#pitfalls)).
- **A project that runs on Linux: a Sandbox** from an image with Node. Mount
  with `--sandbox <sandbox> --name <agent>-src` instead of `--host`, run the
  commands with `workspace exec`, and still unmount with `--discard` after
  the build.

Some tools cannot read files on a macOS host mount: a desktop app's preview
launcher got `EPERM` on a script there. Start the dev server from a shell
instead.

Point package-manager caches into the tree (for example
`--env npm_config_cache=/layerfs/workspaces/<agent>-src/.npm-cache`, listed in
`.gitignore`) or into the Sandbox's home, so an install does not download
again in every Sandbox.

## Searching

`file grep` and `file glob` search the whole Branch, `node_modules` and
build output included. Give the source folders as paths, and exclude
`node_modules`:

```text
layerfs file grep <store>/<repo> <task> 'createServer' /src /test --exclude node_modules
layerfs file glob <store>/<repo> <task> '**/*.test.ts' --exclude node_modules
```

`--exclude` takes one glob per call. Runtimes older than `main` also take
only one path, so search each folder in its own call
([#899](https://github.com/Ephemeral-AI-Lab/layerfs/issues/899)).

## When to split after all

- **Build caches that change on every build** (a framework's build cache,
  coverage output): leave them uncommitted (unmount with `--discard` after
  saving what you need) or move them to a cache project the way Rust moves
  `target/` ([rust.md](rust.md)).
- **A very large monorepo with frequent dependency changes**, where
  `node_modules` history dominates the Store: use pnpm with its store
  (`store-dir`) in a second project. `node_modules` in the tree then holds
  links or small copies; hard links do not cross two mounts, so set pnpm's
  `package-import-method` accordingly.
- **Yarn Plug'n'Play projects** have no `node_modules`: the zipped package
  cache can live in a second project, leaving a small loader file in the tree.

Before choosing a split for a real project, measure fork cost, install time
and search noise for both layouts on that project.
