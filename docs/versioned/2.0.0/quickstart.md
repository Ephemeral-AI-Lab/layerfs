# Quickstart

> **Status:** Release candidate for LayerFS 2.0.0 (GitHub pre-release
> [`v2.0.0-rc.2`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0-rc.2), source-only).

Part of the [2.0.0 manual](README.md). It walks through one home, a Store,
a project, Branch and file calls, a Sandbox with a Workspace, a Workspace
on this host with no Sandbox (host mode), and a Commit, in the shell, in
JavaScript and in Python.

Every step below was run for this manual on macOS (arm64) against a private
scratch home. Steps 1 to 3 used the debug build of branch `cs20-pkg-z`
(from `call-surface-2-0` at `61960e3f5f`), on 2026-11-19; steps 4 to 7
(records layout 4: a Sandbox runs one daemon per Store; host mode) were run
again with the debug build of `c0df3f4046` on 2026-11-30 (rerun at `2855e15c4b`, the same answers apart from ids, ports and times), on fresh
scratch homes. Long ids are shortened to 8 characters and `…`, and the
scratch folder to `/tmp/demo`.

## Before you start

- **The command.** `cargo +1.85.1 build -p layerfs-cli` builds `layerfs`
  into the worktree's `target/debug/`. `layerfs help` lists every call and
  `layerfs help <family> <call>` prints one.
- **Node.** The `@layerfs/node` package is in `api/node`. Its native addon is
  built with `npm --prefix api run build:native`.
- **Python.** The `layerfs` package is in `api/python`. Its module is built
  with `cd api/python && maturin build --locked` (add `--release` for the
  wheel to install).
  [api/README.md](../../../api/README.md#package-and-install) lists the
  steps to install the Node tarball, the wheel and the command outside the
  checkout.
- **A Sandbox or a host mount** on the host machine needs the LayerFS
  daemon of the same build (see
  [step 4](#4-a-sandbox-a-workspace-and-a-commit)).

No package is published for 2.0 yet: build from source as above.

## 1. One home

The home is in the LayerFS root: `<root>/home`, where the root is
`LAYERFS_ROOT`, or `~/.layerfs` when it is unset (a legacy `~/.layerfs`
that holds `layerfs.json` is the home itself). Use a private root:

```bash
export LAYERFS_ROOT=/tmp/demo
```

```console
$ layerfs home get
{"home":"/tmp/demo/home","state":"broken","version":"2.0.0","reason":"missing","fix":"layerfs home init"}
$ layerfs home init
{"home":"/tmp/demo/home"}
$ layerfs home get
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":2}
```

`home get` says what is wrong and the one command that fixes it. See
[the home](home.md).

## 2. A Store and a project (shell)

```console
$ layerfs store create shop
{"ok":true}
$ layerfs project init shop/api /tmp/demo/src --progress
{"phase":"check","done":null,"total":null}
{"phase":"install","done":null,"total":null}
{"phase":"record","done":null,"total":null}
{"commit":"32919f55…"}
$ layerfs project list
{"items":[{"project":"shop/api"}]}
$ layerfs project get shop/api --detail
{"store":"shop","state":"ready","commit":"32919f55…","op":null,"blocked_by":null,"reason":null,"fix":null,"project":"shop/api","engine":"sqlite","machine":"macos-host","created_at":"2026-11-18T22:04:02Z"}
```

- `store create` makes an empty sqlite Store on the host machine.
- `project init` imports the folder as project `api` of Store `shop` and
  answers main's first Commit. Init never creates a Store. `--progress`
  writes its phases to stderr.
- A project is always written `<store>/<project>`.
- Every answer is the short form: what an agent needs, with null, false and
  empty keys left out. `--detail` gives the long form, every key in a fixed
  order ([the form of an answer](calls.md#the-form-of-an-answer)).

## 3. Branches and files (shell)

```console
$ layerfs branch fork shop/api agent main
{"commit":"32919f55…"}
$ echo "# Shop API, agent" | layerfs file write shop/api agent /README.md -m "Update the title"
{"commit":"12c19c06…"}
$ echo "# x" | layerfs file write shop/api agent /README.md
{"commit":"123bef1a…"}
$ layerfs file read shop/api agent /README.md --text
# x
$ layerfs file list shop/api agent / --text
PATH        TYPE
/README.md  file
/docs       dir
$ layerfs file edit shop/api agent /docs/a.txt --old-string two --new-string three -m "edit a"
{"commit":"125470c8…"}
$ layerfs commit diff shop/api agent --with patch --path /docs/a.txt
{"items":[{"path":"/docs/a.txt","change":"modified","hunks":[{"op":" ","text":"one"},{"op":"-","text":"two"},{"op":"+","text":"three"},{"op":" ","text":""}]}]}
$ layerfs branch publish shop/api agent
{"commit":"32220c54…"}
$ layerfs commit list shop/api main
{"items":[{"commit":"32220c54…","source_branch":"agent"},{"commit":"32919f55…"}]}
```

- Each file write, edit, rm, mkdir, mv, cp and apply makes one Commit on the
  Branch. Without `-m`, the message is `Apply filesystem changes`.
- `file write` reads its content from stdin, or from `--from <file>`.
- A write to `main` is refused, with a `fix` that forks a Branch:
  `main` changes only through `branch publish`.
- `commit diff <project> <ref>` compares a Branch with its fork point, or a
  Commit with its parent; `--from R` names the other side.

## 4. A Sandbox, a Workspace and a Commit

```console
$ layerfs sandbox create tests --progress
{"phase":"start","done":0,"total":1}
{"phase":"start","done":1,"total":1}
{"ok":true}
$ layerfs workspace mount shop/api agent --sandbox tests
{"workspace":"tests:agent","path":"/tmp/demo/home/sandbox/tests/workspaces/agent"}
$ layerfs workspace exec tests:agent 'echo hello > out.txt && uname -s'
{"exit_code":0,"stdout":"Darwin\n"}
$ layerfs workspace status tests:agent
{"changes":[{"path":"/out.txt","change":"added"}]}
$ layerfs workspace commit tests:agent -m "test output"
{"commit":"12decd57…"}
$ layerfs sandbox get tests
{"state":"ready","workspaces":[{"workspace":"tests:agent","branch":"agent"}]}
$ layerfs sandbox remove tests
{"error":"InUse","message":"Sandbox tests still holds 1 Workspace(s); commit or unmount them first","workspaces":["tests:agent"]}
$ layerfs workspace unmount tests:agent
{"ok":true}
$ layerfs sandbox remove tests --progress
{"phase":"stop","done":1,"total":3}
{"phase":"delete","done":2,"total":3}
{"phase":"delete","done":3,"total":3}
{"ok":true}
```

(This run's home held Store `shop` with project `shop/api` and its Branch
`agent`, as in steps 2 and 3, made again on the fresh scratch home.)

- A Sandbox is an environment on a machine, bound to no project: `sandbox
  create <name>` starts it on this host's machine, or with `--machine M`
  on another. It runs no daemon yet.
- `workspace mount <project> <branch> --sandbox <name>` starts the daemon
  of the project's Store in the Sandbox when none runs; that daemon serves
  every project of its Store mounted there, so a Sandbox runs one daemon
  per Store. Each holds at most K Workspaces: `sandbox create
  --workspaces K`, else the machine's (`machine update <m> --workspaces
  K`), else 16. `sandbox get --detail` shows each daemon (`daemons`) and
  K (`workspace_capacity`); `sandbox log <name> --store S` reads one
  daemon's log.
- On macOS, `macos-host` runs each daemon as a host process with a loopback
  NFS mount. On Linux, `linux-host` uses namespaces and needs root.
- The host machine's daemon is its record's `daemon` (set by
  `layerfs machine update macos-host --daemon <path>`, as on the scratch home
  here), else on macOS the `layerfs-daemon` beside the `layerfs` you run
  (an installed runtime's `bin/`), else
  `~/.cache/layerfs/bundle/<version>/<os>-<arch>/layerfs-daemon` (always
  that one on Linux). `layerfs home get --detail` shows which one this
  build would use.
- `workspace mount` answers the Workspace's handle, `<sandbox>:<name>`; its
  name is the Branch's unless `--name` gives one. Pass the handle to the
  other `workspace` calls. `main` is never mounted: fork a Branch.
- `workspace exec` answers `exit_code`, and `stdout` and `stderr` when not
  empty; the shell exits with the command's own code. With `--stream` the
  shell writes the output instead. Past 1 MiB a stream answers its last
  1 MiB and names the file that holds all of it. On macOS, `workspace exec`
  forwards your Rust, Git, npm/pnpm (`~/.npmrc`, `~/.npm`, `~/Library/pnpm/store`,
  `~/Library/Caches/pnpm`) and SSH agent (`SSH_AUTH_SOCK`) locations while
  keeping `HOME` isolated to the Sandbox's `tmp/`; project `.npmrc` and `--env`
  overrides keep precedence over host defaults, and a relative `store-dir` in
  user `.npmrc` resolves relative to the project directory.
- **Using `pnpm` directly in a host terminal (macOS).** Because a mounted
  Workspace is its own volume and hard links to `~/Library/pnpm/store` cannot
  cross volumes, running `pnpm install` directly in your own shell inside a
  mounted Workspace falls back to creating `.pnpm-store/` in the Workspace
  root unless `store-dir` is explicitly configured. Run
  `pnpm config set store-dir ~/Library/pnpm/store` once on your Mac so direct
  host-shell `pnpm` commands do not pollute `workspace status` and `workspace commit`.
- **Workspace virtual disk limit (macOS).** Each macOS APFSX Workspace mounts
  an independent sparse virtual disk (`64 GiB` virtual capacity by default;
  older cached root images under `<machine>/apfs-cache/roots/` may still be
  `16 GiB`, while legacy `< 64 GiB` `template-16k.raw` files are skipped by
  Sandbox pre-staging and auto-upgraded to `64 GiB` on mount). Sparse virtual
  capacity only allocates host blocks that are actually written, but if a build
  (`cargo`, `xcodebuild`, `pnpm`, etc.) hits `No space left on device (os error 28)`
  while your Mac still has free disk space, run `df -h <workspace_path>` to
  confirm the virtual volume is full. Clean build artifacts inside the Workspace
  (`cargo clean`, removing `target/` or `DerivedData`) or point large build
  caches outside the Workspace (`CARGO_TARGET_DIR`, Xcode `DerivedData`). If
  `df -h` shows `16Gi` on a warm mount from an older cached root, unmount the
  Workspace and clear `<machine>/apfs-cache/roots/` before remounting.
- `workspace commit` saves the Workspace's changes to its Branch, merging
  first if the Branch moved since the mount; `--force` publishes over a
  moved head instead. Nothing commits or unmounts for you.
- `sandbox remove` refuses `InUse` while a Workspace is mounted; `--force`
  stops the Sandbox and its daemons anyway and names the Workspaces it
  ended.
- A Sandbox cannot take a built-in machine name or `host` (`InvalidInput`).

## 5. Host mode: a Workspace with no Sandbox

```console
$ layerfs branch fork shop/api local main
{"commit":"32db25f0…"}
$ layerfs workspace mount shop/api local --host
{"workspace":"host:local","path":"/tmp/demo/home/sandbox/host/workspaces/local"}
$ layerfs workspace exec host:local 'echo from-host > host.txt; cat README.md'
{"exit_code":0,"stdout":"# api\n"}
$ layerfs workspace status host:local
{"changes":[{"path":"/host.txt","change":"added"}]}
$ layerfs workspace commit host:local -m "host output"
{"commit":"127dd68b…"}
$ layerfs workspace unmount host:local
{"ok":true}
$ layerfs sandbox remove host
{"error":"InvalidInput","message":"host is the built-in host environment and is never removed: unmount its Workspaces (`layerfs workspace list --sandbox host`), and its daemons end by themselves once idle"}
```

- `--host` mounts on this host with no `sandbox create`, in the built-in
  environment `host`: handles are `host:<name>`. The first host mount makes
  its record; nothing removes it.
- `--path P` mounts at an existing empty directory you own instead of
  `<home>/sandbox/host/workspaces/<name>`; `exec` runs there, and the
  folder stays after the unmount.
- The daemon and the commands run as you. On macOS the mount is loopback
  NFS, so `--writeback` is refused. On Linux it is FUSE through the setuid
  `fusermount3`, with no root. Host mode is refused on Windows and as root.
- **The idle grace period.** A host daemon with no mounted Workspace for
  60 s ends itself. `sandbox get host --detail` then shows its `daemons`
  row `ended`, and it holds its Store and the host machine no longer
  (`store remove`, `machine update <host machine> --workspaces K` go
  through). The next host mount starts another daemon. While it runs,
  those calls are refused `InUse` with the advice to unmount its
  Workspaces.

## 6. The same in JavaScript

JavaScript:

```js
import layerfs, { LayerFSError } from "@layerfs/node";

const lfs = layerfs.client({ root: "/path/to/root" });
await lfs.store.create("web");
await lfs.project.init("web/site", "/path/to/site", { on_progress: (p) => console.log(p.phase) }); // check, install, record
await lfs.branch.fork("web/site", "agent", "main");
await lfs.file.write("web/site", "agent", "/notes.md", "# notes\n", { message: "add notes" });
const { text } = await lfs.file.read("web/site", "agent", "/notes.md"); // "# notes\n"

try {
  await lfs.file.read("web/site", "nope", "/README.md");
} catch (e) {
  if (e instanceof LayerFSError) console.log(e.error, e.message); // NotFound Branch nope does not exist
}

const page = await lfs.commit.list("web/site", "agent", { limit: 1 });
// {"items":[{"commit":"12799ab7…","message":"add notes"}]}: next_cursor only while there are more

await lfs.sandbox.create("tests");                                  // {"ok":true}
await lfs.workspace.mount("web/site", "agent", { sandbox: "tests" });
// {"workspace":"tests:agent","path":"…/sandbox/tests/workspaces/agent"}
const run = await lfs.workspace.exec("tests:agent", "ls && echo built > out.txt");
// {"exit_code":0,"stdout":"README.md\nnotes.md\n"}
await lfs.workspace.commit("tests:agent", { message: "ls output" }); // {"commit":"12c53bae…"}
await lfs.workspace.unmount("tests:agent");                        // {"ok":true}
await lfs.sandbox.remove("tests");                                 // {"ok":true}

await lfs.branch.fork("web/site", "local", "main");
await lfs.workspace.mount("web/site", "local", { host: true });
// {"workspace":"host:local","path":"…/sandbox/host/workspaces/local"}
await lfs.workspace.exec("host:local", "cat README.md");            // {"exit_code":0,"stdout":"# site\n"}
await lfs.workspace.unmount("host:local");                          // {"ok":true}
layerfs.close();
```

Run as one file on a fresh scratch home, with `machine.update("macos-host", {
daemon })` first (step 4); the Sandbox and host-mode lines were run at
`c0df3f4046`. Longer runs are in [the examples](examples/README.md).

## 7. The same in Python

Run, after the JavaScript block, against the same home:

```python
import asyncio
import layerfs
from layerfs import aio

lfs = layerfs.client(root="/path/to/root")
lfs.branch.fork("web/site", "py", "main")
lfs.file.write("web/site", "py", "/notes.md", "from python\n", message="notes")
print(lfs.file.read("web/site", "py", "/notes.md")["text"])   # from python

try:
    lfs.store.get("nope")
except layerfs.LayerFSError as e:
    print(e.error, e.message)            # NotFound no Store named nope

lfs.sandbox.create("tests")
ws = lfs.workspace.mount("web/site", "py", sandbox="tests")["workspace"]   # "tests:py"
print(lfs.workspace.exec(ws, "ls")["exit_code"])       # 0
lfs.workspace.commit(ws, message="ls")  # {'commit': '32da2c3b…', 'unchanged': True}
lfs.workspace.unmount(ws)
lfs.sandbox.remove("tests")

lfs.branch.fork("web/site", "here", "main")
# an existing empty folder of yours
lfs.workspace.mount("web/site", "here", host=True, path="/path/to/here")  # {'workspace': 'host:here', 'path': '/path/to/here'}
lfs.workspace.exec("host:here", "pwd")["stdout"]       # '/path/to/here\n'
lfs.workspace.unmount("host:here")

async def main():
    page = await aio.client(root="/path/to/root").branch.list("web/site")
    print([b["branch"] for b in page["items"]])      # ['agent', 'here', 'local', 'main', 'py']

asyncio.run(main())
layerfs.close()
```

`ls` changed nothing, so the Commit answers `unchanged` with the Branch's
head. The Sandbox, host-mode and `branch.list` lines were run at
`c0df3f4046`, after the JavaScript block of that build; `/path/to/here`
stands for the scratch folder's `here`. See also [`python_sync_flow.py`](examples/python_sync_flow.py) and
[`python_async_flow.py`](examples/python_async_flow.py).

## Next

- [The calls](calls.md) for every argument, option and answer.
- [Machines, Stores and backups](machines-and-stores.md) to move a Store to
  another machine, connect PostgreSQL or back up to a bucket.
- [Migrating](migration.md) from 1.1.0.
