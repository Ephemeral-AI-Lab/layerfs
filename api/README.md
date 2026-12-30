# LayerFS API packages

> **Status:** Current implementation guide for LayerFS 2.0.1. The calling
> conventions, every call and the front ends are documented in
> [docs/architecture/api](../docs/architecture/api/README.md).

The experimental MSVC build has its own
[Windows UNC controller](../docs/architecture/api/sdk/windows-nfs.md).
The Rust and CLI tables expose Home initialization and inspection, local
Store and project creation, Branch fork, five Workspace operations and
Commit lookup. [Separate CLI invocations](../docs/architecture/api/sdk/windows-nfs.md#separate-cli-processes)
can control the same Workspace by its handle. Keep both Windows
executables together. After a lost Commit reply, [query the original
attempt](../docs/architecture/api/sdk/windows-nfs.md#find-a-commit-after-a-lost-answer)
before deciding what to do.
A controller can also open an [optional Windows Shell view](crates/layerfs-shell/README.md)
for same-directory renames. The experimental
[File Explorer entry](crates/layerfs-shell/README.md#open-in-desktop-file-explorer)
requires the registered LayerFS folder in the same interactive logon.
Ordinary path renames use the full [writable UNC root](../docs/architecture/api/sdk/windows-nfs.md#renaming-through-windows)
directly and require no Shell component.
The package table below describes the released Unix surface.

`api/` holds the JavaScript package `@layerfs/node` (in [`node/`](node)), the
CLI package `@layerfs/cli` (in [`cli/`](cli)), the scripts that build and
generate them, and
the private stdio MCP server [`mcp/`](mcp) (`@layerfs/mcp`: one generated tool
per call, `work` and `admin` profiles). The design is in
[docs/architecture/api](../docs/architecture/api/README.md). The package is the
library's call table as ten families of functions, 92 calls in all:

| Family | Calls |
| --- | --- |
| [`home`](../docs/architecture/api/sdk/home.md) | `init`, `get`, `log`, `clear_log`, `doctor`, `move` |
| [`project`](../docs/architecture/api/sdk/project.md) | `init`, `list`, `get`, `stats`, `doctor`, `verify`, `export`, `delete`, `hide_path` |
| [`branch`](../docs/architecture/api/sdk/branch.md) | `list`, `get`, `fork`, `merge`, `publish`, `remove` |
| [`commit`](../docs/architecture/api/sdk/commit.md) | `list`, `get`, `diff` |
| [`file`](../docs/architecture/api/sdk/file.md) | `read`, `stat`, `list`, `glob`, `grep`, `history`, `blame`, `write`, `edit`, `rm`, `mkdir`, `mv`, `cp`, `apply` |
| [`sandbox`](../docs/architecture/api/sdk/sandbox.md) | `create`, `list`, `get`, `remove`, `files`, `log`, `tree`, `doctor` |
| [`workspace`](../docs/architecture/api/sdk/workspace.md) | `list`, `mount`, `exec`, `cancel`, `commit`, `unmount`, `status`, `changes`, `doctor` |
| [`machine`](../docs/architecture/api/sdk/machine.md) | `list`, `get`, `images`, `load_image`, `prune`, `stats`, `files`, `log`, `start`, `stop`, `create`, `remove`, `update`, `tree`, `doctor` |
| [`store`](../docs/architecture/api/sdk/store.md) | `list`, `get`, `create`, `connect`, `disconnect`, `attach`, `detach`, `move`, `remove`, `compact`, `upgrade`, `repair_mount_holders`, `tree`, `doctor`, `verify` |
| [`backup`](../docs/architecture/api/sdk/backup.md) | `connect`, `disconnect`, `list`, `create`, `restore`, `doctor`, `test_write` |

`layerfs.table` lists every call with its arguments and options; it is the
source for the list above, for the `layerfs` command (`layerfs help`) and for
the MCP server's tools. Each call's arguments,
answer and errors are in the [SDK reference](../docs/architecture/api/sdk/README.md).

```js
import layerfs from "@layerfs/node";

// every call needs a caller, who makes it: run with LAYERFS_CALLER set
// (LAYERFS_CALLER=agent node app.mjs), or pass { caller: "agent" } to a call
await layerfs.store.create("shop");
await layerfs.project.init("shop/api", "/src/api", { on_progress: console.log });
await layerfs.branch.fork("shop/api", "agent", "main");
await layerfs.file.write("shop/api", "agent", "/README.md", "hello\n");

// another LayerFS root (its home is /data/lfs/home), and a folder scope
// bound to one project: paths stay in its folder and Branches are
// relative to its namespace
const lfs = layerfs.client({ root: "/data/lfs", scope: { project: "shop/api", folder: "/web", branch: "agent" } });
```

Each function takes its positional arguments in the table's order and then an
options object. Calls that report progress accept an `on_progress` callback.
A refusal throws `LayerFSError` with `error` (also read as
`code`), `message`, `fix` and the refusal's other keys; results are plain objects with snake_case keys, and bytes are
`Buffer`s. Whole numbers are exact: a `bigint` is sent as its digits, and a
result is a `number` when it is a safe integer and a `bigint` when it is not;
an unsafe `number`, `NaN`, a `Map`, a `Set` or text with a lone surrogate is
refused (`InvalidInput`) before the call. The package needs Node 22 and ships
TypeScript typings generated from the call table. Where a call runs (in this
process, or in a machine's worker) is decided by the home's records, not by
the package. A runnable flow is
[`node/examples/file-history.mjs`](node/examples/file-history.mjs).

## Reading command output

[`workspace.exec`](../docs/architecture/api/sdk/workspace.md#workspaceexec)
returns `exit_code`, `stdout` and `stderr` when the command finishes.
`on_progress` receives the command's start event. Since 2.0.1, passing
`stdout` or `stderr` as a callback raises `InvalidInput`.

Each stream up to 1 MiB is returned in full. For a larger stream, the result
contains only its tail (up to 1 MiB) and a path to the **entire** stream in
`stdout_file` or `stderr_file`. Read the file before unmounting the Workspace.
Unmounting deletes the output files.

This example reads UTF-8 test output from a Workspace mounted as
`host:agent` on this computer.

```js
import { readFile } from "node:fs/promises";
import layerfs from "@layerfs/node";

const result = await layerfs.workspace.exec("host:agent", "npm test", {
  on_progress: console.log,
});
const stdout = typeof result.stdout_file === "string"
  ? await readFile(result.stdout_file, "utf8")
  : result.stdout;
const stderr = typeof result.stderr_file === "string"
  ? await readFile(result.stderr_file, "utf8")
  : result.stderr;
console.log(result.exit_code, stdout, stderr);
```

The paths belong to the machine that ran the command. For a `namespaces`
Sandbox, use [`sandbox.files`](../docs/architecture/api/sdk/sandbox.md#sandboxfiles)
with the Sandbox name and the returned path to read text. Pass each
`next_byte_offset` as `byte_offset` on the next call until no offset remains.

## Builds

Run `npm --prefix api run build:native` on the macOS/Linux host that loads the
addon. It uses Cargo +1.85.1, `--locked --release`, and the repository
ARM64 inputs. Dependencies download on a cold Cargo cache; set
`CARGO_NET_OFFLINE=true` to build without the network once the cache holds them. `-- --debug` selects dev. The artifact is atomically renamed into
place at `node/layerfs.node`, beside the package's `src`. `CARGO_TARGET_DIR` must
stay inside this worktree; `LAYERFS_NATIVE_OUTPUT` can select a separate platform
artifact. The package loads that file, or the one `LAYERFS_NATIVE` names, and
nothing else: it does not look in the source tree, and a missing addon is an
error that says how to build it. `npm --prefix api run gen:types` regenerates
`node/src/index.d.ts` after a change to the call table.

### Package and install

Each artifact is for the OS, CPU and C library it was built on (a Linux build
needs at least the glibc of its build host). Set `$OUT` to the absolute path
of an existing directory for the tarball. For publishing, see
[front ends: packaging and release](../docs/architecture/api/front-ends/README.md#packaging-and-release).

```bash
npm --prefix api run build:native                           # node/layerfs.node
(cd api/node && npm pack --pack-destination "$OUT")         # layerfs-node-2.0.1.tgz
npm install "$OUT/layerfs-node-2.0.1.tgz"                   # in an empty project

cargo +1.85.1 build --release --locked -p layerfs-cli       # target/release/layerfs, one file
```

`npm pack` fails when `node/layerfs.node` is missing, so a tarball never lacks
its addon. `node/package.json` declares `os: ["linux"]`, `cpu: ["x64"]` and
`libc: ["glibc"]`, so npm refuses another platform with `EBADPLATFORM`; npm
cannot check the glibc version, so an older glibc installs and fails to load.
macOS, Windows, Linux arm64 and musl need a per-platform prebuild scheme that
is not built; [`node/README.md`](node/README.md) is the npm page. Every
addon and command is built with both Store engines, SQLite and
PostgreSQL; PostgreSQL links the system's TLS library through `native-tls`, so
a Linux build needs the OpenSSL development files. TLS for `https://` remotes
is opt-in at build time; without it such a call is refused `Unsupported`:

```bash
npm --prefix api run build:native -- --features tls
cargo +1.85.1 build --release --locked -p layerfs-cli --features tls
```


A sqlite Store opens with WAL and synchronous=NORMAL (owner, 2026-11-17; its
safety gate has not run). Durable execution is NOT_RUN — disabled by owner until
explicit reauthorization. One attempted operation; no retry or replay.

## Tests

```bash
perl -e 'alarm 120; exec @ARGV' node --test api/node/test/calls/every-call.test.mjs
```

They run over the real addon (build it first) in a private temporary home:
the table, every call refused with `InvalidInput` when its arguments are
missing, and one live flow (a Store, Init, files, bytes and a folder scope).

Every test command runs under a wall limit of at most 120 s (macOS has no
`timeout`, so `perl`'s `alarm` ends it). The other test files are listed in
[bindings](../docs/architecture/api/front-ends/bindings.md).
