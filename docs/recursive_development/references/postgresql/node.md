# Node: one project with `node_modules`

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. The layout follows the
> documented JS SDK pattern (a Workspace Commit saves `node_modules` and
> build output; `/.lww` decides generated paths). It has not been measured on
> a real Node project in LayerFS 2.0; the costs below are expectations, not
> measurements.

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

## Layout

| Path | Committed | Merge |
| --- | --- | --- |
| source, `package.json`, the lockfile | yes | normal; add the lockfile to `/.lww` only if it keeps conflicting |
| `node_modules/` | yes | newer-write-wins through `/.lww` |
| build output (`dist/`, a framework's build folder) | yes, whenever useful | newer-write-wins through `/.lww` |
| `.gitignore` | yes | normal |
| `/.lww` | yes | normal; one line: `%include .gitignore` |

Create `.gitignore` (`node_modules/`, `dist/`, `build/`, `coverage/`,
`.cache/`, `*.log`) and `/.lww` in the project's first step, before any
parallel work. LayerFS still stores everything `.gitignore` lists; `/.lww`
changes only how those paths merge. See the
[merge rules](../../../../.agents/skills/layerfs-js-sdk/references/rules/lww.md).

## The loop

```text
layerfs sandbox create <sandbox> --machine docker --image <image with node>   # once; shared
layerfs branch fork <store>/<repo> <task> main
layerfs workspace mount <store>/<repo> <task> --sandbox <sandbox> --name <agent>-src
layerfs workspace exec <sandbox>:<agent>-src 'npm ci'           # first time, or after a lockfile change
layerfs workspace commit <sandbox>:<agent>-src -m 'install dependencies'
layerfs file edit <store>/<repo> <task> /src/app.js --old-string … --new-string … -m …
layerfs workspace commit <sandbox>:<agent>-src -m sync          # brings the edit into the mount
layerfs workspace exec <sandbox>:<agent>-src 'npm test'
```

Point package-manager caches into the tree too (for example
`--env npm_config_cache=/layerfs/workspaces/<agent>-src/.npm-cache`, listed in
`.gitignore`) or into the Sandbox's home, so an install does not download
again in every Sandbox.

## Searching

`file grep` and `file glob` search the whole Branch, `node_modules` included.
Exclude it:

```text
layerfs file grep <store>/<repo> <task> 'createServer' /src --exclude 'node_modules/**'
layerfs file glob <store>/<repo> <task> '**/*.test.js' --exclude 'node_modules/**'
```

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
