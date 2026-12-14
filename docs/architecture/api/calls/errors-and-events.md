# Errors and events

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

What a call answers when it does not succeed, and what a running call sends its caller before it answers: progress events and `workspace.exec` output, within [Calls](README.md).

| | |
| --- | --- |
| Source | [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs), [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`events.rs`](../../../../control/crates/layerfs-home/src/reply/events.rs), [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs), [`dispatch/context.rs`](../../../../api/crates/layerfs-api/src/dispatch/context.rs), [`sandbox/route.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs), [`sandbox/output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) |

## Refusals

Every call answers `Outcome = Result<SdkValue, SdkRefusal>`
([`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs)). A
refusal is `{ code, message, detail }` inside the library: `code` is a stable
text, `message` is for people and names the next call where there is one,
`detail` is null or a map (`{entity, phase, op}`, `{missing}`,
`{needed, free}`, `{path}`, ...).

At the call boundary (call surface 2.0) the dispatcher folds the code into
one of **fourteen public codes** (`outcome::CODES`, `FOLDS`, `public_code`;
[`answer/refusal.rs`](../../../../api/crates/layerfs-api/src/dispatch/answer/refusal.rs)
`public`) and every front end prints or raises one map
(`refusal::value`): `{ error, message }`, then `fix` when there is one, then
the fields the next call needs, flat. The long form (the call asked
`detail`) always has `fix`, and adds `detail`: what the refusing code
recorded, with the raised code as `detail.code` when it was folded. The
call log keeps the raised code.

```text
 SdkRefusal { code, message, detail }        detail.fix, detail.next: conventions
   dispatcher:  code -> public code (the raised one kept as detail.code)
   short:       {"error", "message", "fix"?, ...next fields}
   long:        {"error", "message", "fix", ...next fields, "detail"}
   Node:    throws LayerFSError (error = code, message, fix, fields, detail)
   CLI:     one JSON line on stderr, exit 125 (130 for `Stopped`, 2 for a wrong command line;
            3, outcome unknown, when a second signal ends it before its answer is written)
   MCP:     isError, the same map as text
   text:    {"refused": <the map>}   (call_json)
```

Control code attaches the two extras with `outcome::with_fix(refusal, "one
shell line")` and `outcome::with_next(refusal, "commit", head)`; they travel
in `detail` under the keys `fix` and `next`, so a refusal that crosses a
worker frame keeps them, and `refusal::value` lifts them out.

| Public code | Raised codes it holds (`FOLDS`) |
| --- | --- |
| `NotFound` | `NoSuchStore`, `NoSuchProject`, `NoSuchBranch`, `NoSuchCommit`, `NoSuchPath`, `NoSuchSandbox`, `NoStore`, `NoCommit`, `NotInHistory`, `NotMounted`, `Removed`, `NoMatch` |
| `Exists` | `NameTaken` |
| `InUse` | `MountsActive` |
| `Conflict` | `HeadMoved` |
| `InvalidInput` | `NotFile`, `IsDirectory`, `NotDirectory`, `NotEmpty`, `Binary`, `ReservedName`, `ReadOnly`, `NoMergeBase`, `TooLarge`, `AmbiguousMatch` |
| `Capacity` | `NoSpace` |
| `Unsupported` | `OldStore` |
| `Unavailable` | `Denied`, `Unauthorized`, `StaleSandbox`, `StaleStore`, `Timeout` |
| `Failed` | `UnknownMethod`, and any code neither list names |

`Busy`, `Unresolved`, `Dirty` and `Unknown` hold only themselves. The table below lists the codes as they are raised.

| Code | Meaning | Raised in (examples) |
| --- | --- | --- |
| `InvalidInput` | the request is wrong for this call or name; nothing happened. Also every folder-scope refusal (`out of scope: …`) | [`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs), [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs), [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) |
| `NotFound` | no machine, bucket or Store of that name, for a call that names it directly | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs), [`bucket/record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs), [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) |
| `NoSuchStore`, `NoSuchProject` | the Store or project of a `<store>/<project>` argument is missing | [`resolve.rs`](../../../../control/crates/layerfs-store/src/admin/route/resolve.rs) |
| `NoSuchBranch`, `NoSuchCommit` | no such Branch, or no such Commit on it | [`data/branch.rs`](../../../../control/crates/layerfs-store/src/data/branch.rs), [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) |
| `NoSuchSandbox`, `NotMounted` | no Sandbox of that name; no Workspace of that name or path | [`family.rs`](../../../../control/crates/layerfs-sandbox/src/family.rs), [`machine/serve.rs`](../../../../control/crates/layerfs-workspace/src/machine/serve.rs) |
| `NoSuchPath`, `IsDirectory`, `NotDirectory`, `NotFile`, `NotEmpty`, `Binary` | path refusals of the `file` calls | [`change/mutation.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs), [`filesystem/`](../../../../engine/crates/layerfs-store-service/src/filesystem) |
| `Removed` | a path is hidden by `project.hide_path`; `detail.paths[]` names each hidden path and the frontier serial that governs it | [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs), [`history/error.rs`](../../../../core/crates/layerfs-history/src/error.rs) |
| `StaleStore` | the Store was replaced or moved under this handle; nothing on it is read or written | [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs), [`sqlite/lifecycle/identity.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/identity.rs) |
| `Exists`, `NameTaken`, `ReservedName` | a name is taken or reserved; a database already connected | [`postgresql/connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs), [`history/branch.rs`](../../../../engine/crates/layerfs-store-service/src/history/branch.rs) |
| `InUse` | held: running Sandboxes, processes with the Store open, Stores on a machine | [`cache.rs`](../../../../control/crates/layerfs-store/src/admin/open/cache.rs), [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) |
| `Busy` | another operation runs on the entity (`detail {entity, phase, op}`) or an ended one whose end cannot be proved (a worker's compaction or Init that may still run: its `op` is kept, and a lease or mount goes on without settling it), no daemon connection came free, or a Store's writable open met SQLite's busy lock before any effect (the open wrote nothing, so the caller may repeat the call); nothing was attempted | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs), [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) |
| `Unresolved` | an earlier `project.init`/`project.delete` or `store.remove` operation ended `Unknown` and its process is gone; dead Store move/compact/upgrade, Sandbox (`create`/`remove`), and machine (`create`/`remove`/`start`/`stop`) `op`s settle into `last_op` on the next write instead. The engine's admission answers it for an operation **marked uncertain** — its outcome is unknown and its owner may still run; the flag alone decides, not the owner's liveness. SQLite and PostgreSQL share that rule, and on PostgreSQL a Store-scope GC intent (compaction) with no `gc_op` row reaches it too | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`gc/admission/intents.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/intents.rs), [`lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) |
| `Conflict`, `HeadMoved` | a merge or Commit conflict, or the Branch head moved; for `backup.restore`, the Store changed since its last transfer; for a dead `op`'s settle (Store, project, machine, Sandbox), the record changed between the settle's one decision and its one write (nothing written, the `op` kept for the next call); for `project.hide_path`, a head moved, or a Branch appeared at an unchecked node, between the call's check of the path and its marker's write (nothing written) | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs), [`gc/admission/removal.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/removal.rs) |
| `Dirty`, `MountsActive` | unmount with uncommitted changes; `project.delete` while a Workspace of the project is mounted (`sandbox.remove` without `--force` while one is mounted is `InUse` itself) | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`delete/run.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/run.rs), [`remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/remove.rs) |
| `Capacity` | no room: a full Sandbox (16 Workspaces), a full disk (`detail {needed, free}`), a bounded engine limit; the Store's own refusal of that name when the OS refused to start a watcher or copy thread (an audit, a structural check, a snapshot, the SQLite compaction's stop watcher `layerfs-compact-stop-watch` in [`compact/build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs)), which the call that meets it raises under its own code | [`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs), [`backend/sqlite/move_phases.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs), [`postgresql/diagnostic/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/run.rs), [`sqlite/diagnostic/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/run.rs), [`sqlite/diagnostic/structure.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/structure.rs), [`sqlite/lifecycle/snapshot.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/snapshot.rs) |
| `TooLarge` | a worker frame or daemon control record would be too large; nothing was sent. Also the daemon's `workspace.changes` refusal when one overlay row's entries do not fit an answer record: the request was read and changed nothing | [`guest/frame.rs`](../../../../control/crates/layerfs-machine/src/route/guest/frame.rs), [`daemon/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/call.rs), [`list_changed.rs`](../../../../engine/crates/layerfs-daemon/src/operator/list_changed.rs) |
| `Unsupported` | not possible on this host, not built (`detail.missing` names tools), or new work on a removed platform | [`bundle.rs`](../../../../control/crates/layerfs-machine/src/setup/bundle.rs), [`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| `OldStore` | the Store is of an older schema version this release neither reads nor migrates (#776): a SQLite Store of schema version 2 to 4, a PostgreSQL Store of schema version 2 to 5. Its message is the version refusal itself ("SQLite Store schema version 2 (…): not supported by this release and not migrated; create a new Store"); its `fix` is `layerfs store upgrade <store>` when this build has a step from its version (SQLite 2 to 4, PostgreSQL 3 to 5; #804), else `layerfs store remove <store>` (sqlite) or `layerfs store disconnect <store>` (PostgreSQL, which keeps the data). Folded into `Unsupported`: this build cannot open it, and nothing was opened or changed. A project of such a Store is `blocked` by it with the reason `outdated`; `sandbox.remove` of a Sandbox whose Store it is answers it with the fix `layerfs sandbox remove <sandbox> --force`, except on a machine with a worker, whose close goes on without the Store (each mount intent it cannot end there is named in its `left`); `workspace.unmount` goes on without it everywhere (it asks only the Workspace's daemon, and one whose daemon is gone is forgotten from its records) | [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) `OpenRefusal::Outdated`, [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`state.rs`](../../../../control/crates/layerfs-store/src/admin/status/state.rs) `OLD_STORE`, `outdated_fix` |
| `Unavailable`, `Denied` | a server, bucket, worker or host cannot be reached, or refused the login or secret; the Node binding with no thread for the call (refused before anything ran, no call-log line); the OS refused a thread before the step it guards ran (a daemon connection's fence, a capacity read's bound, an exec's report, a Docker reader, a verify's cancel watcher, a worker compaction's or Store upgrade's cancel sender `layerfs-worker-cancel` or watcher `layerfs-worker-cancel-watch`, both admitted before the compaction or upgrade request is sent (none is), a Store open's reaper, a backup's transfer [`create` holds its lease, checks the bucket, and stages or fetches the snapshot first], or a progress-phase thread [`layerfs-phase` in `store.compact`, `store.upgrade`, `project.init` `install`, `backup.create` `snapshot`, `store.move` worker steps or local `install`/`retire`, and `export`/`unpack` in `machine.load_image` or `sandbox.create --image`]): nothing of that guarded step was sent or run | [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs), [`serve.rs`](../../../../api/crates/layerfs-api/src/worker/serve.rs), [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs), [`channel/fence.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/fence.rs), [`capacity.rs`](../../../../control/crates/layerfs-sandbox/src/status/capacity.rs), [`stream.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/stream.rs), [`docker.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/docker.rs), [`connection.rs`](../../../../api/crates/layerfs-api/src/worker/connection.rs), [`open/close.rs`](../../../../control/crates/layerfs-store/src/admin/open/close.rs), [`jobs/create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`jobs/progress.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/progress.rs), [`upgrade.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs), [`events.rs`](../../../../control/crates/layerfs-home/src/reply/events.rs) |
| `StaleSandbox`, `NoStore`, `Unauthorized`, `UnknownMethod` | a saved daemon not ready; a Store file missing where it should be; a Sandbox record not owned by this user or not private; an operation no one serves | [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs), [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`discovery.rs`](../../../../control/crates/layerfs-sandbox/src/record/discovery.rs) |
| `Failed` | tried and did not happen, or no code of its own (`outcome::failed`); whatever exists is kept. A Store upgrade's cancel watcher thread the OS refused to start answers `Failed` in this process, naming it (SQLite changes nothing; PostgreSQL sends no conversion after its check query), and so does the SQLite engine's own watcher inside a worker (the engine maps it to `Failed`, nothing changed; layerfs-project#213) | [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs) |
| `Stopped` | stopped by the caller's per-call stop request (or the first `SIGINT`/`SIGTERM` in the `layerfs` CLI on a stoppable call: `store.move`, `store.compact`, `store.upgrade`, `backup.create`, `backup.restore`, `project.init`, `project.export`, `machine.create`, `machine.start`, `machine.stop`, `machine.remove`, `machine.load_image`, `sandbox.create`, `sandbox.remove`; a second signal before the answer is written in full, while the call runs, during `layerfs_api::close` or while the answer's write is blocked or partial, exits at once with 3, the outcome unknown, never 130; once the answer is written a second signal changes neither the exit code nor the output: owner decision I2) at a checkpoint or stoppable home/Store lock wait before COMMIT or install (or during `store.move`'s `retire` after `record` and before the source's delete is sent: once it is sent the move runs to its answer, never `Stopped` with a deleted copy reported kept, or post-upload/post-install Store record lock wait in `backup.create`/`backup.restore` with `committed: true`), before entering `boot` in `machine.create`/`machine.start`, `stop` in `machine.stop`/`sandbox.remove`, `delete` in `machine.remove`, `start` in `sandbox.create`, or in `send`/before `unpack` during `machine.load_image` or `sandbox.create --image`; `detail` holds `{ phase, committed, where }` (`where` is the target machine for `machine.*` and `sandbox.*` calls, the machine a sqlite Store lives on after stopping — `from` before `record` and `to` from `retire` on for `store.move`, and the Store's machine or target in-process host machine for `store.compact`, `store.upgrade`, `backup.create`, `backup.restore`, and sqlite `project.init` — and `null` for PostgreSQL Stores, `project.export`, and calls without a Store machine). Only the stop's own refusal is `Stopped`: a failure of its own after a stop request (a compaction build's I/O or capacity failure, a backup load's sha256, open or binding check) keeps its own code, and an interrupted SQLite statement reads as the stop. The settlement of a `Stopped` waits for the Store lock with its ordinary bounded wait. A worker's `store.cancel` or a PostgreSQL cancel request stops the same `store.upgrade` run. A cancel watcher thread the OS refused to start answers `Failed` in this process, `Unavailable` over a worker, naming it (SQLite changes nothing, PostgreSQL sends no conversion after its check query, and a worker upgrade sends no upgrade request; layerfs-project#213). | [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs), [`context.rs`](../../../../api/crates/layerfs-api/src/dispatch/context.rs), [`signals.rs`](../../../../api/crates/layerfs-cli/src/signals.rs), [`upgrade.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs), [`sqlite/upgrade/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/upgrade/run.rs), [`postgresql/upgrade/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/upgrade/run.rs) |
| `Unknown` | the outcome is not known; a GC call names its durable operation (`detail {entity, phase, op}`, with `phase`/`op` null when none is known) | [Uncertain outcomes](#uncertain-outcomes) |

A daemon refusal of a Workspace call carries the daemon's `ControlCode` as
its code (`Busy`, `HeadMoved`, `Missing`, `Capacity`, `Invalid`, `Failed`,
`Unknown`) with `detail.phase`
([`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) `refusal`).

### Refusal order

Refusals that come before any effect, in the order a call meets them
([`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs)):

| Step | Refusal | Source |
| --- | --- | --- |
| 1. text front ends parse arguments and scope | `InvalidInput` (bad JSON) | [`run/call_json.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call_json.rs) |
| 2. find `family.call` | `InvalidInput` "no call named …" | [`dispatch/table.rs`](../../../../api/crates/layerfs-api/src/dispatch/table.rs) `find` |
| 3. check arguments | `InvalidInput`: not named fields, unknown argument, a function crossing in, missing positional, wrong kind, bad size | [`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs) |
| 4. apply folder scope | `InvalidInput` `out of scope: history`, `path`, `branch`, `project` or the call's name | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) `apply` |
| 5. find the home in the root | `InvalidInput`: the root not absolute, or neither `LAYERFS_ROOT` nor `HOME` set | [`disk/root.rs`](../../../../control/crates/layerfs-home/src/disk/root.rs) `home` |
| 6. platform policy | `Unsupported`: new work on a removed platform's machine | [`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| 7. open the home | the home's refusal: a folder that is not a LayerFS 2.0 home (a `layerfs.json` of another layout, or anything but `layerfs.lock`, the integration folders and `.DS_Store` with no `layerfs.json`) `Unsupported` with the fix `mv <home> <home>.old && layerfs home init`; a home whose data is there but whose `layerfs.json` is missing `Unsupported` with the fix `layerfs home init --adopt`; a machine's worker root (its data disk's content) `Unsupported` with the fix `unset LAYERFS_HOME`, never `mv`; a LayerFS root opened as a home `InvalidInput` with the fix `export LAYERFS_ROOT=<folder>`; an unreadable `layerfs.json` `Failed`; the home lock `Unavailable` | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `open`, `classify`, `worker_root_shape` |
| 8. scope owns the Workspace | `InvalidInput` `out of scope: sandbox` or `workspace`; on a worker machine the worker's own `out of scope: workspace`, before any effect (`in_scope` in [`route/machine/send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)) | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) `owns` |
| 9. family checks | `NoSuch*`, `NotFound`, `Busy`, `Unresolved`, `InUse`, worker `Unavailable` | family code |

The CLI refuses a wrong command line itself, with exit 2, before any call
([`parse.rs`](../../../../api/crates/layerfs-cli/src/parse.rs)).

## Uncertain outcomes

```text
 call --> work starts --> request sent / effect may have happened
                               |
                  answer lost, or engine cannot tell
                               v
                       refusal "Unknown"
                               |
     | operation with an intent (op)                       | Store call
     | project init/delete, store remove                   | (file write,
     |                                                     |  merge, ...)
     v                                                     v
 record keeps op {uncertain: true}               engine keeps the private
 + line in log/uncertain.jsonl                   Workspace; detail names it
     |
     v  its process gone, later calls on the entity:
 "Unresolved"  --> show: sandbox get | project get
                   clear: sandbox remove | project delete
 (dead store, sandbox & machine ops settle to last_op on next write)
```

| Code | Outcome | Source |
| --- | --- | --- |
| `Unknown` | may have happened. Every call is one attempt; nothing is resent. A GC call's detail names its entity and, when one is known, its durable op. Read state with `list`, `get` or `status` before acting again | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) `lost`, `answer`; [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) `retain`; [`bucket/record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) |
| `Unknown` after a panic | may have happened: the call's own code panicked (its checks, scope, family function or answer shaping) and the dispatcher caught it before it reached a front end's boundary (layerfs-project#210), so the process goes on and other calls settle. The call is logged as refused like any other, the panic's own message is on the process's stderr, and no detail is added | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `call_from` |
| `Unresolved` | an earlier `Unknown` on this entity stands; this call did nothing | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) `blocks` |
| daemon `Unknown` | a Workspace operation's outcome is uncertain at the daemon | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) `ControlCode::Unknown` |
| `attempted: true` (`Failed`, or `Unavailable` with `outcome: "unknown"`) after a daemon exchange or a runtime stop, delete or reopen | uncertain, though the code is not `Unknown`: the request was sent and no answer settled it. The message says so in words ("the request was sent; its outcome is not known"; a failed connection fence is named too), and `attempted: true` is flat beside `error` in both forms and in the long form's `detail` | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) `failure`, `mount_failure`, `wire`, `uncertain` |
| `Busy` | known: nothing was attempted, including a `Busy` Store open (the open changed nothing) | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs), [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs) |
| `Unavailable`, `Denied`, `TooLarge` from a worker | known: the request was not sent | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) (`Unreached`) |

Intents are written by
[`sqlite/family.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/family.rs),
[`sqlite/remove.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/remove.rs),
[`backend/sqlite/move_phases.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs),
machine [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs) and
[`remove.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/remove.rs),
and Sandbox [`create.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/create.rs) and
[`remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/remove.rs).
A read never clears an intent. An engine read that fails is a known `Failed`,
never `Unknown` (`read_failure` in
[`change/mutation.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs)).
After an `Unknown` from `project.init` on a worker, a staged copy left by
`send` `Unknown` (or `install` `Unavailable`) is recorded as an `init_staged`
leftover and cleaned by `project.delete` or `store.remove` (the first failure
their answer), or by `leftovers::clean` before `store.compact`, `store.move`,
`store.upgrade`, `backup.create` or `backup.restore` begins (a failure in
`sweep.jsonl`; `store.doctor` reports it and deletes nothing;
[Store leftovers](../../control/doctor/checks.md#store-leftovers)); a copy that cannot be recorded keeps the entry. A settle of the Init's claim
that fails never replaces the Init's own refusal (an `Unknown` stays `Unknown`): it is
answered beside it, in the message and as `detail.settle { code, message }`. So is a stopped worker Init's failure to discard or record its sent copy: the answer stays `Stopped` (130) and the entry stays for the next call. Every Store operation ends the same way (layerfs-project#373 B6):
`intent::beside` in [`admin/record/intent.rs`](../../../../control/crates/layerfs-store/src/admin/record/intent.rs) is the one place that builds `detail.settle` (and
`detail.cleanup`, `; cleaning up failed too: …`, for what a call made and could not remove, such as a restore's install whose record could not be written): the
code stays the call's, a detail that has the key keeps its first failure, and the message names each. A call that answers its own `Stopped` in place of a step's (an upgrade's `check`, a compaction's `mark`, a backup's or a restore's phase) keeps the step's `detail.settle` and `detail.cleanup` (`intent::restopped`, layerfs-project#373 review 2). An end that could not be written leaves the `op` on the
record: its message says the record still names it as running in that process, which other processes read until the process ends, and the next call that takes
the record then settles it; the process itself reads it ended at once. A record that is gone is said to be gone instead, and a failure beside an answer never
says "nothing was changed", which a lock's expiry says of its own wait only (#373 review F1, F2). A success that could not end its `op` keeps its answer: `store.upgrade` says so among its
`warnings`, `store.compact` (whose report has no place for it) in `sweep.jsonl`. A dead compaction on a PostgreSQL Store whose server does not answer refuses with the
server's own error and code (`Unavailable`, `Denied`, `Failed`), never `Busy` (#373 N10). An unsettled `install` `Unknown` is settled forward by write or
maintenance calls, refused `Busy` while the worker's Init still holds its copy ([`init/run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs),
[`settle.rs`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs)).

## Progress events

Every call gets one event sink, [`Context`](../../../../api/crates/layerfs-api/src/dispatch/context.rs),
over [`Events`](../../../../control/crates/layerfs-home/src/reply/events.rs):
`progress(v)` sends `{ progress: v }`, `phase(phase, done, total, extra)`
sends the call surface's event `{ progress: { phase, done, total, … } }`
(`done` and `total` null where the phase has no count), `event(e)` passes a
worker's event as it came, `output(stream, bytes)` sends `{ stream, bytes }`. Events are sent on
the call's own thread, before it returns.

Twenty calls declare the shared `PROGRESS` option (`on_progress`; CLI
`--progress`) in their entries; `help --json` and Node's `table` show them as
`progress: true` and list their ordered `phases: [{ name, commit, bytes }]`
under `form` (`commit` marks the atomic commit point; `bytes` marks phases
whose `done` and `total` count bytes).
`workspace.exec` alone also declares the `stdout` and `stderr` functions. A
function never crosses into the library:
[`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs)
refuses one as a value.

Every progress event is `{ phase, done, total }`; two kinds of call add a
key (`node` for doctors, `exec` for `workspace.exec`), and a phase without
byte counts emits `{ phase, done: null, total: null, alive_ms }` every 3 s
(`HEARTBEAT_INTERVAL`) while it runs so long phases such as `build`
or `convert` visibly stay alive. What `done` and `total` count depends on the
call:

| Calls | `done`, `total` | Source |
| --- | --- | --- |
| `project.init`, `store.move`, `backup.create`, `backup.restore` | bytes while a phase moves bytes, else null | [`sqlite/family.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/family.rs), [`jobs/progress.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/progress.rs) |
| `project.export` | `done` the bytes written so far; `total` the pinned node's recorded logical bytes (the value `project.stats` starts from, one record read, no prescan) on every event, raised to `done` when the export writes more (a hard link's bytes once per path), and at `finalize` exactly the bytes written (below the estimate when hidden paths were skipped); a worker sends the estimate in its `prepare` event | [`project/export/writer.rs`](../../../../control/crates/layerfs-store/src/data/project/export/writer.rs) `phase_event` |
| `store.compact` | bytes during SQLite `build`, else null (periodic `alive_ms` heartbeats when a phase runs > 3 s) | [`compact.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs), [`build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs) |
| `store.upgrade` | null (`alive_ms` heartbeats every 3 s while a phase runs) | [`upgrade.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs) |
| `machine.start`, `machine.stop`, `machine.create`, `machine.remove`, `machine.load_image`, `sandbox.create`, `sandbox.remove` | the call's phases: `done` those finished, `total` how many there are (`boot` in `machine.create`/`machine.start`, `stop` in `machine.stop` and `sandbox.remove`, `delete` in `machine.remove`, `start` in `sandbox.create`, and `unpack` in `machine.load_image` are marked `commit` and emit `alive_ms` heartbeats while blocking, along with `bundle`/`check`/`export` while waiting on a provider or exporting; a copied image's `send` counts bytes and checks cooperative stop) | [`src/lifecycle/progress.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/progress.rs) `Phases` |
| `home.doctor`, `project.doctor`, `sandbox.doctor`, `machine.doctor`, `store.doctor` | things checked; each event adds `node`, the finished check | [`doctor/runner.rs`](../../../../control/crates/layerfs-inspect/src/doctor/runner.rs) `finished` |
| `project.verify`, `store.verify` | `physical`, `structural`, `content`; `done` and `total` count work in the phase when known | [`layers.rs`](../../../../control/crates/layerfs-store/src/admin/verify/layers.rs) |
| `workspace.exec` | `{ phase: "start", done: 0, total: 1, exec }`, once, before the command starts; `exec` is the id `workspace.cancel --exec` takes | [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) |

| Call | Phases, in order |
| --- | --- |
| `project.init` | `check`, `send` (worker Stores only: first `done` 0, then one per 8 MiB of tree records, last `done == total`), `install`, `record` |
| `project.export` | `prepare`, `export` (at most one per 200 ms, last at the final count), `finalize` (after the staging folder is renamed onto the destination) |
| `store.move` | `check`, `snapshot`, `send` (8 MiB chunks, [`step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs) `CHUNK`), `verify`, `install`, `record`, `retire` (a Store already on the target machine sends `check` alone) |
| `store.compact` | SQLite: `mark`, `build`, `verify`, `install` (a run with nothing to rebuild sends `mark` alone); PostgreSQL: `mark`, `build` (no byte counts), `swap` (the commit point), `cleanup`. The call table's declared phases (`form.phases`) are the SQLite list |
| `store.upgrade` | SQLite: `check`, `convert`, `verify`, `commit`; PostgreSQL: `check`, `convert` (the server runs the rest in one message). `commit` is the point of no return: a cancel is no longer read, and a front end disables Cancel there; a Store already current sends `check` alone |
| `backup.create` | `check`, `snapshot`, `send` (from a machine to this computer), `hash`, `upload` |
| `backup.restore` | `check`, `download`, `verify`, `install` |
| `machine.load_image` | `inspect`, `lock`, `export` (`alive_ms` heartbeats), `send` (cooperative stop checks), `unpack` (`commit`, `alive_ms` heartbeats) |
| `machine.start` | `bundle` (`alive_ms` heartbeats while settling/probing), `image` (a docker machine loading the bundle's image), `boot` (`commit`, `alive_ms` heartbeats), `worker` |
| `machine.stop` | `check` (`alive_ms` heartbeats while settling/probing), `stop` (`commit`, `alive_ms` heartbeats) |
| `machine.create` | `bundle` (`alive_ms` heartbeats while settling/cleaning), `boot` (`commit`, `alive_ms` heartbeats), `worker` |
| `machine.remove` | `check` (`alive_ms` heartbeats while settling), `delete` (`commit`, `alive_ms` heartbeats) |
| `sandbox.create` | with `--image`, the copy's `inspect`, `lock`, `export`, `send`, `unpack`; then `start` (`commit`, `alive_ms` heartbeats, pre-commit cooperative stop) |
| `sandbox.remove` | `cancel` (with `--force`), `stop` (`commit`, `alive_ms` heartbeats, pre-commit cooperative stop), `delete` |
| `home.doctor` | `self`, then `machines`, `stores`, `buckets` |

Null means unknown or not counted. Only the worker route of `project.init`
measures the tree first, so `total` is not available on every route;
`project.export` estimates its `total` from the pinned node's record on
every route. There
is no sequence number, timestamp, call id or "phase finished" event. Each
family page lists its calls' phases; the doctors' report is in
[the doctors](../../control/doctor/README.md).

### Delivery

| Front end | Progress reaches | A handler that fails | Source |
| --- | --- | --- | --- |
| Node | `on_progress(event.progress)`, the payload only. The addon counts queued events and the call settles only after all are delivered | a synchronous throw becomes `LayerFSHandlerWarning` and later events still arrive; an `async` handler's rejected promise is not awaited, so Node's unhandled-rejection rule applies | [`index.js`](../../../../api/node/src/index.js), [`layerfs-node/src/call.rs`](../../../../api/crates/layerfs-node/src/call.rs) |
| CLI | with `--progress`: a status line on a terminal stderr (`phase: send  120 MiB/512 MiB  23%  (40 MiB/s, ~10s left)`: a byte phase with a known `total` above 0 adds the share done, `floor(100 × done / total)` capped at 100, and once the rate is measured over at least 1 s of the current phase (the rate restarts at each phase change, `output::PhaseClock`) the time left as `~Ns`, `~Nm` or `~NhMm`; a counted phase or an unknown total shows `done/total` alone, [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) `progress_line`), else (or with `LAYERFS_PROGRESS_JSON` set) the event itself as one JSON line on stderr (`{"phase","done","total",…}`, without the `progress` wrapper); written before the result | a write that fails is ignored; the exit code is the outcome's | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) |

Without a function (SDK) or `--progress` (CLI), progress events are dropped.
An event with neither a `progress` nor a `stream` key reaches no function in
any front end. Rate: `project.export` coalesces to at most one `export`
event per 200 ms (`PROGRESS_INTERVAL`); backups send at most one byte update
per 250 ms ([`bucket/progress.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/progress.rs)
`INTERVAL`); the other calls send every event, bounded by structure (phases,
8 MiB chunks, checked things), never per file. The Node addon queues events in an
unbounded thread-safe function (`create_threadsafe_function(0, …)`,
`Blocking`), so a slow Node handler does not slow the call; a full CLI stderr pipe does.
Node has no cancellation.

### What completion means

An event is never proof that anything finished; the only completion is the
call's result. Phase events mark entry: `record` is sent before the record
is written, and `send` reaches `done == total` before the call verifies,
installs and records, each of which can fail or be uncertain. A refusal after
any number of events is still a refusal. An observer that stopped listening
has learned nothing about whether the call ended; read state before acting
again.

## workspace.exec output

Output is delivered live while the command runs when the caller asks (`--stream`
in the CLI; `stream: true` or a `stdout`/`stderr` function in Node, setting
`live: true` on the exec request), on both the machine worker route and the
local `macos-host` route. Calls without `live` keep post-exit delivery. The
final answer is returned after the root command ends (with open descendant
streams drained for at most 200 ms).

```text
 command --> stdout, stderr  (Spool, output.rs: always written first, 1 MiB INLINE then file)
                  |                                    |
                  | (when live: true)                  | (at root exit / POST_EXIT_DRAIN)
                  v                                    v
         LiveChannel (512 KiB bounded,         stream <= 1 MiB (INLINE): answered whole
         non-blocking offer per chunk)         stream > 1 MiB: last 1 MiB + stdout_file/stderr_file
                  |                                    |
        +---------+---------+                          |
        |                   |                          v
   fits in queue      queue full (slow consumer)    drain (stream.rs):
   delivered live     stream stops live offers;     live: unsent remainder [live_sent..total]
   as {stream,bytes}  tracks sent offset            only (no duplicates); non-live: full
   while running      per stream                    spilled file as 1 MiB pages
```

| Rule | Source |
| --- | --- |
| Live delivery is gated by `live` on `Call::Exec` (`--stream`, or Node `stream: true` / `stdout` / `stderr` callbacks); calls without it are unchanged and emit events only after the command ends | [`workspace/exec.rs`](../../../../api/crates/layerfs-api/src/families/workspace/exec.rs), [`index.js`](../../../../api/node/src/index.js), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) |
| Every chunk is written into `Spool` first, so the pipe loop never blocks on the caller; the final answer, 1 MiB tail, `stdout_file`/`stderr_file`, `POST_EXIT_DRAIN` and `output_held` are unchanged | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs), [`live.rs`](../../../../control/crates/layerfs-sandbox/src/exec/live.rs) |
| Each stream is kept in memory up to 1 MiB (`INLINE`); a stream that fits is answered whole. A longer stream is written to `<run folder>/exec/<workspace id>/<exec id>.stdout` (or `.stderr`); the answer carries its last 1 MiB in `stdout`/`stderr` and the file in `stdout_file`/`stderr_file` (`sandbox files` reads it; unmount deletes it). `stdout_bytes` and `stderr_bytes` (long form) give each stream's full size | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) `answer` |
| **Live queue and slow-consumer fallback:** a live exec offers chunks non-blockingly into one bounded queue of 512 KiB (`LIVE_QUEUE_BYTES`, coalescing adjacent same-stream writes up to 64 KiB). When the queue is full, that stream stops offering live chunks and records its contiguous sent byte offset; after exit, `drain` resumes from that offset (from the spool file when spilled, or from the inline buffer when `<= 1 MiB`) so every byte arrives once with zero duplicates and zero loss | [`live.rs`](../../../../control/crates/layerfs-sandbox/src/exec/live.rs), [`stream.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/stream.rs) `drain` |
| **Arrival order between `stdout` and `stderr`:** while both streams stay live, chunks arrive in the order the Sandbox pipe loop reads them (no line-level ordering guarantee across pipes; OS buffering and scheduling decide interleaving). Any stream that fell back delivers its remaining bytes after the command exits (`stdout` remainder, then `stderr` remainder). Non-live calls emit spilled pages (`stdout` then `stderr`) and then inline streams (`stdout` then `stderr`) after exit with no interleaving | [`streams.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/streams.rs), [`stream.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/stream.rs), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) |
| **No duplicates:** bytes accepted into the live queue are delivered before `reporting` returns and are never replayed by `drain` or `exec/call.rs` (`live_streamed: true`) | [`stream.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/stream.rs), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) |
| **Partial output before `Unknown`:** on a live exec whose worker reply is lost, `{ stream, bytes }` events written before the loss may have already reached the caller before `workspace.exec` refuses `Unknown`. Partial output never proves completion; check state or cancel with the `exec` id in the refusal | [`stream.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/stream.rs), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) `lost` |
| Without a function or `--stream`, events are dropped; a spilled stream's file stays until the unmount | [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs) |
| No total is capped (a spilled stream is bounded by free space); the Sandbox backend reads the command's output only as fast as the spool takes it; there is no timeout while the root runs. After the root exits, stdout and stderr are drained for at most 200 ms (`POST_EXIT_DRAIN`): if a descendant still holds either stream open at that limit, the pipes are closed, `output_held: true` is answered, and later output is not returned | [`streams.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/streams.rs), [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) |
| An event's `bytes` is text when valid UTF-8, else `{ base64 }` (Node `Buffer`); chunks and pages cut at byte counts, so one stream may mix both | [`value.rs`](../../../../control/crates/layerfs-home/src/json/value.rs) |
| A spill or drain failure makes the call `Failed` after the command ran, with no exit code in the error | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs), [`stream.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/stream.rs) |

`layerfs workspace exec` exits with the command's own code (0 when it has
none, 1 for a code outside 0 to 255) and prints the result JSON; with
`--stream` it writes the output to this process's stdout and stderr instead
and prints no result. A refusal
exits 125, a usage error 2 ([`parse.rs`](../../../../api/crates/layerfs-cli/src/parse.rs),
[`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs)). A lost reply is
`Unknown` with `exec` beside it and `fix: layerfs workspace cancel
<workspace> --exec <id>`.

## Related

- [Calls](README.md): dispatch, argument kinds and the `PROGRESS` set.
- [SDK](../sdk/README.md): each call's own errors.
- [Front ends](../front-ends/README.md), [bindings](../front-ends/bindings.md): how each shows a refusal and events.
- [Control](../../control/README.md): routing, workers and the daemon channel.
