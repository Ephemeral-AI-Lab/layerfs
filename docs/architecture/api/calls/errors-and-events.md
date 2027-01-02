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
 SdkRefusal { code, message, detail }    detail.fix, detail.next conventions
   dispatcher:  code -> public code (the raised one kept as detail.code)
   short:       {"error", "message", "fix"?, ...next fields}
   long:        {"error", "message", "fix", ...next fields, "detail"}
   Node:    throws LayerFSError (error = code, message, fix, fields, detail)
   CLI:     JSON refusal on stderr with --json, exit 125 (130 for Stopped)
            2 for a wrong command line, 3 for an unknown outcome if a
            second signal ends the CLI before it writes the full answer
   MCP:     isError, the same map as text
   text:    {"refused": <the map>}   (call_json)
```

Control code attaches the two extras with `outcome::with_fix(refusal, "one
shell line")` and `outcome::with_next(refusal, "commit", head)`; they travel
in `detail` under the keys `fix` and `next`, so a refusal that crosses a
worker frame keeps them, and `refusal::value` lifts them out. Of a machine's
worker the caller keeps only a `fix` with one of the lines a worker gives for that
request, on the Store or Sandbox it is for, and only the `next` fields of
`outcome::NEXT_FIELDS`
([`client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs)
`worker_refusal`).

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

`Busy`, `Unresolved`, `Dirty`, `Unknown` and `Stopped` hold only themselves. The table below lists the codes as they are raised.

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
| `Busy` | another operation runs on the entity (`detail {entity, phase, op}`) or an ended one whose end cannot be proved (a worker's compaction or Init that may still run: its `op` is kept, and a lease or mount goes on without settling it), no daemon connection came free, or a Store's writable open met SQLite's busy lock before any effect (the open wrote nothing, so the caller may repeat the call); nothing was attempted. Also a file change, a `branch.merge` or a `branch.publish` the Store refused at its inode reservation, Save, merge or publication: no head moved, and the caller may retry | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs), [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs), [`mutation.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs), [`run.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/run.rs) |
| `Unresolved` | an earlier `project.init`/`project.delete` or `store.remove` operation ended `Unknown` and its process is gone; dead Store move/compact/upgrade and machine (`create`/`remove`/`start`/`stop`) `op`s settle into `last_op` on the next write instead. The engine's admission answers it for an operation **marked uncertain** — its outcome is unknown and its owner may still run; the flag alone decides, not the owner's liveness. SQLite and PostgreSQL share that rule, and on PostgreSQL a Store-scope GC intent (compaction) with no `gc_op` row reaches it too | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`gc/admission/intents.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/intents.rs), [`lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) |
| `Conflict`, `HeadMoved` | a merge or Commit conflict, or the Branch head moved; for `backup.restore`, the Store changed since its last transfer or holds what the file lacks; for a dead `op`'s settle (Store, project or machine), the record changed between the settle's one decision and its one write (nothing written, the `op` kept for the next call); for `project.hide_path`, a head moved, or a Branch appeared at an unchecked node, between the call's check of the path and its marker's write (nothing written); for `branch.fork --at`, `from`'s head or the project epoch changed during ancestry verification (no Branch created); for a file call, a merge or a publication, its own label in the Store is no longer live (`holder label is gone`, no head moved): make the call again. A `workspace.commit` refused for that is `Failed` | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs), [`gc/admission/removal.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/removal.rs) |
| `Dirty`, `MountsActive` | The SDK retains `Dirty` for historical answers. Unmount discards uncommitted edits. `project.delete` while a Workspace of the project is mounted (`sandbox.remove` without `--force` while one is mounted is `InUse` itself) | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`delete/run.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/run.rs), [`remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/remove.rs) |
| `Capacity` | no room: a full Sandbox (16 Workspaces), a full disk (`detail {needed, free}`), a bounded engine limit; the Store's own refusal of that name when the OS refused to start a watcher or copy thread (an audit, a structural check, a snapshot, the SQLite compaction's stop watcher `layerfs-compact-stop-watch` in [`compact/build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs)), which the call that meets it raises under its own code | [`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs), [`backend/sqlite/move_phases.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs), [`postgresql/diagnostic/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/run.rs), [`sqlite/diagnostic/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/run.rs), [`sqlite/diagnostic/structure.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/diagnostic/structure.rs), [`sqlite/lifecycle/snapshot.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/snapshot.rs) |
| `TooLarge` | a worker frame or daemon control record would be too large; nothing was sent. Also the daemon's `workspace.changes` refusal when one overlay row's entries do not fit an answer record: the request was read and changed nothing | [`guest/frame.rs`](../../../../control/crates/layerfs-machine/src/route/guest/frame.rs), [`daemon/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/call.rs), [`list_changed.rs`](../../../../engine/crates/layerfs-daemon/src/operator/list_changed.rs) |
| `Unsupported` | not possible on this host (for example, a namespaces Sandbox without cgroup v2), not built (`detail.missing` names tools), or new work on a removed platform | [`bundle.rs`](../../../../control/crates/layerfs-machine/src/setup/bundle.rs), [`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| `OldStore` | the Store is of an older schema version this release does not open (#776): a SQLite Store of schema version 2 to 4, a PostgreSQL Store of schema version 2 to 7. Its message is the version refusal itself. PostgreSQL 6 and 7: "… upgrade it in place with `layerfs store upgrade <store>`", which is also the `fix` (#804). SQLite 2 to 4 and PostgreSQL 3 to 5, which only builds before LayerFS 2.0.0 wrote: "… keep it, unmount its Workspaces and run `layerfs store upgrade <store>` on it once with …", an earlier release that upgrades it (a PostgreSQL Store that is not in the home is connected with that release first), with no `fix`: such a Store is to be kept (#1706). PostgreSQL 2, which no release converts: `layerfs store disconnect <store>`, which keeps the data. Folded into `Unsupported`: this build cannot open it, and nothing was opened or changed. A project of such a Store is `blocked` by it with the reason `outdated`; `sandbox.remove` of a Sandbox whose Store it is answers it with the fix `layerfs sandbox remove <sandbox> --force`, except on a machine with a worker, whose close goes on without the Store (each mount intent it cannot end there is named in its `left`); `workspace.unmount` goes on without it everywhere (it asks only the Workspace's daemon, and one whose daemon is gone is forgotten from its records) | [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) `OpenRefusal::Outdated`, [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`state.rs`](../../../../control/crates/layerfs-store/src/admin/status/state.rs) `OLD_STORE`, `outdated_fix` |
| `Unavailable`, `Denied` | a server, bucket, worker or host cannot be reached, or refused the login or secret; the Node binding with no thread for the call (refused before anything ran, no call-log line); the OS refused a thread before the step it guards ran (a daemon connection's fence, a capacity read's bound, an exec's report, a Docker reader, a verify's cancel watcher, a worker compaction's or Store upgrade's cancel sender `layerfs-worker-cancel`, admitted before the compaction or upgrade request is sent (none is), a Store open's reaper, a backup's transfer [`create` holds its lease, checks the bucket, and stages or fetches the snapshot first], or a progress-phase thread [`layerfs-phase` in `store.compact`, `store.upgrade`, `project.init` `install`, `backup.create` `snapshot`, `store.move` worker steps or local `install`/`retire`, and `export`/`unpack` in `machine.load_image` or `sandbox.create --image`]): nothing of that guarded step was sent or run | [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs), [`serve.rs`](../../../../api/crates/layerfs-api/src/worker/serve.rs), [`call.rs`](../../../../api/crates/layerfs-node/src/call.rs), [`channel/fence.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/fence.rs), [`capacity.rs`](../../../../control/crates/layerfs-sandbox/src/status/capacity.rs), [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs), [`docker.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/docker.rs), [`connection.rs`](../../../../api/crates/layerfs-api/src/worker/connection.rs), [`open/close.rs`](../../../../control/crates/layerfs-store/src/admin/open/close.rs), [`jobs/create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`jobs/progress.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/progress.rs), [`upgrade.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs), [`events.rs`](../../../../control/crates/layerfs-home/src/reply/events.rs) |
| `StaleSandbox`, `NoStore`, `Unauthorized`, `UnknownMethod` | a saved daemon not ready; a Store file missing where it should be; a Sandbox record not owned by this user or not private; an operation no one serves | [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs), [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`discovery.rs`](../../../../control/crates/layerfs-sandbox/src/record/discovery.rs) |
| `Failed` | tried and did not happen, or no code of its own (`outcome::failed`); whatever exists is kept. A `workspace.commit` whose mount has lost its label in the Store answers it with `conflict: holder label is gone`: no head moves, and each later Commit of that mount with something to publish is refused too. Its files stay readable, but an unmount discards what is not committed: copy those files out first, then mount the Branch again. A Store upgrade's cancel watcher thread the OS refused to start answers `Failed` in this process, naming it (SQLite changes nothing; PostgreSQL sends no conversion after its check query), and so does the SQLite engine's own watcher inside a worker (the engine maps it to `Failed`, nothing changed; layerfs-project#213) | [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs) |
| `Stopped` | The dispatcher honored a stop request [before the family handler](#refusal-order) or the handler stopped at a checkpoint. The long form reports `detail.phase`, `detail.committed` and `detail.where`. See [stop requests](#stop-requests) for the effects that can already have happened | [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs) `stopped`, [`context.rs`](../../../../api/crates/layerfs-api/src/dispatch/context.rs) |
| `Unknown` | the outcome is not known; a GC call names its durable operation (`detail {entity, phase, op}`, with `phase`/`op` null when none is known) | [Uncertain outcomes](#uncertain-outcomes) |

A daemon refusal of a Workspace call carries the daemon's `ControlCode` as
its code (`Busy`, `HeadMoved`, `Missing`, `Capacity`, `Invalid`, `Failed`,
`Unknown`) with `detail.phase`
([`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) `refusal`).

A [private construction index](../../engine/store/README.md#merge-records)
that cannot fit its next change returns `Capacity`. The error identifies the
byte allowance. The failed attempt publishes no root. This applies to a
Branch merge, publication timestamps and a Commit that has to merge after
a head movement. A missing temporary directory no longer determines the
capacity of a merge
([`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs)
`merge_failure`, `spill_refusal`).

### Refusal order

Refusals that come before any effect, in the order a call meets them
([`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs)):

| Step | Refusal | Source |
| --- | --- | --- |
| 1. text front ends parse arguments and scope | `InvalidInput` (bad JSON) | [`run/call_json.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call_json.rs) |
| 2. find `family.call` | `InvalidInput` "no call named …" | [`dispatch/table.rs`](../../../../api/crates/layerfs-api/src/dispatch/table.rs) `find` |
| 3. check global options, caller and arguments | `InvalidInput` for an invalid option, a missing or invalid caller, unnamed fields, an unknown argument, a function crossing in, a missing positional, a wrong kind or a bad size | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `scoped`, [`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs) |
| 4. apply folder scope | `InvalidInput` `out of scope: history`, `path`, `branch`, `force`, `project` or the call's name | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) `apply` |
| 5. find the home in the root | `InvalidInput`: the root not absolute, or neither `LAYERFS_ROOT` nor `HOME` set | [`disk/root.rs`](../../../../control/crates/layerfs-home/src/disk/root.rs) `home` |
| 6. platform policy | `Unsupported`: new work on a removed platform's machine | [`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| 7. open the home | the home's refusal: a folder that is not a LayerFS 2.0 home (a `layerfs.json` of another layout, or anything but `layerfs.lock`, the integration folders and `.DS_Store` with no `layerfs.json`) `Unsupported` with the fix `mv <home> <home>.old && layerfs home init`; a home whose data is there but whose `layerfs.json` is missing `Unsupported` with the fix `layerfs home init --adopt`; a machine's worker root (its data disk's content) `Unsupported` with the fix `unset LAYERFS_ROOT`, never `mv`; a LayerFS root opened as a home `InvalidInput` with the fix `export LAYERFS_ROOT=<folder>`; an unreadable `layerfs.json` `Failed`; the home lock `Unavailable` | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `open`, `classify`, `worker_root_shape` |
| 8. scope owns the Workspace | `InvalidInput` `out of scope: sandbox` or `workspace`; on a worker machine the worker's own `out of scope: workspace`, before any effect (`in_scope` in [`route/machine/send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)) | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) `owns` |
| 9. check the stop flag | A pending request gives `Stopped` unless the call is in `STOPPABLE` or `CANCELLABLE`. Those calls handle the request themselves | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `scoped` |
| 10. family checks | `NoSuch*`, `NotFound`, `Busy`, `Unresolved`, `InUse`, worker `Unavailable` | family code |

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
 + line in log/uncertain.jsonl                   Workspace, or closes it (below);
     |                                           detail names it
     v  its process gone, later calls on the entity:
 "Unresolved"  --> show: project get
                   interrupted Init: a later write settles it against the Store
                   pending delete: resume with project delete
 (dead store & machine ops settle to last_op on next write)
```

| Code | Outcome | Source |
| --- | --- | --- |
| `Unknown` | may have happened. Every call is one attempt; nothing is resent. A GC call's detail names its entity and, when one is known, its durable op. Read state with `list`, `get` or `status` before acting again | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) `lost`, `answer`; [`service.rs`](../../../../engine/crates/layerfs-store-service/src/service.rs) `retain`; [`bucket/record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) |
| `Unknown` after a panic | may have happened: a call panicked and a guard caught it before it reached a front end's boundary (layerfs-project#210), so the process goes on and other calls settle; the panic's own message is on the process's stderr and no detail is added. The dispatcher's guard covers the call's own code (its checks, scope, family function, answer shaping, and a front end's event callback): the call is logged as refused like any other. The JSON entry a front end crosses (`call_json`, `call_json_with_stop`, `call_json_cancellable`) has a second guard around the whole exchange, for a panic outside that code, before the call ran (the family's list, the start of its log line) or after it (the log line's write, the printing of the answer): it answers the same `{"refused": …}` in the form the call asked and writes no line of its own | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `call_from`; [`run/call_json.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call_json.rs) `call_json_with_stop`, `unknown_panic_json` |
| `Unresolved` | an earlier `Unknown` on this entity stands; this call did nothing | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) `blocks` |
| daemon `Unknown` | a Workspace operation's outcome is uncertain at the daemon | [`request.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/request.rs) `ControlCode::Unknown` |
| `attempted: true` (`Failed`, or `Unavailable` with `outcome: "unknown"`) after a daemon exchange or a runtime stop, delete or reopen | uncertain, though the code is not `Unknown`: the request was sent and no answer settled it. The message says so in words ("the request was sent; its outcome is not known"; a failed connection fence is named too), and `attempted: true` is flat beside `error` in both forms and in the long form's `detail` | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) `failure`, `mount_failure`, `wire`, `uncertain` |
| `Busy` | known: nothing was attempted, including a `Busy` Store open (the open changed nothing). A refused file change may have reserved inode serials, but published nothing and is safe to retry | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs), [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs) |
| `Unavailable`, `Denied`, `TooLarge` from a worker | known: the request was not sent | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) (`Unreached`) |

A file call that committed, a merge, `branch.publish` and `project.init`
answer the change they published. A definite refusal of what
they still clean up afterwards, their own `gc_intent` row and a file call's
private Workspace, never replaces that answer (#1415). Nor does a failed read
of the publications a forced `branch.publish` replaced: the Store's answer then
lists none of them and says that there are more. A merge,
`branch.publish` or `project.init` whose release has an
unknown outcome is `Unknown`, naming its operation
([`gc_admission.rs`](../../../../engine/crates/layerfs-store-service/src/history/gc_admission.rs)
`release_landed`). PostgreSQL still deletes the row of a merge or publish
if the lost backend is proven gone. On SQLite
a Busy release leaves its label for the next admission on the same
handle. A changed or uncertain label remains protected. Other handles still
need evidence of death or explicit repair. A surviving label refuses
the removals it covers. `project.delete` still answers the refusal of its
release after the project is deleted.

`branch.remove` checks for conflicts and writes its marker in one transaction.
It registers no row to release. A lost commit reply gives `Unknown` naming
the Branch with null `phase` and `op`. Check `branch.list` before acting again.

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
A file write whose serial reservation, Save or merge meets a busy Store is
`Busy`: nothing was changed, and its private Workspace is closed. A file call
known to have published nothing closes it and is not `Unknown`: a failure whose own
outcome is unknown (a lost connection) is `Failed`, and a full overlay disk is
`Capacity`. `Unknown` is left to a Commit whose publication is uncertain, one
that failed after it published (`published: true`), a lost answer and a panic.
The first keeps its private Workspace, unless PostgreSQL lost the reply, the
backend is proven gone and the mount intent was released; that one and the
second close it.
`branch.merge` (with `units` too) and `branch.publish` follow the same rule.
Each looks up its sides, saves a tree and then moves one head with one history
write. When the Store refuses a step before that write, no head moved, and the
refusal has the Store's own cause: `Busy` for a busy Store, `Capacity` for a
full one, `Failed` for any other, a lookup or an object write whose reply was
lost included.
The same call may be repeated. `Unknown` is left to a lost reply of the
history write itself, a lost registration or release of the call's
`gc_intent` row, a lost answer and a panic
([`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs)
`storage_failure`, `port_failure`, `before`;
[`history/merge_units.rs`](../../../../engine/crates/layerfs-store-service/src/history/merge_units.rs)
`step_failure`).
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
worker's event as it came. Events are sent on
the call's own thread, before it returns. For a local
`PhaseUpdate::Phase`, the worker waits until the caller has run any phase
entry callback and delivered progress, so a stop requested there is visible
before work resumes. The caller suppresses repeated byte counts within the
same phase. Relayed events pass through unchanged and update heartbeat
tracking without running the local phase entry callback.

Calls that report progress declare the shared `PROGRESS` option
(`on_progress`, CLI `--progress`). The CLI's `help --json` and Node's
`table` show these calls as
`progress: true` and list their ordered `phases: [{ name, commit, bytes }]`
under `form` (`commit` marks the atomic commit point; `bytes` marks phases
whose `done` and `total` count bytes).
A function never crosses into the library:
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
| `project.export` | `done` counts bytes written. For a whole tree, `total` starts at the pinned node's logical size (one record read, hard links counted per path as in `project.stats`). A worker sends the estimate in its `prepare` event. A known total is at least `done`. At `finalize` it equals the bytes written, which can be below the estimate when paths are hidden. | [`project/export/writer.rs`](../../../../control/crates/layerfs-store/src/data/project/export/writer.rs) `phase_event` |
| `store.compact` | bytes during SQLite `build`, else null (periodic `alive_ms` heartbeats when a phase runs > 3 s) | [`compact.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs), [`build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs) |
| `store.upgrade` | null (`alive_ms` heartbeats every 3 s while a phase runs) | [`upgrade.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs) |
| `machine.start`, `machine.stop`, `machine.create`, `machine.remove`, `machine.load_image`, `sandbox.create`, `sandbox.remove` | the call's phases: `done` those finished, `total` how many there are (`boot` in `machine.create`/`machine.start`, `stop` in `machine.stop` and `sandbox.remove`, `delete` in `machine.remove`, `start` in `sandbox.create`, and `unpack` in `machine.load_image` are marked `commit` and emit `alive_ms` heartbeats while blocking, along with `bundle`/`check`/`export` while waiting on a provider or exporting; a copied image's `send` counts bytes and checks cooperative stop) | [`src/lifecycle/progress.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/progress.rs) `Phases` |
| `home.doctor`, `project.doctor`, `sandbox.doctor`, `machine.doctor`, `store.doctor`, `workspace.doctor` | `done` counts finished checks, `total` counts nodes listed so far and `node` identifies the completed check | [`doctor/walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs) `Progress::send` |
| `project.verify`, `store.verify` | `physical`, `structural`, `content`; `done` and `total` count work in the phase when known. Before whole-Store inventory completes, `content` events carry `total: null` without throughput fields; once inventory completes, `ContentProgress` events set `total` to the object count and include `packs`, `packs_total`, `bytes`, `bytes_total`, plus `packs_per_sec` and `bytes_per_sec` once elapsed time since the first `ContentProgress` event exceeds 0 ms | [`layers.rs`](../../../../control/crates/layerfs-store/src/admin/verify/layers.rs) |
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
| Node | `on_progress(event.progress)` receives only the payload. The package invokes each handler in order before settling the call's promise | A synchronous throw produces `LayerFSHandlerWarning` and delivery continues. The package does not await promises returned by handlers, so Node's unhandled-rejection rule applies | [`index.js`](../../../../api/node/src/index.js), [`native.js`](../../../../api/node/src/native.js) |
| CLI | with `--progress`: a status line on a terminal stderr (`phase: send  120 MiB/512 MiB  23%  (40 MiB/s, ~10s left)`: a byte phase with a known `total` above 0 adds the share done, `floor(100 × done / total)` capped at 100, and once the rate is measured over at least 1 s of the current phase (the rate restarts at each phase change, `output::PhaseClock`) the time left as `~Ns`, `~Nm` or `~NhMm`; a counted phase or an unknown total shows `done/total` alone, [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) `progress_line`), else (or with `LAYERFS_PROGRESS_JSON` set) the event itself as one JSON line on stderr (`{"phase","done","total",…}`, without the `progress` wrapper); written before the result | a write that fails is ignored; the exit code is the outcome's | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) |

Progress delivery requires a handler (SDK) or `--progress` (CLI). Both ignore
events without a `progress` key. `project.export` coalesces `export` updates
at 200 ms intervals ([`writer.rs`](../../../../control/crates/layerfs-store/src/data/project/export/writer.rs)
`PROGRESS_INTERVAL`). Backups send at most one byte update per 250 ms
([`bucket/progress.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/progress.rs)
`INTERVAL`). Other calls report phases, chunks or completed checks.

The [Node addon](../../../../api/crates/layerfs-node/src/call.rs) queues events
and answers together and wakes JavaScript with `NonBlocking`. A slow
synchronous handler can delay delivery of other calls' messages in the
[same queue](../front-ends/bindings.md#layerfs-node) while native work
continues. The CLI writes progress synchronously, so a full stderr pipe
can block the call.

### Stop requests

Node accepts an [`AbortSignal` per call](../front-ends/bindings.md#cancellation).
The result depends on when the call observes the request. A progress
handler can receive an event after native work has passed that phase.
Await the answer to tell whether the call stopped or completed.

On Unix the [CLI](../../../../api/crates/layerfs-cli/src/run.rs) installs its
[signal handler](../../../../api/crates/layerfs-cli/src/signals.rs) for two
groups of calls listed in the [dispatcher](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs).

| Group | Calls | How the call handles a request |
| --- | --- | --- |
| [`STOPPABLE`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) | `store.move`, `store.compact`, `store.upgrade`, `backup.create`, `backup.restore`, `project.init`, `project.export` | Checks at specific phases and during interruptible lock waits. A successful stop gives `Stopped` |
| [`CANCELLABLE`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) | All seven doctors, `store.verify`, `project.verify`, `backup.test_write` | The checks can return partial reports. The bucket write test reserves time to clean up an attempted PUT. See [cancellation outcomes](../front-ends/bindings.md#cancellation) |

The first `SIGINT` or `SIGTERM` requests a stop. A `Stopped` refusal gives exit 130.
A second signal before the CLI has written the full answer ends the process
with exit 3 and an unknown outcome, including during `layerfs_api::close`
or a blocked write. Once the answer is written, another signal leaves the
exit code and output unchanged (owner decision I2).

#### Reading a Stopped refusal

Before the handler runs, `phase` and `where` are null and `committed` is
false. During a call, inspect all three fields before deciding what to do
next. A stop can come after the call has installed or recorded its result.

| Call | Stop boundary and meaning of `where` |
| --- | --- |
| [`store.move`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs) | Before `record`, `where` names the source. During `retire` it names the destination. Once the move [sends the source deletion](../../../../control/crates/layerfs-store/src/backend/sqlite/family.rs), it runs to its answer |
| [`backup.create`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`backup.restore`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) | The Store record lock wait after upload or install can stop with `committed: true`. For SQLite, `where` names the Store machine or the target host for an in-process call |
| [`store.compact`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs), [`store.upgrade`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs), [`project.init`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs), [`project.export`](../../../../control/crates/layerfs-store/src/data/project/export/run.rs) | Checkpoints precede COMMIT or install. For SQLite, `where` names the Store machine or target host when applicable. It is null for `project.export`, PostgreSQL Stores and calls without a Store machine |
| Machine and Sandbox calls | With a per-call stop flag, [phase checks](../../../../control/crates/layerfs-machine/src/lifecycle/progress.rs) can stop before `boot` in `machine.create` or `machine.start`, `stop` in `machine.stop` or `sandbox.remove`, `delete` in `machine.remove`, or `start` in `sandbox.create`. A copy in `machine.load_image` or `sandbox.create --image` can stop during `send` or before `unpack`. Here `where` names the target machine |

A separate failure after a stop request keeps its own code, including
I/O or capacity failures during compaction and failed hash, open or
binding checks during backup load. An interrupted SQLite statement counts
as a stop. Settling a stop uses the ordinary bounded Store lock wait.

For [`store.upgrade`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs),
a worker's `store.cancel` or a PostgreSQL cancel request targets the same
run. If the OS cannot start the cancel watcher, the call reports `Failed`
locally or `Unavailable` over a worker. [SQLite](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/upgrade/run.rs)
changes nothing, [PostgreSQL](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/upgrade/run.rs)
sends no conversion after its check query and a worker upgrade sends no
upgrade request (layerfs-project#213).

### What completion means

An event is never proof that anything finished; the only completion is the
call's result. Phase events mark entry: `record` is sent before the record
is written, and `send` reaches `done == total` before the call verifies,
installs and records, each of which can fail or be uncertain. A refusal after
any number of events is still a refusal. An observer that stopped listening
has learned nothing about whether the call ended; read state before acting
again.

## workspace.exec output

Output is answered after the root command ends (with open descendant streams
drained for at most 200 ms), in the answer only: `workspace.exec` sends no
output events, and nothing but the answer crosses from the side that ran the
command (#1274). A caller that wants other work done meanwhile awaits the call
later; a caller that wants more of a long stream reads its file with
`sandbox files`, by offset and length.

```text
 command --> stdout, stderr  (output.rs, each kept in memory up to 1 MiB)
                  |
       stream <= 1 MiB (INLINE)            stream > 1 MiB
       answered whole                      written, kept bytes first, to
                                           <run folder>/exec/<workspace id>/
                                           <exec id>.stdout | .stderr;
                                           answered: its last 1 MiB and
                                           stdout_file | stderr_file
                                           (sandbox files reads it)
```

| Rule | Source |
| --- | --- |
| Each stream is kept in memory up to 1 MiB (`INLINE`); a stream that fits is answered whole | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) |
| A longer stream is written to a file beside the Sandbox's daemon log, `<run folder>/exec/<workspace id>/<exec id>.stdout` (or `.stderr`); the answer carries its last 1 MiB in `stdout`/`stderr` and the file in `stdout_file`/`stderr_file`. `sandbox files` reads the file and the Workspace's unmount deletes it | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) `answer` |
| `stdout_bytes` and `stderr_bytes` (long form) give each stream's full size | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) `fields` |
| No output event is sent: not while the command runs, not after it. A spilled stream's file stays until the unmount | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs), [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) |
| No total is capped (a spilled stream is bounded by free space); the Sandbox backend reads the command's output only as fast as this side takes it; there is no timeout while the root runs. After the root exits, stdout and stderr are drained for at most 200 ms (`POST_EXIT_DRAIN`): if a descendant still holds either stream open at that limit, the pipes are closed, `output_held: true` is answered, and later output is not returned | [`streams.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/streams.rs), [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) |
| A stream is text when valid UTF-8, else bytes (`{ base64 }`, Node `Buffer`); a spilled stream's tail starts after any UTF-8 character it would cut | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) |
| A spill failure makes the call `Failed` after the command ran, with no exit code in the error | [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs) |

`layerfs workspace exec` exits with the command's own code (0 when it has
none, 1 for a code outside 0 to 255); its text form writes the command's
stdout and stderr to this process's own, then on stderr what else the answer
says (a spilled stream's file), and `--json` prints the result JSON. There is
no `--stream` (#1274). A refusal
exits 125, a usage error 2 ([`parse.rs`](../../../../api/crates/layerfs-cli/src/parse.rs),
[`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs)). A lost reply is
`Unknown` with `exec` beside it and `fix: layerfs workspace cancel
<workspace> --exec <id>`.

## Related

- [Calls](README.md): dispatch, argument kinds and the `PROGRESS` set.
- [SDK](../sdk/README.md): each call's own errors.
- [Front ends](../front-ends/README.md), [bindings](../front-ends/bindings.md): how each shows a refusal and events.
- [Control](../../control/README.md): routing, workers and the daemon channel.
