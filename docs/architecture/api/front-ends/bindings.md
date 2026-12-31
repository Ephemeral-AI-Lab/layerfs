# Bindings

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The Node package builds one function per call table entry. Its native addon
passes the arguments as JSON text and an optional cancellation flag to
[`layerfs_api::call_json_cancellable`](../../../../api/crates/layerfs-api/src/dispatch/run/entry.rs)
once per call. See [Front ends](README.md).

| | |
| --- | --- |
| Source | [`api/crates/layerfs-node/src`](../../../../api/crates/layerfs-node/src), [`api/node`](../../../../api/node), [`node-types.mjs`](../../../../api/scripts/node-types.mjs), [`native-addon.mjs`](../../../../api/scripts/native-addon.mjs) |

The client reads `table_json` from `layerfs-api`. It splits arguments into
positionals and options, omitting null positionals. Extra positionals,
unknown options and invalid handlers or signals give `InvalidInput` before
the native call. The library checks the forwarded arguments. Bytes cross
as `{ "base64": "…" }` and come back as `Buffer`.

Each call accepts an optional [`signal`](#cancellation). The package
delivers progress before settling the promise. A refusal becomes a
`LayerFSError` with `code`, `message`, `fix` and any next-call fields as
properties. The long form adds `detail`. The call log records the client
as `node` and includes the caller's `log_tag` when supplied.

The client names a LayerFS root. It defaults to `LAYERFS_ROOT`, then
`~/.layerfs`. The library uses `<root>/home` as the home, or the root
itself while it holds `layerfs.json`.

## layerfs-node

```text
api/crates/layerfs-node (cdylib, napi 2.16, napi4)
  call.rs  table()  -> layerfs_api::table_json()
           Calls    -> a thread per ordinary call and a reserved cancellation
                       worker. Both use call_json_cancellable and one
                       delivery queue per Node environment.
           close()  -> layerfs_api::close(): close_idle(0),
                       end_idle_sessions(250 ms)
api/node/src
  index.js    table, families, client(), bind(), close(),
              default export (all ten families) and named family exports
  native.js   loads one addon and routes queued messages to their callers
  values.js   encode / decode: exact whole numbers, {"base64": ...}
  errors.js   LayerFSError { code, message, fix, detail, ...next-call fields }
  index.d.ts  generated from the table
```

```text
JS thread                           the call's own thread
lfs.file.read(p, b, path, {..})
 | split positionals / options; functions kept in `on`
 +--- Calls.start(request, cancellation) ------------------> spawn a thread;
 |                                                    call_json_cancellable
 <-- onEvent(text) ----------------------------------------- each event
 <-- '{"value":...}' or '{"refused":...}' ------------------- answer
 v answer.value, or throw LayerFSError
```

| Rule | Behaviour | Source |
| --- | --- | --- |
| Client | `client({ root, scope })` (any other key refused `InvalidInput`) makes one function per entry, grouped by family, frozen; the default export and the family exports use `client()`. The named exports are nine families; `home` is on the default export and on a client only (`layerfs.home.get()`) | [`index.js`](../../../../api/node/src/index.js) |
| Options object | a trailing plain object is the options when there are more values than positionals, or when its slot is not a `json` positional, so an optional positional can be left off | `bind` |
| Delivery queue | The addon keeps events and answers in one Rust `VecDeque` per Node environment. When the queue is empty, the sender schedules a wake with `ThreadsafeFunctionCallMode::NonBlocking`. Each wake drains up to 64 messages (`DELIVERY_BATCH`) and schedules another wake if messages remain. The queue has no length limit | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs) `Delivery` |
| Event order | Each native thread queues its call's answer after its last event. JavaScript routes messages by call id, runs handlers in the call's async context and settles the promise when it reaches the answer | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs) `Calls::start`, [`native.js`](../../../../api/node/src/native.js) |
| Thread | ordinary calls run on threads of their own (`layerfs-call`), keeping Node's worker pool available. The addon reserves one worker per Node environment (`layerfs-cancel`) at initialization. Each `workspace.cancel` is queued once. If cancellation work is already queued or running, the addon can also start a helper to run the next cancellation concurrently. When the OS refuses additional threads, the reserved worker can still drain the queue. A call that would bind a private Workspace beyond the open Store's admission (`CALLS`, 64 at once per Store) is refused `Failed` with the bind's text (`Capacity: …`). An ordinary call with no thread is refused `Unavailable` before anything ran, with no call-log line. The library catches a panic in the dispatcher and returns `Unknown` ([Uncertain outcomes](../calls/errors-and-events.md#uncertain-outcomes)) | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs), [`control.rs`](../../../../api/crates/layerfs-node/src/control.rs), [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) `CALLS` |
| Node shutdown | the delivery handle keeps the environment alive while calls are pending. During Worker teardown, the addon's cleanup hook releases the handle and discards undelivered messages under the same lock that workers use to queue them. Calls still running can finish without entering Node-API | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs) |
| A throwing handler | A synchronous throw becomes `process.emitWarning(…, "LayerFSHandlerWarning")` and delivery continues. The package ignores the handler's return value, including a promise | [`index.js`](../../../../api/node/src/index.js) `bind` |
| Values in | `bigint` as exact digits (the library refuses past signed 64 bits); `number` only when safe or a fraction; `NaN`, `±Infinity`, unsafe integers, `Map`, `Set`, `ArrayBuffer`, typed arrays other than `Uint8Array`, `DataView`, functions, symbols, cycles and lone surrogates refused `InvalidInput` before any call; `Uint8Array`/`Buffer` → `{ base64 }` | [`values.js`](../../../../api/node/src/values.js) |
| Values out | A whole number is a `number` when safe, else a `bigint`. A map whose only key is `base64` with base64 text is bytes both ways. The [`workspace.exec` answer](../calls/errors-and-events.md#workspaceexec-output) carries each output stream as a `string` or a `Buffer` | [`values.js`](../../../../api/node/src/values.js) |
| Outside the table | `close()` only, synchronous, answering how many Stores it closed. The seven doctors are table calls (`layerfs.home.doctor()`, …); the 1.x `doctor()` function and `doctor.fix` were removed with no alias | [`index.js`](../../../../api/node/src/index.js) |
| Loading | [Addon selection](#addon-selection) runs once on import. The selected file must load or the import fails | [`native.js`](../../../../api/node/src/native.js) |
| Build | `npm --prefix api run build:native` runs `cargo +1.85.1 build --locked [--release] -p layerfs-node`. Use `--debug` for dev, `--features tls` for HTTPS remotes. PostgreSQL is always built. A set `CARGO_BUILD_TARGET` or a Cargo target directory outside the worktree is refused | [`native-addon.mjs`](../../../../api/scripts/native-addon.mjs) |
| Typings | [`index.d.ts`](../../../../api/node/src/index.d.ts) declares one interface per family. Positional types follow the argument kind (e.g. `content` accepts `string \| Uint8Array`). `CallOptions` includes `detail`, `with`, `log_tag`, `caller` and `signal`. Calls with sections narrow `with` to their names. Each call returns `Promise<Result>` because the table has no result schema. Run `npm --prefix api run gen:types` to regenerate or append `-- --check` to compare | [`node-types.mjs`](../../../../api/scripts/node-types.mjs) |

The package is an ES module, MIT, for Node 22 or later (exact whole numbers
use `JSON.rawJSON` and the source text of `JSON.parse`)
([`package.json`](../../../../api/node/package.json)). The workspace root
[`api/package.json`](../../../../api/package.json) (`layerfs-js`, private)
links it and holds the build and type scripts.

### Addon selection

```text
LAYERFS_NATIVE set?  yes --> named file (relative to working directory)
       |
       no
       v
local layerfs.node?  yes --> api/node/layerfs.node
       |
       no
       v
OS + Node CPU + Linux glibc check --> resolve one @layerfs/node-* package
```

The [loader](../../../../api/node/src/native.js) uses Node's package resolution
from the SDK. It directs Windows users to WSL2 and rejects Linux without
`process.report.getReport().header.glibcVersionRuntime`. If the package is
missing, the error names the matching package and the local build command.
A load failure preserves the cause and identifies the file, platform, CPU and
Node version. A failed override or local build stops selection.

The [build script](../../../../api/scripts/native-addon.mjs) copies the host
build beside `src/` through a staged rename. With `--target <rust-triple>`, it
takes the library from Cargo's target-specific directory and writes the
[platform filename](../../../../api/scripts/node-targets.mjs) under
`node-prebuilds/` in the Cargo target directory. `LAYERFS_NATIVE_OUTPUT`
overrides either destination. The target determines the library suffix and
[ARMv8 flags](../../../../.cargo/config.toml). For both macOS targets the
default `-C strip=none` avoids a misaligned Mach-O LINKEDIT string pool
(rust-lang/rust#157750). A caller's explicit strip setting takes precedence.
The script passes Linux OpenSSL build settings through to Cargo.

### Cancellation

Each call accepts `{ signal }`. The [package](../../../../api/node/src/index.js)
validates the `AbortSignal`, forwards an abort (including one already requested)
to that call's [`Cancellation`](../../../../api/crates/layerfs-node/src/call.rs)
and removes the listener when the call settles. The
[JSON entry point](../../../../api/crates/layerfs-api/src/dispatch/run/entry.rs)
wraps the flag in a [`Stop`](../../../../control/crates/layerfs-home/src/reply/events.rs).
Await the call to learn its outcome.

| When the call observes the request | Result | Source |
| --- | --- | --- |
| Before the dispatcher enters the family handler | For calls outside `STOPPABLE` and `CANCELLABLE`, the dispatcher can refuse with `Stopped` after argument, home and scope checks. Calls in those two groups handle the flag themselves | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `scoped` |
| At a stop checkpoint, for example during `project.export` | A `Stopped` refusal rejects the promise with `LayerFSError`. With `detail: true`, inspect `error.detail.phase`, `error.detail.committed` and `error.detail.where`. The call can finish normally if the request arrives after the last checkpoint | [`export/run.rs`](../../../../control/crates/layerfs-store/src/data/project/export/run.rs), [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs) `stopped`, [errors and events](../calls/errors-and-events.md#refusals) |
| During a doctor, `store.verify` or `project.verify` | The call returns a partial report identifying unfinished checks | [`walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs), [`layers.rs`](../../../../control/crates/layerfs-store/src/admin/verify/layers.rs) |
| During `backup.test_write` | After an attempted PUT, the call preserves time for reconciliation and cleanup and reports the outcome, including any retained object | [`write_test.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/write_test.rs) |

To stop a running [`workspace.exec`](../../../../control/crates/layerfs-workspace/src/exec/call.rs),
pass the `exec` id from its `start`
progress event to [`workspace.cancel(workspace, { exec })`](../sdk/workspace.md#workspacecancel).
An abort signal alone does not terminate the running command.

### Tests

| Test | Checks |
| --- | --- |
| [`every-call.test.mjs`](../../../../api/node/test/calls/every-call.test.mjs) | every function in the [SDK inventory](../sdk/README.md), required-argument refusals, a Store, Init with progress, file and Branch calls, bytes, a folder scope and the call log's `client` and `log_tag` |
| [`shell.test.mjs`](../../../../api/node/test/contract/shell.test.mjs) | the command and the package refuse every call alike; a live Store read both ways (needs `target/debug/layerfs`) |
| [`events.test.mjs`](../../../../api/node/test/calls/events.test.mjs), [`progress.test.mjs`](../../../../api/node/test/calls/progress.test.mjs) | handler failures, delivery before settling, an already aborted signal, `Stopped` details and cancellation isolated to one of two concurrent calls |
| [`verify.test.mjs`](../../../../api/node/test/calls/verify.test.mjs) | a cancelled verification returns a partial report while another verification completes |
| [`values.test.mjs`](../../../../api/node/test/native/values.test.mjs) | exact `bigint`, refused values, bytes and the one-key map |
| [`native.test.mjs`](../../../../api/node/test/native/native.test.mjs) | override and local precedence, all four package names, platform diagnostics and failed loads |
| [`build.test.mjs`](../../../../api/node/test/native/build.test.mjs) | host and target Cargo arguments, environment and output paths with a recording stand-in |
| [`node-packages.test.mjs`](../../../../api/node/test/drift/node-packages.test.mjs) | stable and prerelease staging, missing binary refusal, tarball contents and a clean offline SDK import |
| [`package.test.mjs`](../../../../api/node/test/drift/package.test.mjs) | licence, file list, `engines`, and `index.d.ts` equal to what the table generates |
| [`close.test.mjs`](../../../../api/node/test/calls/close.test.mjs) | `close()`, the one function outside the table |
| [`concurrency.test.mjs`](../../../../api/node/test/calls/concurrency.test.mjs) | eight calls blocked in a read leave a fast call and `fs.readFile` runnable in a child Node with a pool of four; a Node Worker can shut down while its native calls complete and the parent can still make calls |
| [`panic.test.mjs`](../../../../api/node/test/native/panic.test.mjs) | a panic refuses one Node call after its events while two calls in flight still settle, using the test-only addon (`cargo +1.85.1 build --locked -p layerfs-node --example test_addon`) |
| [`thread-budget.test.mjs`](../../../../api/node/test/native/thread-budget.test.mjs) | a blocked cancellation leaves cancellation in another home runnable; `workspace.cancel` reaches dispatch when ordinary calls cannot start another native thread. For the last case, set `LAYERFS_TEST_THREAD_LIMIT=1` in a Linux test container with a process limit such as `--pids-limit=24` |
| [`doctor.test.mjs`](../../../../api/node/test/calls/doctor.test.mjs) | `home.doctor` and its siblings as table calls that change nothing; `home.leftovers` and `home.prune` are gone |
| [`coverage.test.mjs`](../../../../api/node/test/drift/coverage.test.mjs), [`front-ends.test.mjs`](../../../../api/node/test/contract/front-ends.test.mjs) | the [coverage matrix](../calls/coverage.md) and cross-front-end answers |

Build the addon first; run one file at a time, for example
`perl -e 'alarm 120; exec @ARGV' node --test api/node/test/calls/every-call.test.mjs`, with
`TMPDIR` on ext4, xfs or btrfs. The typings sample
[`test/drift/types-sample.ts`](../../../../api/node/test/drift/types-sample.ts) is checked
with `tsc --noEmit --strict` outside the repository (TypeScript is not a
dependency).

## Related

- [Front ends](README.md): the command and packaging.
- [Calls](../calls/README.md): the table the clients are built from.
- [Errors and events](../calls/errors-and-events.md): codes and event delivery.
- [MCP](mcp.md): the server over the Node binding.
