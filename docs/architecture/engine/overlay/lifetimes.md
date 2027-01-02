# Lifetimes

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

When [Overlay](README.md) state can be released and how it is reclaimed: generations, reply tickets, orphans, queued maintenance and terminal file disposal.

| | |
| --- | --- |
| Source | [`crates/layerfs-overlay/src`](../../../../engine/crates/layerfs-overlay/src), [`layerfs-overlay/src/reclaim`](../../../../engine/crates/layerfs-overlay/src/reclaim), [`src/workspace/owner`](../../../../engine/crates/layerfs-store-service/src/workspace/owner) |

## Generations and frontier

```text
                      capture_ready?               install_ready?
 mutations ---> active g ---Capture---> captured g ---install---> retired
 (one ticket     |  needs: no capture,     |  Commit reads     (installed=g,
  each)          |  not consolidating,     |  sealed rows       RETIRE g
                 |  no pending tickets     |                    queued)
                 |                         +--definite failure--> FOLD g
                 v                                (consolidating=g)
             active g+1  <-- later mutations keep going here
```

| `WorkspaceState` field | Meaning | Source |
| --- | --- | --- |
| `active` | Generation new rows go to | [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| `captured`, `captured_revision` | The sealed generation and its frozen revision while a Commit holds it | same |
| `installed` | Floor: generations at or below it never enter the view | same |
| `revision` | Local publication count; each published job adds one | same |
| `base_root` | Committed root the Workspace shows | same |
| `dirty_inodes`, `dirty_directory_entries` | Changes since the last capture | same |
| `sealed_inodes`, `sealed_directory_entries` | The counts a capture took over, until its install or until a failed one has folded back. `uncommitted()` adds them to the dirty counts, for the status and the list of Workspaces | same |
| `base_readers` | Held `BaseSource` windows; `install` requires zero | [`workspace.rs`](../../../../engine/crates/layerfs-overlay/src/backing/workspace.rs), [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| `consolidating` | A failed capture being folded back into active | same |
| `closed` | Terminal close admitted | [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs) |

| Step | Call | Source |
| --- | --- | --- |
| Capture | `capture()`: active g becomes captured, active g+1; the dirty counts become the sealed ones; copies no rows | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Known success | `install(capture, root)`: `installed = g`, `base_root = root`, queue `RETIRE g` | same |
| Known success, merged root | The same `install(capture, root)`. The caller refuses the install while any active row overlaps what the merge changed, and holds mutations from that check to the install ([Commit](../commit/README.md#what-it-does)) | same |
| Definite failure | `resolve_failed_capture`: `consolidating = g`, queue `FOLD g` | [`failed.rs`](../../../../engine/crates/layerfs-overlay/src/generation/failed.rs) |

The frontier rule lives in the Workspace lock, not the engine: while a
Capture waits, later mutations wait before any effect; while a merged Commit
holds the Workspace (`MutationHold`, from its check of the active rows to its
install), mutations wait too; while a known install
waits, later base-source acquisitions wait
([`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs),
[`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs)).
These are readiness waits on a condition variable, not retries.

## Tickets

```text
publishing job            replying thread                  Capture
issue(rev) -> pending     reply sent or lost
                          reply_tickets().attempted(pub)
                            -> Pending | Last | Watched    capture_ready:
                                         (wakes waiter)    ticket pending?
```

| Rule | Source |
| --- | --- |
| Every published job issues one reply-attempt ticket; a job that does not commit withdraws it | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs), [`inode.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/inode.rs) |
| Tickets are a `Mutex<BTreeMap>` shared with replying threads; an attempt takes no Workspace job and no SQL | [`tickets.rs`](../../../../engine/crates/layerfs-overlay/src/generation/tickets.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) `reply_attempted` |
| An attempt, including a lost reply, settles the ticket; it never removes published state or claims delivery | [`tickets.rs`](../../../../engine/crates/layerfs-overlay/src/generation/tickets.rs) |
| Capture and terminal cleanup wait until no ticket is pending | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs), [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs) |

## Orphans

```text
last unlink (nlink 0) of serial s
  nothing holds s ----------------> queue SWEEP remove(s, active)
  the kernel's lookups only hold s (open files and mappings are among what
  they stand for), deferred count < 4,096:
    orphans[s] = Orphan{root, top=active, floor=installed, deferred=Some(inode)}
    no fs_inode(-1) row, no queue item
    the unlinking job also tells what the file has beside its tombstone:
      nothing    FORGET removes the orphan in memory (no txn)
      cells      one DELETE for the cells, with those of its neighbours
      unknown    release sweeps it, as below
    read: composed from the deferred inode and the retained layers
    open / write / SETATTR: materialize fs_inode(-1) first
  descriptor holds s, or deferred count >= 4,096:
    orphans[s] = Orphan{root, top=active, floor=installed, deferred=None}
    insert fs_inode(s, generation -1)  (metadata and size, no byte copy)
  later writes, shrinks and metadata changes go to generation -1
last reference goes:
  inline one bounded SWEEP page; the rest and any awaited layer are queued
  SWEEP removes generation -1 and each retained layer in (floor, top]
```

| Rule | Source |
| --- | --- |
| If another Workspace adds a hard link while ours unlinks the last name, the merge can restore a serial we still hold as an orphan. Both overlap checks consult orphan owners, including deferred orphans. A match refuses the Commit with `LiveConflict` before publication. The descriptor keeps its private bytes. After the last reference goes, a later Commit can install the restored name. | [capture.rs](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) and [no_open.rs](../../../../engine/crates/layerfs-daemon/tests/mounted_commit/no_open.rs). |
| An orphan reads at most three layers: its own domain and at most two retained lower generations, over its own base root | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs) |
| Rows written before the unlink stay in their original generations until the release sweep; no background copy moves them while a holder remains. Installs and failed captures leave rows an orphan holds, so an orphan survives any number of Commits and failures without work tied to Commit count | [`custody/orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs), [`reclaim/sweep.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/sweep.rs) |
| All queued cleanup waits for the capture to settle and the last captured reader to release. A last close can still queue layer removal during the hold. | [`ready.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/ready.rs), [`reclaim/sweep.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/sweep.rs) |
| Lookup-only unlinks defer `fs_inode (generation = -1)` in a separate payload index capped at 4,096 inodes per Workspace. Removed payloads count against the cap until the job settles their undo entries. Opens, writes and metadata mutations materialize the row. READ and READLINK without a descriptor compose from the deferred inode and the retained lower layers without mutating SQLite. The unlinking job keeps with the deferred inode what the file has beside its tombstone (`Left`): nothing, only cells within its size, or not established (an earlier generation in view, a shrink that left rows, pieces). Nothing writes to a deferred orphan, so while no Commit moved the generations FORGET releases the first in memory and drops the cells of the second with one statement for files of consecutive serials, without a read. The releases of files that have rows and are smaller than a page wait for each other and run in one job, as one page of work: the FORGET that would fill the page runs them, or the next maintenance step, or a mutation short of space. What waits is less than one page (14 cells) per Workspace, and is lost with the overlay file at unmount. Overflow writes the orphan row, with no cleanup item before a release. | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs), [`reclaim/sweep.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/sweep.rs), [`reclaim/forgotten.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/forgotten.rs), [`state.rs`](../../../../engine/crates/layerfs-overlay/src/open/state.rs) |
| The `orphan_seen` hint false means no orphan row exists, so inode reads stop probing generation `-1` | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs) |
| The `overlay_write_seen()` diagnostic tells whether any path is marked as touched ([Overlay](README.md), Untouched paths). It is false on a fresh overlay, after a rolled-back first write and after the last row was reclaimed. | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |

## Maintenance

| `kind` | Name | Queued by | One step does |
| --- | --- | --- | --- |
| 1 | `FOLD` | `resolve_failed_capture` | Moves a page of a failed capture's rows into the active generation |
| 2 | `RETIRE` | `install` | Drops a page of a retired generation: its cells, steps, names, inode rows and pieces, one table after the other in key order, each table's part with one statement. Rows an orphan reads stay for its own release. What the first page of a table leaves goes whole if it can (below) |
| 3 | `OPERATION_RECORD` | `release_operation` | Deletes one envelope of an operation's records with one statement; the last one ends the item. What the first envelope leaves goes whole if it can (below) |
| 4 | `SWEEP` | Unlink of an unheld file; the last release of an orphan; a shrink that discards more than a page | One bounded page of one file: full layer removal (cells, pieces, staircase rows, then a removable inode row) or the rows a shrink hid (cells, pieces, dominated steps), sharing the page across stages |

A shrink walks the cell and piece indexes separately in descending offset
order. Both use the same visibility check and drop consecutive hidden rows
in runs. Each visited row uses one slot, including a row kept in place.
Only removed payload adds stored bytes to the receipt. Full layer removal
reserves a row for the final inode check when dropping pieces and steps.

The disposable overlay schema (42) stores four kinds. Every item stays in
primary key order. A maintenance turn checks the Workspace capture and the
existing captured reader table before selecting a task. When either still
holds rows, the queue waits as a whole. Release needs no walk of the queue.
Source: [`ready.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/ready.rs),
[`sweep.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/sweep.rs),
[`garbage.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/garbage.rs),
[`operation_record.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/operation_record.rs).

No call drains the queue. Each roster has one thread, `layerfs-reclaim`,
that takes queued Workspaces in turn, one step each, and sleeps on a
condition variable while none has work ([`drainer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs),
[`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs)).

```text
job ends: maintenance_pending()      unlock, then hand the Workspace to
  read under the lock ------yes----> layerfs-reclaim; the call returns

layerfs-reclaim, per turn            lock one queued Workspace
  a caller waits for the lock -----> yield; the caller hands it back
  else ----------------------------> one db.maintain(cursor), unlock,
                                     queue it again while work is due

mutation, far ahead of the thread    up to 16 steps of its own, one per
  (owed > 8 MiB)                     hold, then return
```

A step is due when the connection serves, no
deferred job left the queue for later, no failed step is retained and work
may be ready. A mutation on a nearly full device runs the queue first (Space below).

| Rule | Value or effect | Source |
| --- | --- | --- |
| One step is one atomic job over one `cleanup_task` row | `PAGE` = 64 KiB of payload in at most 14 rows, 64 rows of any kind. On a dense layer one step drops two 32 KiB runs. The tables of a retired generation share the page, so a small Commit's rows go in one step, and the step that drops the last payload row of one file drops the file's other rows too | [`ready.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/ready.rs) |
| Whole tables | A Workspace not written to since its Commit holds only rows of the retired generation and records of that Commit. When a page did not end a table, the next step looks once whether the rest goes whole: if no other generation has a row in that table and no deleted file is held (for the records: if no other operation has one), and the file has few pages in use, a `DELETE` without a condition frees the pages of the table instead of taking each row out of it and of its indexes. One table is one step, and its time is that of its rows. So the limit is `PAGES` = 192 (768 KiB), and for cells, of which a page has few, `CELL_PAGES` = 512 and 4,096 rows: the longest such step is as short as the longest that takes a page | [`garbage.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/garbage.rs) |
| Order | Ready rows in key order from a cursor; wraps once to the start | same |
| `maintenance_ready` hint | False is exact; true may be a false positive the next turn clears | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |
| A step fails | Breaks that Workspace (`Shared.broken`): no more steps, and every later job of it is refused; no other Workspace or mount is. Both `guarded_step` (`step::turn`, `step::assist`) and `make_room` (`step_locked`) run `catch_unwind` while holding `Shared.state` so the lock is never observed poisoned: a panic inside `db.maintain` closes the connection via `retain_panic`, while a panic elsewhere in `step` breaks the Workspace (preserving `db` so terminal close still unlinks the overlay file) and wakes `Shared.changed`. Terminal close deletes the file with the rows | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| A step refused for lack of space | It was rolled back as a whole, so the queue is what it was. It is kept as `no_space_maintenance` (the Workspace is not broken): no step runs, a capture still folding back is refused with it (`OwnerError::MaintenanceStopped`), and the next capture of that Workspace clears it (`ask_again`) and hands the queue to the reclaim thread as usual: with room again the fold goes on and the Commit with it; refused again, the step is retained again and ends that capture. One attempt per Commit, none between Commits. Never for an engine that has broken since | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) |
| Inline release | A job that drops an orphan's last reference may finish one step's page itself. FORGETs of small files collect their releases into one such page | [`reclaim/sweep.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/sweep.rs), [`reclaim/forgotten.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/forgotten.rs) |
| What a call pays | Nothing that grows with the queue while the device has room. Before this rule the job that found work queued ran all of it before returning, so the first create after a large Commit, or a truncate or unlink of a large file, waited for one step per 32 KiB | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| The bound under load | While work is due, a mutation adds the payload bytes it wrote (at least 4 KiB) to `owed`, and every step, whoever runs it, subtracts the bytes it dropped, at least 4 KiB for each row; a step that leaves no work clears `owed`. Past `OWED_LIMIT` = 8 MiB the mutation runs steps itself, at most `HELP_STEPS` = 16 (512 KiB of dense rows, twice the largest write). Captured rows prevent all sweep steps. Writes during that hold still add to the debt, which may exceed 8 MiB until the hold ends | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) |
| Thread cost | One thread per roster takes one step per turn. A FIFO keyed by namespace keeps each Workspace in line at most once. A duplicate wake keeps its place. With nothing queued it waits on the condition variable: no timer, no polling | [`drainer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs) |
| Foreground first (#679) | The thread does not take a lock a foreground job or reply attempt waits for (std's Mutex is not fair): it leaves the Workspace runnable and the waiter hands it back when it leaves, by any path (`HandBack`). A caller waits for at most the one step in progress. The one thread blocks on a held lock, so while one Workspace runs a job the others' steps wait for that job | [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) `foreground`, `HandBack` |
| Deferred jobs | A Commit's two releases (`release_captured_reader`, `release_operation_deferred`) leave what they ready queued, and the thread takes no step either, whether the release wrote or changed memory only. The next job that is neither deferred nor an observation, a reply attempt, `reclaim` or a readiness wait hands it over | [`lifetime.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/operations/lifetime.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| After a Commit's answer | The daemon calls `reclaim_after_commit`, which hands the queue to the thread and returns, so the connection reads its next call at once (#679) | [`workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Observations (#679) | The daemon's control Status and the operator's Inspect read `state` through `observe_state`, which starts no step and stops none: they leave the queue to `reclaim_after_commit`. A Sandbox probes every Workspace's Status before most calls | [`lifetime.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/operations/lifetime.rs), [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs), [`list.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/list.rs) |
| Terminal unmount | The owner closes the overlay and deletes the file with its remaining queue once cleanup can proceed. | [Daemon teardown](../daemon/control-calls.md#unmount) |
| Close and stop | Closing a connection removes the Workspace from the thread's queue and waits for at most the step in progress; `layerfs-reclaim` runs each loop iteration under `catch_unwind` with `RunningGuard` so a turn panic breaks the Workspace, wakes `Shared.changed`, drops `Shared`, clears `queue.running`, notifies `released`, and keeps the thread serving other Workspaces. Roster stop ends and joins the thread | [`drainer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs) `forget`, `stop`, `RunningGuard`, [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Space | Rows not yet reached by a step still occupy pages of the overlay file (`auto_vacuum=NONE`: freed pages are reused, the file never shrinks). While work is ready and the file can grow by less than `ROOM_FLOOR` = 64 MiB (device available bytes, or a configured page quota counting free pages), a mutation first runs steps, one per hold, until none is ready, then runs once; a deferred job's hold-off does not apply. Its cost then follows the queue. With room, it is one `fstatvfs` per mutation while a queue waits. Other writers of the same device can still use the space first, and a step that itself meets `NoSpace` is retained as the maintenance failure until a capture asks again | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) `make_room`, [`physical.rs`](../../../../engine/crates/layerfs-overlay/src/backing/physical.rs) `space_below` |
| A failed Commit's fold | `resolve_failed` sets `consolidating` and queues `FOLD`. Until it runs, the active dirty counts are zero. Commit counts `consolidating` as a change when deciding whether the Workspace is up to date. | [failed.rs](../../../../engine/crates/layerfs-overlay/src/generation/failed.rs) |

Deferring changes when reclamation runs, not what is queued: the overlay
file holds the same rows at any point, and terminal close deletes whatever
is still queued with the file.

## Terminal disposal

The roster records each namespace's incarnation once. Its slot starts as
`Starting`, then `Live` owns the connection owner directly. Retirement moves
that owner out and installs `Retiring` under the same roster lock. The lock
is released before stopping the owner or deleting the file. The slot counts
against capacity until deletion succeeds. A failed deletion retains its
cause and the slot.

```text
close()             closed = true; no new mutation or acquisition;
                    queued maintenance is not drained
state()             closed, held by a live kernel mount, capture, base
                    readers, tickets or owners; the roster alone knows gone
retire(namespace)   Backing.terminal(); checked close_database()
                    -> Backing.closed(); last Arc<Backing> dropped
                    -> identity re-checked, remove_file, slot removed
```

| Rule | Source |
| --- | --- |
| Rows are not swept before deletion: the file goes as a whole | [`backing.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/backing.rs) |
| Unlink needs both marks and an unchanged device, inode and link count 1 | same |
| A failed close keeps the connection (`CloseFailure`); for an admitted Workspace, a failed close or unlink retains the slot in `Slot::Retiring(Some(cause))` (a failed unlink keeps the file handle in `OwnerError::Deletion { cause, backing }`) | [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs), [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Daemon stop closes every connection with `terminal = false`, so files are not deleted | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) `stop` |

## Related

- [Overlay](README.md): open state, whose released references start reclamation, and the Workspace lock.
- [Payload](payload.md): the cells, steps and pieces reclaimed.
- [Commit](../commit/README.md): the caller of capture, install and failure resolution.
- [Daemon: Control calls](../daemon/control-calls.md): terminal unmount.
