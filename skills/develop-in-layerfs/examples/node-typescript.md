# Example: expensive dependencies (TypeScript, esbuild)

> **Status:** Current general guide. Measured on a TypeScript repository
> (esbuild) in the #887 lab, 2026-12-03 and 2026-12-04: LayerFS 2.0, a
> PostgreSQL Store, a macOS host mount. pnpm, Yarn Plug'n'Play and framework
> build caches were not measured.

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
| Platform | the build ran on a macOS host mount: the bundler's native packages are that platform's |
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
| host mount | 1 s |
| build script writing `lib/` | 1 s; `lib/` is 9 files, 6.2 MB |
| type check | 11 s |
| one page's tests | 3 s |
| one whole task (37 source paths, several build and review rounds, one delivery) | the Store grew 13.5 MB |

`node_modules` is the only large part, and it is stored once.

## The loop

```text
layerfs branch fork <store>/<repo> <task> main
layerfs file edit <store>/<repo> <task> /src/app.ts --old-string ... --new-string ... -m ...
layerfs workspace mount <store>/<repo> <task> --host --path /abs/empty --name <task>
(cd /abs/empty && node scripts/build.mjs && npm test)
layerfs workspace unmount host:<task> --discard
```

The edits are already Commits on the Branch; `--discard` drops only the
build and test output the mount made. For the next edit, edit again and
remount: a host mount takes about a second.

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
- **The install is one platform's.** A Linux Sandbox needs its own install of
  the platform-specific packages; the option is to install per mount from a
  warm cache in the Sandbox's home, and to keep that install out of the
  Store.
