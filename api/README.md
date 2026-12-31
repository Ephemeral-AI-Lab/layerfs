# LayerFS API packages

> **Status:** Current implementation guide for LayerFS 2.0.1. The calling
> conventions, every call and the front ends are documented in
> [docs/architecture/api](../docs/architecture/api/README.md).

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

For local development on macOS or Linux, run these from the repository root.
Node 22 or later and Rust 1.85.1 are required. Linux builds need the OpenSSL
development files for PostgreSQL. Both Store engines are always built.

```bash
npm --prefix api run build:native              # writes api/node/layerfs.node
npm --prefix api run gen:types                 # after a call table change
cargo +1.85.1 build --release --locked -p layerfs-cli
```

The [addon build](scripts/native-addon.mjs) uses Cargo with `--locked --release`.
Use `-- --debug` for a development build or `-- --features tls` to enable
HTTPS remotes (the CLI also accepts `--features tls` at build time).
A cold Cargo cache needs the network. Once populated, use
`CARGO_NET_OFFLINE=true` to build offline. Keep `CARGO_TARGET_DIR` in the
worktree. `LAYERFS_NATIVE_OUTPUT` overrides the output path for either build.
To load that file, set `LAYERFS_NATIVE` to its path. The default lookup order
is in the [SDK guide](node/README.md#platforms-and-addon-loading).

### Package and install

The main package ships JavaScript and types. Each optional package ships
one addon. Use the same reviewed source for the [four targets](scripts/node-targets.mjs).

| Cargo target | Package | File |
| --- | --- | --- |
| `aarch64-apple-darwin` | `@layerfs/node-darwin-arm64` | `layerfs.darwin-arm64.node` |
| `x86_64-apple-darwin` | `@layerfs/node-darwin-x64` | `layerfs.darwin-x64.node` |
| `x86_64-unknown-linux-gnu` | `@layerfs/node-linux-x64-gnu` | `layerfs.linux-x64-gnu.node` |
| `aarch64-unknown-linux-gnu` | `@layerfs/node-linux-arm64-gnu` | `layerfs.linux-arm64-gnu.node` |

Install the Rust target and its linker and SDK first. For example, on Apple
Silicon with Xcode, build the Intel addon with these commands.

```bash
rustup target add --toolchain 1.85.1 x86_64-apple-darwin
npm --prefix api run build:native -- --target x86_64-apple-darwin
```

Targeted builds write to `node-prebuilds/` in the Cargo target directory
(`target/` by default). This Linux x64 example uses Ubuntu 22.04's
`libssl-dev` static archives. Use the target's libraries, headers and notice.

```bash
OPENSSL_STATIC=1 OPENSSL_LIB_DIR=/usr/lib/x86_64-linux-gnu OPENSSL_INCLUDE_DIR=/usr/include \
  npm --prefix api run build:native -- --target x86_64-unknown-linux-gnu
OUT=$(mktemp -d)
node api/scripts/node-packages.mjs --out "$OUT" --pack --target x86_64-unknown-linux-gnu \
  --openssl-copyright /usr/share/doc/libssl-dev/copyright
```

In an empty project on that platform, install both local archives together.
Keep `LAYERFS_NATIVE` unset to exercise the installed addon.

```bash
npm install --offline "$OUT"/*.tgz
node --input-type=module -e 'import { table } from "@layerfs/node"; console.log(table.length)'
```

Check the dependency list and required glibc symbols on each Linux binary.
Some distributions build OpenSSL with extra static dependencies. Inspect
`pkg-config --static --libs openssl` on the builder and verify the import
even when the binary has no dynamic dependency on libssl or libcrypto.

For a full set, collect all four filenames in one directory and omit
`--target` from the [staging command](scripts/node-packages.mjs).
Use `--artifacts <dir>` to read from a different directory and
`--openssl-copyright <file>` for Linux static builds. The output directory must
be new or empty. Omit `--pack` to stage directories without creating archives.
The default version comes from [the SDK manifest](node/package.json).
`--version 2.0.0-nightly.20261227`, for example, changes only the staged
versions and all four exact pins. Each native package checks its addon at
`prepack`. Staging and packing make no registry changes.
See [packaging and release](../docs/architecture/api/front-ends/README.md#packaging-and-release).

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
