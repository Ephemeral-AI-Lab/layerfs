# branch family

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The `branch` calls: list and read a project's Branches, fork one, merge one into another, publish one to `main` and remove one, within the [SDK](README.md). A Branch's Commits are read by the [commit family](commit.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/branch`](../../../../api/crates/layerfs-api/src/families/branch) (one file per call), [`layerfs-store/src/data/branch.rs`](../../../../control/crates/layerfs-store/src/data/branch.rs), [`src/admin/route/methods.rs`](../../../../control/crates/layerfs-store/src/admin/route/methods.rs), [`layerfs-store-service/src/families/branch`](../../../../engine/crates/layerfs-store-service/src/families/branch), [`history/branch.rs`](../../../../engine/crates/layerfs-store-service/src/history/branch.rs), [`history/merge_units.rs`](../../../../engine/crates/layerfs-store-service/src/history/merge_units.rs) |
| Runs by default | where the Store's calls run: the caller's process for a PostgreSQL Store and for a sqlite Store on a locally executing machine (the host machine, except on Windows); else the Store machine's worker (`store.call`). No daemon serves a Store call |
| Design | [Store calls](../../engine/store-calls/README.md), [History](../../core/history/README.md), [merge flow](../../flows/merge.md) |

## Calls

```text
                 main (the project's line of publications)
                   |
   list / get      | fork <project> agent            fork <project> review agent --at C
                   v                                          |
                 agent ---- file.* writes,                    v
                   |        workspace.commit --------->  review
                   +------ merge <project> review agent ------+   (agent into review)
                   +------ merge <project> agent main --into joined
                   main <------- publish <project> agent
                   (next publication; --expected guards main's head)
```

| Call | Store operation (`StoreOp`) | Kind | MCP |
| --- | --- | --- | --- |
| [`branch.list`](#branchlist) | `Branches` (one page by name) | read | `admin` |
| [`branch.get`](#branchget) | `ListBranches` with the name | read | `admin` |
| [`branch.fork`](#branchfork) | `Fork` | write | `work` |
| [`branch.merge`](#branchmerge) | `Merge` | write | `admin` |
| [`branch.publish`](#branchpublish) | `Publish` | write | `admin` |
| [`branch.remove`](#branchremove) | `BranchRemove` | write | `admin` |

Each call file builds a typed request and calls one function of
[`layerfs_store::calls::branch`](../../../../control/crates/layerfs-store/src/data/branch.rs).
That function sends one `StoreOp` with `on_project`
([`route/methods.rs`](../../../../control/crates/layerfs-store/src/admin/route/methods.rs)),
which renames the table's snake_case arguments to the engine's and runs the
engine method on the project's Store, here or in its worker, and then maps
the engine's answer to the call's full map: the keys of its long form, which
the dispatcher cuts to the short form unless `detail` is asked. A refusal
goes through `next_fields`, which puts the fields the next call needs flat
beside it: the head a write found, as `commit`; how many Commits a prefix
matches, as `matches`; a merge's conflicting paths, as `conflicts`.

`main` is the project's line of publications. Where a call takes a Commit
(`--at`, `--expected`), it is a full id (66 hex characters) or a prefix of 8
or more characters, resolved by the Store in one call: a prefix more than one
Commit starts with is refused `InvalidInput` with `matches` (a count), one no
Commit starts with is `NotFound`. Where a call takes `from`, a Branch of that
name comes first, then a Commit. Every id in an answer is the full id.

Reads use the Store's read-only session and never take the publication lane;
a write does its heavy work first and holds the lane only for its final
publish step. Under a folder scope a Branch name is `<namespace>.<name>` and
`list` and `get` answer the name within the namespace
([`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs));
`branch.remove` is outside the scope's allow list and is refused.

### branch.list

A project's Branches, main included, in name order.

```text
CLI     layerfs branch list <project> [--prefix P] [--exclude-prefix P] [--limit 100] [--cursor C]
Node    await layerfs.branch.list(project, { prefix, exclude_prefix, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `prefix` option | text | only Branches whose name starts with this text |
| `exclude_prefix` option | text | leave out Branches whose name starts with this text, such as dsh. |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the filters only |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor` |
| `items[]` short | `branch`, `commit` |
| `items[]` long | `branch, commit, forked_from, id, base, root` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `admin` |

`main` is a row; its `commit` is `main`'s head. Its `id` (long form) is the
Branch the project records for its main line, the Branch a mount on `main` is
scoped to; it is null only when the project records no such Branch. Any other
row's `commit` is
the Branch's head, or the Commit it was forked at while it has none of its
own; `forked_from` (long form) is the Commit it was forked at. A Branch
record has no time, so there is no `created_at`. `--prefix` keeps only the
names that start with it and `--exclude-prefix` leaves those out (such as
`dsh.`); the Store's name index skips what is left out instead of walking
it. The `next_cursor` carries the filters and the last name listed, and pins
no Commit, so a later page lists the Branches there are then; a cursor given
with other filters, or to another call, is refused `InvalidInput`. A scoped
list reads the namespace's names only and answers them without the
namespace.

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs branch list shop/api
{"items":[{"branch":"agent","commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"},{"branch":"main","commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"}]}
```

### branch.get

One Branch and its head Commit.

```text
CLI     layerfs branch get <project> <branch>
Node    await layerfs.branch.get(project, branch)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |

| Answer | Keys |
| --- | --- |
| short | `commit` |
| long | `commit, forked_from, branch, id, base, root` |
| call | writes one call-log line; MCP `admin` |

One `branch.list` row, read through the Store's name index. `commit` is the
head to pass as `--expected` to a later write. A name no Branch has is
`NotFound`. It is the read to make after a fork, merge or publish whose
answer was lost.

### branch.fork

A new Branch from another Branch's head, or from a Commit.

```text
CLI     layerfs branch fork <project> <name> [from] [--at C]
Node    await layerfs.branch.fork(project, name, from?, { at })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `name` | name | the new Branch |
| `from` | name | the Branch forked from; optional, default `main` |
| `at` option | name | fork at this Commit instead of the head of `from`: a full id, or a prefix of 8 or more characters |

| Answer | Keys |
| --- | --- |
| short | `commit` |
| long | `commit, outcome, branch, base, root` |
| call | writes one call-log line; MCP `work` |

Forks from the head of `from` (`main` when it is left off), or with `--at`
from one Commit of `from`'s history. The new Branch records no file: it is
one short write through the Store's single writer and reads no tree.
`commit` is the Commit the new Branch stands on.

| Refusal | When | Next |
| --- | --- | --- |
| `Conflict` | `from`'s head or the project epoch changed during ancestry verification; no Branch was created | check the source before forking again |
| `Exists` | the name is taken (raised `NameTaken`), a removed Branch's name included until compaction | `fix`: the same fork with `<name>-2` |
| `InvalidInput` | `name` is `main` (raised `ReservedName`); a prefix that more than one Commit starts with (`matches`) | |
| `NotFound` | `from` names no Branch or Commit; `--at` is not in `from`'s history | |
| `Unknown` | the reply was lost | `branch get <project> <name>` says whether it was made; a second fork is `Exists` |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs branch fork shop/api agent main
{"commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"}
```

### branch.merge

Merge one Branch into another, or into a new Branch.

```text
CLI     layerfs branch merge <project> <branch> <from> [--into NEW] [--units JSON] [--expected C] [-m msg]
Node    await layerfs.branch.merge(project, branch, from, { into, units, expected, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | the Branch merged into; its `/.lww` rules apply |
| `from` | name | the Branch merged from |
| `into` option | name | write the result to a new Branch of this name and leave `branch` as it is |
| `units` option | json | merge units: a list of patterns or {name, patterns}; a unit both sides changed is taken whole from the side with the later write |
| `expected` option | name | refuse `Conflict` unless `branch`'s head is this Commit |
| `message` option | text | the merge Commit's message; `-m` in the shell; `Merge <branch> and <from>` when left off |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `fast_forward`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, fast_forward, overwritten, overwritten_count, outcome, branch, parent, second_parent, merge_base, root, units, units_count` |
| call | writes one call-log line; MCP `admin` |

Merges `from` into `branch`. An advance to a descendant reuses its node
(`fast_forward`) when the destination gains no new or changed file contents.
That preserves the incoming node's metadata, including any explicit mtime
changes. If `branch` already holds `from`, merging in place answers `unchanged`.
A divergent merge or an advance that brings in file contents writes one
merge Commit, with `branch`'s head as `parent` when it is a Commit and
`from`'s head as `second_parent`. In a merge Commit, new and content-changed
source files take the merge time. In a divergent merge using `/.lww`, changed
files matching the destination's rules at every name are derived output.
They keep their incoming time if it precedes the merge clock and otherwise
are set just before it. A retained local source can also be stamped when
the merge brings content into a tree with derived output
([merge times](../../core/compare-and-merge/merge.md#branch-merge-timestamps)).
Other unchanged files and folders with unchanged listings keep the
destination's time.
The merge time is the merge's own wall clock (later when a changed file
already holds a later time), so a source the merge changed looks newer than
output built before it. Two merges of the same sides therefore give the
same files but not the same `root`: they differ in those files' times
alone, and `commit diff` between the two results lists each such path as
`mtime` (no content, mode, kind or inode change), never as `modified`
(Quarry v3). `--into NEW`
writes the result to a new Branch and changes neither side. `main` takes
changes through `publish`. Merging into it without `--into` is `InvalidInput`.

The merge uses `/.lww` and its included files as they were on `branch`
when the merge began. A unit can select new versions of those files for
the result. Those versions take effect on subsequent merges.
`overwritten` lists the paths a newer-write-wins rule took (the first 20,
then `overwritten_count`). `--units` groups paths into units; a unit both
sides changed comes whole from the side with the later write, and
overlapping units belong to the first listed, and a `workspace commit` that
took in the other Commits counts as a write of what it took in
([merge times](../../core/compare-and-merge/merge.md#workspace-commit-merge-times))
([`history/merge_units.rs`](../../../../engine/crates/layerfs-store-service/src/history/merge_units.rs)).
The long form's `units` reports each unit's decision (the first 20, then
`units_count`). All merge work happens before the publication lane; only
the final publish holds it.

| Refusal | When | Next |
| --- | --- | --- |
| `Conflict` | conflicting paths: nothing is changed, and `conflicts` lists them (a `/.lww` rule holding a `#` after whitespace, whose note is then part of its pattern, is named in the message and in `lwwComments`); or `branch`'s head is not `--expected`, with `commit` naming the head | merge again from the head |
| `Exists` | the `--into` name is taken | `fix`: the same merge with `--into <into>-2` |
| `InvalidInput` | merging into `main` without `--into`; the sides share no history (raised `NoMergeBase`); a bad `--units`; an ambiguous prefix (`matches`) | |
| `NotFound` | `branch` or `from` is missing | |
| `Busy`, `Capacity` | the Store was busy or full before the head moved: nothing is changed | merge again |
| `Failed` | a Store without merge scratch, or another failure before the head moved, a lost reply to a write of the merged tree included: nothing is changed | |
| `Unknown` | the reply to the write that moves the head was lost, or to one of the two writes around it that register and release the call's own `gc_intent` row | `branch get` says whether it moved |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs branch merge shop/api agent main --into merged
{"commit":"12d12fbd01e3990284c374af5ed021fa2551db346d2a178cf4f1228794fc6f7f80","fast_forward":true}
```

### branch.publish

A Branch's head or Commit as main's next head, refusing a stale base.

```text
CLI     layerfs branch publish <project> <branch> [--at C] [--expected C] [--force]
Node    await layerfs.branch.publish(project, branch, { at, expected, force })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch other than `main` |
| `at` option | name | publish this Commit instead of the Branch's head: a full id, or a prefix of 8 or more characters |
| `expected` option | name | refuse `Conflict` unless main's head is this Commit |
| `force` option | bool | publish over what main gained since the Branch forked |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `previous` |
| long | `commit, unchanged, previous, outcome, branch, source_commit, base, root, size` |
| call | writes one call-log line; MCP `admin` |

Publishes the Branch's head, or with `--at` one Commit of its history, as
`main`'s next head. `commit` is `main`'s new head. A Commit `main` already
holds, or whose tree equals `main`'s head, answers `unchanged` with
`main`'s head. `previous` is `main`'s head before, when it was not the
Branch's base. The new Layer prepares mtimes relative to the
previous `main`: new or content-changed files get the publication clock,
and unchanged inodes retain the destination's time: a file with the same
bytes and a folder with the same listing keep it even when the Branch
saved a new time for them (a `touch`), so a Branch whose only changes are
times publishes as `unchanged`. A byte-identical replacement at the same
path also keeps that time when its new inode has one link, and so does a
folder replaced by one with the same listing. The Layer's `root`
is its own immutable tree. `source_commit` still identifies the original
Branch Commit, including when that Commit came from a Git checkout in a
Workspace. Historical pins read the metadata recorded by their own roots
([`history/branch.rs`](../../../../engine/crates/layerfs-store-service/src/history/branch.rs)).
A Layer records no message or caller of its own: `commit list <project>
main` and `commit get` answer the published Commit's `message`
([`history/listing.rs`](../../../../engine/crates/layerfs-store-service/src/history/listing.rs)),
so give the message to the Commit published (`file write -m`, `workspace
commit -m`, `branch merge -m`). A Commit's message is part of its identity
and a Commit whose tree equals its parent's is `unchanged`, so a head's
message is not changed after the fact; there is no `publish -m`.

Without `--force` the publish is refused `Conflict` when `main` gained a
publication since the Branch forked, so no work on `main` is dropped: merge
`main` into the Branch and publish again. It goes ahead when `main` is still
at the Branch's fork point, or when `main`'s head is this Branch's own
earlier publication and the Commit contains it (publishing again at
milestones); a Branch made by merging `main` in has `main`'s head as its
base and publishes as a fast-forward. `--force` publishes over what `main`
gained; the publications it replaced are the rows `commit list <project>
main` shows between the new head and `base`. `--expected C` refuses
`Conflict` unless `main`'s head is `C`. The add is one compare-and-set on
`main`'s head inside the lane, never retried.

| Refusal | When | Next |
| --- | --- | --- |
| `Conflict` | `main` gained a publication since the fork (without `--force`), or `main`'s head is not `--expected`; `commit` names `main`'s head | merge `main` in and publish again, or `--force` |
| `NotFound` | the Branch is missing or is `main`; it has no Commit; `--at` is not in its history (raised `NoCommit`, `NotInHistory`) | |
| `InvalidInput` | an ambiguous prefix (`matches`) | |
| `Busy`, `Capacity`, `Failed` | the Store refused a step before `main` moved: nothing is changed | publish again |
| `Unknown` | the reply to the write that moves `main` was lost, or to one of the two writes around it that register and release the call's own `gc_intent` row | publish the same Commit again: it answers `unchanged` if it landed |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs branch publish shop/api agent
{"commit":"32220c54f9cc0f24b9f32bbb17fd8a1748130284aa07cc1c39348ec5888118c916"}
$ layerfs branch publish shop/api agent --detail
{"commit":"32220c54f9cc0f24b9f32bbb17fd8a1748130284aa07cc1c39348ec5888118c916","unchanged":true,"previous":null,"outcome":"unchanged","branch":"agent","source_commit":null,"base":null,"root":null,"size":null}
```

### branch.remove

Remove one Branch; its name stays taken until compaction.

```text
CLI     layerfs branch remove <project> <branch>
Node    await layerfs.branch.remove(project, branch)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, branch, removed_at` |
| call | writes one call-log line; MCP `admin` |

Retires one Branch in its Store: a marker hides it from listings and name
resolution, fork, merge, publish and mount of it are refused, and its
Commits and objects stay until a later
[`store.compact`](store.md#storecompact). Its name stays taken until then.

The [marker transaction](../../../../engine/crates/layerfs-persistence/src/gc/admission/removal.rs)
checks holders and writes the marker without registering a separate operation.
A competing remove that enters after the first commits sees `NotFound`. A live
retirement row from an earlier version still gives `Busy` with its operation
details.

| Refusal | When | Source |
| --- | --- | --- |
| `InvalidInput` | the Branch is `main` (raised `ReservedName`) | [`families/branch/remove.rs`](../../../../engine/crates/layerfs-store-service/src/families/branch/remove.rs) |
| `NotFound` | the Branch is missing or already removed | same |
| `InUse` | a Workspace of the Branch is mounted, a file write runs on it (`workspace list` does not show one), or a mount hold was left behind (raised `MountsActive`); `fix` is the call again once running writes have ended, then the Workspaces to unmount, then `store repair-mount-holders` for a hold that stays while no other computer mounts the Branch | [`history/gc_admission.rs`](../../../../engine/crates/layerfs-store-service/src/history/gc_admission.rs) |
| `Busy`, `Unresolved` | another operation holds the Branch, or a gone owner left one uncertain | |
| `Unknown` | the marker commit reply was lost (Branch named, `phase` and `op` null), or a worker reply was lost. Check `branch.list` | [`branch_remove.rs`](../../../../engine/crates/layerfs-store-service/src/history/branch_remove.rs), [`unknown.rs`](../../../../control/crates/layerfs-store/src/data/unknown.rs) |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs branch remove shop/api merged
{"ok":true}
```

## Family errors

| Error | When | Source |
| --- | --- | --- |
| `InvalidInput` | a bad argument, a cursor of other filters or another call, an ambiguous Commit prefix (`matches`); out of scope | [`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs), [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) |
| `NotFound` | the project's Store, the project, a Branch or a Commit is missing (raised `NoSuchStore`, `NoSuchProject`, `NoSuchBranch`, `NoSuchCommit`) | [`resolve.rs`](../../../../control/crates/layerfs-store/src/admin/route/resolve.rs), [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) |
| `Busy` | a live move, remove or upgrade holds the Store (dead Store ops settle into `last_op` under the Store lock) | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) |
| `Unavailable` | the Store's worker is not recorded or does not answer; a PostgreSQL server is unreachable. Nothing starts a stopped machine: `fix: layerfs machine start <machine>` | [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs) |
| `Unsupported` | a sqlite Store reached from another kernel, or on a removed platform's machine | [`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| `Unknown` | a worker's answer was lost, or the Store reported an unknown outcome; after a fork, merge or publish, read `branch get` first | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) |

## Related

- [commit family](commit.md), [file family](file.md), [workspace family](workspace.md).
- [Store calls](../../engine/store-calls/README.md).
- [Merge flow](../../flows/merge.md), [compare and merge](../../core/compare-and-merge/README.md).
- [Errors and events](../calls/errors-and-events.md).
