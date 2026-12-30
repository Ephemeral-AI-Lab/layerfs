# Example: expensive dependencies (TypeScript)

> **Status:** Current general guide.

Installing is the slow part (`node_modules` of about 1 GB in 70,000 files);
building is cheap (a bundler in seconds, the type checker in about 10 s).
The dependency tree must sit inside the source tree, because Node finds it
by walking up from the importing file. Add `--caller <caller>` to every
call.

## Setup answers

| Question | Answer |
| --- | --- |
| Slow part | installing |
| Dependencies | `node_modules` committed, installed in the Sandbox (Linux), written only by the install step |
| Build output | `lib/`, `dist/`: never committed; a mount rebuilds it in seconds |
| Staleness | the bundler and type checker read content: no freshness step |
| Machine and image | `docker`, image `node:22-bookworm` |
| Merge rules | `/.lww` with `%include .gitignore`: `node_modules/` and output take the newer write |

`.gitignore` lists `node_modules/`, `lib/`, `dist/`, `coverage/`, `.cache/`.
`node_modules` is still committed: `.gitignore` filters nothing in LayerFS;
it only feeds `/.lww`.

## First install, on the `setup` Branch

Import from a clean clone **without** `node_modules` (an install made on
macOS holds macOS binaries), then install in the Sandbox and commit.
Keep each install Workspace private and stop all writers before committing.
Unmount stops running commands and drops all uncommitted changes, including
writes made after the Commit.

```bash
layerfs workspace mount --caller <caller> <project> setup --sandbox <sandbox> --name setup-install || exit
layerfs workspace exec --caller <caller> <sandbox>:setup-install 'npm ci > $HOME/setup-install.log 2>&1; rc=$?; tail -20 $HOME/setup-install.log; exit $rc' || {
  rc=$?
  layerfs workspace unmount --caller <caller> <sandbox>:setup-install || exit
  exit "$rc"
}
layerfs workspace commit --caller <caller> <sandbox>:setup-install -m 'setup: npm ci (linux)' || exit
layerfs workspace unmount --caller <caller> <sandbox>:setup-install
```

Repeat the install on the task Branch after any merge that changed
`package-lock.json`. Keep the lockfile and `node_modules` together.

If `workspace commit` fails in either install example, the block exits
with its status and leaves the Workspace mounted. Check
`workspace status <ws>` and `commit list <project> <branch>`. A Commit can
land even if its reply is lost. If the error reports an attempt key, use
`commit get <project> --attempt <attempt>`. A `NotFound` reply can mean
the Commit is still running. Do not repeat the write on that basis.

## Each task

```bash
# edit: one Commit per edit
layerfs file edit --caller <caller> <project> <task> /src/app.ts --old-string '<old>' --new-string '<new>' -m '<why>'
```

```bash
# build and test: mount, run, always unmount
layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <task> || exit
rc=0
layerfs workspace exec --caller <caller> <sandbox>:<task> '{ npm run build && npm test; } > $HOME/<task>.log 2>&1; rc=$?; tail -40 $HOME/<task>.log; exit $rc' || rc=$?
layerfs workspace unmount --caller <caller> <sandbox>:<task> || exit
exit "$rc"
```

Unmount drops the build and test output. The edits are already Commits
on the Branch.

```bash
# add a package: read package.json first, someone may have added it already
layerfs file grep --caller <caller> <project> <task> --fixed '"<package>"' /package.json || exit
layerfs workspace mount --caller <caller> <project> <task> --sandbox <sandbox> --name <task>-install || exit
layerfs workspace exec --caller <caller> <sandbox>:<task>-install 'npm install <package> > $HOME/<task>-install.log 2>&1; rc=$?; tail -20 $HOME/<task>-install.log; exit $rc' || {
  rc=$?
  layerfs workspace unmount --caller <caller> <sandbox>:<task>-install || exit
  exit "$rc"
}
layerfs workspace commit --caller <caller> <sandbox>:<task>-install -m 'deps: add <package>' || exit
layerfs workspace unmount --caller <caller> <sandbox>:<task>-install
```

If another install conflicts with yours on `/package.json` or
`/package-lock.json`, `workspace commit` answers `Conflict` and commits
nothing. The Workspace holds the unfinished merge. Once you have checked
that only the install needs redoing, unmount `<sandbox>:<task>-install`
and run the block again at the new head
([work](../references/work.md#resolve-a-conflict)).

## Check

- `commit diff <project> <task> --from main` lists source paths only, or
  the lockfile and `node_modules` together.

## Pitfalls

- Two agents installing different versions make a tree nobody reviewed: a
  dependency change is one reviewed Commit. Two installing the same package
  make two Commits: read `package.json` first.
- The committed install is Linux's. A project that must also build on macOS
  installs per mount from a cache in the Sandbox's `$HOME` instead, and
  commits no `node_modules`.
- A program on macOS that loads the build (a plugin, an extension) reads
  an export of the bundled `lib/`, with its own macOS `npm ci` beside it
  in the run folder: never the Sandbox's `node_modules`. The export needs
  `lib/` committed ([work](../references/work.md#run-on-this-computer)).
