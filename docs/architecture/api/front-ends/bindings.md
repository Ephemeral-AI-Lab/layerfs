# Bindings

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The Node binding: a native library that passes JSON text to `layerfs_api::call_json` once per call, and a package that builds one function per table entry over it, within [Front ends](README.md). (A Python binding shipped in 2.0.0 and was removed after it.)

| | |
| --- | --- |
| Source | [`api/crates/layerfs-node/src`](../../../../api/crates/layerfs-node/src), [`api/node`](../../../../api/node), [`node-types.mjs`](../../../../api/scripts/node-types.mjs), [`native-addon.mjs`](../../../../api/scripts/native-addon.mjs) |

The binding's rules: the client is built from the table
(`table_json`), so a call is added only in `layerfs-api`; arguments are split
into positionals and options, checked lightly (too many positionals, unknown
option, a function option that is not a function → `InvalidInput` before any
native call) and checked again by the library; `null` leaves a value
out; bytes cross as `{ "base64": "…" }` and come back as `Buffer`;
every event reaches its function before the call settles; `signal` passes
a per-call `AbortSignal` (`StopHandle`) that asks that call alone to
stop at its next checkpoint (`Stopped` with `detail { phase, committed, where }`);
a refusal becomes `LayerFSError` (`code`, `message`, `fix`, the next-call fields as properties,
`detail` only when the call asked for the long form); `log_tag` names the call-log line, with
client `node`. A client names a LayerFS root, never a home: the
root defaults to `LAYERFS_ROOT`, else `~/.layerfs`, and its home is
`<root>/home`, or the root while it holds `layerfs.json`, decided by the
library.

## layerfs-node

```text
api/crates/layerfs-node (cdylib, napi 2.16, napi4)
  call.rs  table()  -> layerfs_api::table_json()
           Calls    -> a thread per ordinary call and a reserved cancellation
                       worker: call_json once, events and answer through
                       one queue per Node environment
           close()  -> layerfs_api::close(): close_idle(0),
                       end_idle_sessions(250 ms)
  control.rs        the reserved cancellation worker (layerfs-cancel) and its
                       one-job helpers (layerfs-cancel-assist)
api/node/src
  index.js    table, families, client(), bind(), close(),
              default export (all ten families) and named family exports
  native.js   loads layerfs.node and routes queued messages to their callers
  values.js   encode / decode: exact whole numbers, {"base64": ...}
  errors.js   LayerFSError { code, message, fix, detail, ...next-call fields }
  index.d.ts  generated from the table
```

```text
JS thread                           the call's own thread
lfs.file.read(p, b, path, {..})
 | split positionals / options; functions kept in `on`
 +--- Calls.start(request, cancellation) ------------------> spawn a thread;
 |                                                          call_json once
 <-- onEvent(text) ----------------------------------------- each event
 <-- '{"value":...}' or '{"refused":...}' ------------------- answer
 v answer.value, or throw LayerFSError
```

| Rule | Behaviour | Source |
| --- | --- | --- |
| Client | `client({ root, scope })` (any other key refused `InvalidInput`) makes one function per entry, grouped by family, frozen; the default export and the family exports use `client()`. The named exports are nine families; `home` is on the default export and on a client only (`layerfs.home.get()`) | [`index.js`](../../../../api/node/src/index.js) |
| Options object | a trailing plain object is the options when there are more values than positionals, or when its slot is not a `json` positional, so an optional positional can be left off | `bind` |
| `stream: true` | without `stdout`/`stderr` functions, output goes to `process.stdout`/`process.stderr` | `bind` |
| Event order | a Node environment has one queue for events and answers. Each call's answer is queued after its last event. The threadsafe function wakes JavaScript to drain up to 64 messages at a time. The package runs handlers in the async context of their call and settles its promise after delivering its events | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs), [`native.js`](../../../../api/node/src/native.js) |
| Thread | ordinary calls run on threads of their own (`layerfs-call`), keeping Node's worker pool available. The addon reserves one worker per Node environment (`layerfs-cancel`) at initialization. Each `workspace.cancel` is queued once. If cancellation work is already queued or running, the addon can also start a helper to run the next cancellation concurrently. When the OS refuses additional threads, the reserved worker can still drain the queue. A call that would bind a private Workspace beyond the open Store's admission (`CALLS`, 64 at once per Store) is refused `Failed` with the bind's text (`Capacity: …`). An ordinary call with no thread is refused `Unavailable` before anything ran, with no call-log line. A panic ends the job it ran in and nothing else. The library answers a panic in a call, and one in the rest of its JSON entry, as `Unknown` ([Uncertain outcomes](../calls/errors-and-events.md#uncertain-outcomes)); each thread of the binding catches what is left, so the call still answers `Unknown`, its queued events first. A panicking job on the reserved worker ends that worker's turn alone: the worker stays for the cancellations after it, as ready to run them without a helper as before. The queue's lock and the delivery lock are recovered after a panic, never refused as poisoned. A panic's own message is on the process's stderr | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs), [`control.rs`](../../../../api/crates/layerfs-node/src/control.rs), [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) `CALLS` |
| Node shutdown | the delivery handle keeps the environment alive while calls are pending. During Worker teardown, the addon's cleanup hook releases the handle and discards undelivered messages under the same lock that workers use to queue them. Calls still running can finish without entering Node-API | [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs) |
| A throwing handler | a synchronous throw becomes `process.emitWarning(…, "LayerFSHandlerWarning")` and the call goes on; an `async` handler's rejection is not awaited | `bind` |
| Values in | `bigint` as exact digits (the library refuses past signed 64 bits); `number` only when safe or a fraction; `NaN`, `±Infinity`, unsafe integers, `Map`, `Set`, `ArrayBuffer`, typed arrays other than `Uint8Array`, `DataView`, functions, symbols, cycles and lone surrogates refused `InvalidInput` before any call; `Uint8Array`/`Buffer` → `{ base64 }` | [`values.js`](../../../../api/node/src/values.js) |
| Values out | a whole number as `number` when safe, else `bigint`; `{ base64 }` → `Buffer`, so exec output is a `string` or a `Buffer` per event. A map whose only key is `base64` with base64 text is bytes both ways | [`values.js`](../../../../api/node/src/values.js) |
| Outside the table | `close()` only, synchronous, answering how many Stores it closed. The seven doctors are table calls (`layerfs.home.doctor()`, …); the 1.x `doctor()` function and `doctor.fix` were removed with no alias | [`index.js`](../../../../api/node/src/index.js) |
| Loading | the file `LAYERFS_NATIVE` names, else `layerfs.node` beside `src`; nothing else is tried. A missing or unloadable file throws one error naming the path, `platform/arch`, the Node version and how to build | [`native.js`](../../../../api/node/src/native.js) |
| Build | `npm --prefix api run build:native` runs `cargo +1.85.1 build --offline --locked [--release] -p layerfs-node` (`--debug` for dev; `--features tls` opt-in; PostgreSQL is always built) and copies the result to `api/node/layerfs.node`, or `LAYERFS_NATIVE_OUTPUT`, through a staged rename. Only `darwin` and `linux`; a set `CARGO_BUILD_TARGET` or a target outside the worktree is refused | [`native-addon.mjs`](../../../../api/scripts/native-addon.mjs) |
| Typings | `index.d.ts` from the table (`npm --prefix api run gen:types`; `--check` compares): per family an interface, positionals typed by kind (`int` → `number \| bigint`, `size` → `number \| bigint \| string`, `content` → `string \| Uint8Array`, `json` → `Value`), options extending `CallOptions` (`detail`, `with`, `log_tag`; an entry with sections narrows `with` to their names); every call answers `Promise<Result>`, since the table has no result schema | [`node-types.mjs`](../../../../api/scripts/node-types.mjs) |

The package is an ES module, MIT, for Node 22 or later (exact whole numbers
use `JSON.rawJSON` and the source text of `JSON.parse`)
([`package.json`](../../../../api/node/package.json)). The workspace root
[`api/package.json`](../../../../api/package.json) (`layerfs-js`, private)
links it and holds the build and type scripts.

| Test | Checks |
| --- | --- |
| [`every-call.test.mjs`](../../../../api/node/test/calls/every-call.test.mjs) | ten families and 90 calls, every function; required-argument refusals; a Store, Init with progress, file and Branch calls, bytes, a folder scope; the call log's `client` and `log_tag` |
| [`shell.test.mjs`](../../../../api/node/test/contract/shell.test.mjs) | the command and the package refuse every call alike; a live Store read both ways (needs `target/debug/layerfs`) |
| [`events.test.mjs`](../../../../api/node/test/calls/events.test.mjs), [`progress.test.mjs`](../../../../api/node/test/calls/progress.test.mjs) | handler failures, delivery before settling, exec output through functions and `stream: true` (exec half needs `LAYERFS_DAEMON`) |
| [`values.test.mjs`](../../../../api/node/test/native/values.test.mjs) | exact `bigint`, refused values, bytes and the one-key map |
| [`native.test.mjs`](../../../../api/node/test/native/native.test.mjs) | a missing addon is one clear error; `LAYERFS_NATIVE` wins; no fallback is tried |
| [`package.test.mjs`](../../../../api/node/test/drift/package.test.mjs) | licence, file list, `engines`, and `index.d.ts` equal to what the table generates |
| [`close.test.mjs`](../../../../api/node/test/calls/close.test.mjs) | `close()`, the one function outside the table |
| [`concurrency.test.mjs`](../../../../api/node/test/calls/concurrency.test.mjs) | eight calls blocked in a read leave a fast call and `fs.readFile` runnable in a child Node with a pool of four; a Node Worker can shut down while its native calls complete and the parent can still make calls |
| [`panic.test.mjs`](../../../../api/node/test/native/panic.test.mjs) | using the test-only addon (`cargo +1.85.1 build --offline --locked -p layerfs-node --example test_addon`): a panic refuses one Node call after its events while two calls in flight still settle; a panic outside the library's own guard, on a call's thread and on the reserved cancellation worker, is refused `Unknown` the same way, its event first, and a later cancellation still answers; a raw panicking job on the reserved worker, then a burst of panicking and plain jobs that its helpers run, leaves that worker serving on the same thread |
| [`thread-budget.test.mjs`](../../../../api/node/test/native/thread-budget.test.mjs) | a blocked cancellation leaves cancellation in another home runnable; `workspace.cancel` reaches dispatch when ordinary calls cannot start another native thread. For the last case, set `LAYERFS_TEST_THREAD_LIMIT=1` in a Linux test container with a process limit such as `--pids-limit=24` |
| [`doctor.test.mjs`](../../../../api/node/test/calls/doctor.test.mjs) | `home.doctor` and its siblings as table calls that change nothing; `home.leftovers` and `home.prune` are gone |
| [`coverage.test.mjs`](../../../../api/node/test/drift/coverage.test.mjs), [`front-ends.test.mjs`](../../../../api/node/test/contract/front-ends.test.mjs) | the [coverage matrix](../calls/coverage.md) and cross-front-end answers |

Build the addon first; run one file at a time, for example
`perl -e 'alarm 120; exec @ARGV' node --test api/node/test/calls/every-call.test.mjs`, with
`TMPDIR` on ext4, xfs or btrfs. The typings sample
[`test/drift/types-sample.ts`](../../../../api/node/test/drift/types-sample.ts) is checked
with `tsc --noEmit --strict` outside the repository (TypeScript is not a
dependency).

Doctors and `backup.test_write` accept an `AbortSignal` in the options.
Cancellation belongs to that invocation. Doctors answer a partial report,
and a cancelled bucket write test reports the outcome of any attempted PUT
and its cleanup.

## Related

- [Front ends](README.md): the command and packaging.
- [Calls](../calls/README.md): the table the clients are built from.
- [Errors and events](../calls/errors-and-events.md): codes and event delivery.
- [MCP](mcp.md): the server over the Node binding.
