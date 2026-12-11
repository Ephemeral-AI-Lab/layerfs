# Example: expensive dependencies (TypeScript, esbuild)

> **Status:** Current general guide. Measured on a TypeScript repository
> (esbuild) in the #887 lab, 2026-12-03 and 2026-12-04: LayerFS 2.0, a
> PostgreSQL Store. That run built on a macOS host mount; the tool calls below
> builds in a Docker Sandbox instead (owner, 2026-12-11), which was not
> timed on this repository. pnpm, Yarn Plug'n'Play and framework build
> caches were not measured.

## When

Installing dependencies is the slow part; building is cheap. The dependency
tree must sit inside the source tree, because the ecosystem finds it by
walking up from the importing file.

## The setup checklist, answered

| Question | Answer |
| --- | --- |
| Slow part | installing: `node_modules` is 968 MB in 70,732 files |
| Dependencies | committed with the source, written only by the install step, from one platform |
| Build | cheap: the bundler 1 s, the type checker 11 s; output (`lib/`, `.dev*/`) is never committed |
| Freshness | the bundler and the type checker use content and configuration, not only times |
| Platform | Linux in a Docker Sandbox: install, build and test there, so the committed `node_modules` holds Linux's native packages (the bundler's binary is per platform). A macOS host mount only when the artifact must be built for macOS, and then do not commit `node_modules` from both platforms |
| Merge | `/.lww` = `%include .gitignore` for `node_modules/` and generated output |

## The layout

| Path | Committed | Merge |
| --- | --- | --- |
| source, `package.json`, the lockfile | yes | normal; add the lockfile to `/.lww` only if it keeps conflicting |
| `node_modules/` | yes, by the install step only | newer-write-wins through `/.lww` |
| build output (`lib/`, `dist/`) and test output | no; a mount rebuilds it in seconds | newer-write-wins, if it is ever committed |
| `/.lww` | yes, one line | normal |

`/.lww`:

```text
%include .gitignore
```

`.gitignore` lists `node_modules/`, `lib/`, `dist/`, `coverage/`, `.cache/`
and `*.log`; list `.lww` in the clone's `.git/info/exclude` so git does not
show it as untracked.

## Measured

| Step | Result |
| --- | --- |
| import from a fresh clone after the install | 968 MB in 70,732 files; the Store grew 363 MB with `.git` |
| fork | no bytes: a fork shares every object with `main` |
| sync from upstream, no dependency change | 16 s |
| mount (a macOS host mount in this run) | 1 s |
| build script writing `lib/` | 1 s; `lib/` is 9 files, 6.2 MB |
| type check | 11 s |
| one page's tests | 3 s |
| one whole task (37 source paths, several build and review rounds, one delivery) | the Store grew 13.5 MB |

`node_modules` is the only large part, and it is stored once.

## Each tool call

```bash
# once: fork
export LAYERFS_CALLER=<agent>_<session id>
layerfs branch fork <store>/<repo> <task> main

# edit: one Commit per edit
export LAYERFS_CALLER=<agent>_<session id>
layerfs file edit <store>/<repo> <task> /src/app.ts --old-string ... --new-string ... -m ...

# build and test: mount, run, always unmount
export LAYERFS_CALLER=<agent>_<session id>
layerfs workspace mount <store>/<repo> <task> --sandbox <sandbox> --name <task> || exit
layerfs workspace exec <sandbox>:<task> 'node scripts/build.mjs && npm test' --stream
rc=$?
layerfs workspace unmount <sandbox>:<task> --discard
exit $rc
```

Each block is one Bash tool call.

Edit with `file` calls, never in the mount: the edits are already Commits on
the Branch, and `--discard` drops only the build and test output the mount
made. For the next edit, edit again and remount; a mount takes well under a
second. The Sandbox runs on `docker` unless the user named another machine
([setup](../references/setup.md#2-machines)); a host mount is for
git and the pull request.

## Check

- `workspace status` inside the mount lists only generated output, never a
  source edit (edits are committed by the `file` call).
- `commit diff <project> <task> --from main` lists source paths only.
- A dependency change is one Commit that touches the lockfile and
  `node_modules` together.

## Pitfalls

- **A dependency update is one reviewed Commit.** Two agents installing
  different versions into `node_modules` make a tree nobody reviewed.
- **Reinstall after a merge that changed the lockfile**, before the next
  build.
- **Nothing keeps generated output out of a Commit except how you work.**
  `.gitignore` and `/.lww` filter nothing from a `workspace commit`.
- **The install is one platform's.** Install in the Sandbox, so the
  committed tree is Linux's. A project that must also build on macOS installs
  per mount from a warm cache in the Sandbox's home instead, and keeps that
  install out of the Store.
