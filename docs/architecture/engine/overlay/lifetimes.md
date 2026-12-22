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
| `base_readers` | Held `BaseSource` windows; `install` requires zero | [`workspace.rs`](../../../../engine/crates/layerfs-overlay/src/backing/workspace.rs), [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| `consolidating` | A failed capture being folded back into active | same |
| `closed` | Terminal close admitted | [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs) |

| Step | Call | Source |
| --- | --- | --- |
| Capture | `capture()`: active g becomes captured, active g+1; dirty counts 0; copies no rows | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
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
| Capture and terminal cleanup wait until no ticket is pending; `pending_publications` pages them for observation | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs), [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs), [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |

## Orphans

```text
last unlink (nlink 0) of serial s
  nothing holds s ----------------> queue SERIAL_RETIRE(s, active)
  lookup only holds s, deferred count < 4,096:
    orphans[s] = Orphan{root, top=active, floor=installed, deferred=Some(inode)}
    no fs_inode(-1) row, no ORPHAN item
    FORGET (clean active-only, unheld): remove from orphans in memory (no txn)
    open / read / write / SETATTR / migration: materialize fs_inode(-1) first
  descriptor/reader holds s, or deferred count >= 4,096:
    orphans[s] = Orphan{root, top=active, floor=installed, deferred=None}
    insert fs_inode(s, generation -1)  (metadata and size, no byte copy)
    descriptor or reader holds it -> queue ORPHAN(s)
ORPHAN steps (held)   move one page of the newest lower layer into
                      generation -1, or release that layer
last reference goes   finish_release: up to one step's page inline,
                      the rest queued; rows deleted at the end
```

| Rule | Source |
| --- | --- |
| An orphan reads at most three layers: its own domain plus at most two retained lower layers, over its own base root | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs) |
| Orphans survive any number of installs and failed captures; their work does not depend on Commit count | [`reclaim/orphan.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/orphan.rs) |
| A lower layer that an unsettled capture or a captured reader still holds parks the orphan; the release that ends the hold wakes it | [`source_wait.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/source_wait.rs) |
| Lookup-only unlinks defer `fs_inode (generation = -1)` in a separate payload index capped at 4,096 inodes per Workspace. Removed payloads count against the cap until the job settles their undo entries, and queue marking shares the same payload with undo. Opens, writes, metadata mutations and migration materialize the row. Lookup-only READLINK composes from the deferred inode and the retained lower layers without mutating SQLite. FORGET releases in memory when the only lower row is the active tombstone with neither payload nor shrink steps. Overflow writes the orphan row, with no cleanup item before an open or release. | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs), [`reclaim/orphan.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/orphan.rs), [`state.rs`](../../../../engine/crates/layerfs-overlay/src/open/state.rs) |
| The `orphan_seen` hint false means no orphan row exists, so inode reads stop probing generation `-1` | [`orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs) |
| The `overlay_write_seen()` diagnostic exposes the empty-overlay hint. It starts false on a fresh overlay, flips before a non-read-only SQLite statement (including autocommit writes), and restores on rollback. While false, empty-overlay probes return empty without issuing SQL. | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |

## Maintenance

| `kind` | Name | Queued by | One step does |
| --- | --- | --- | --- |
| 1 | `FOLD` | `resolve_failed_capture` | Moves a page of a failed capture's rows into the active generation |
| 2 | `ORPHAN` | Last unlink under a holder; holder release | One orphan migration or release step |
| 3 | `RETIRE` | `install` | Drops a page of a retired generation's cells, steps, pieces and superseded rows, skipping what an orphan reads |
| 4 | `STALE` | Shrink | Deletes stale cells beyond the boundary |
| 5 | `STEPS` | Shrink | Deletes dominated staircase rows |
| 6 | `OPERATION_RECORD` | `release_operation` | Deletes one envelope of an operation's records |
| 7 | `SERIAL_RETIRE` | Unlink of an unheld file or release of an orphan layer | Retires one serial's layer |
| 8 | `WAKE_ORPHAN` | Last capture or reader release | Makes up to 64 orphans parked on that layer ready |
| 9 | `WAKE_GENERATION` | Last capture or reader release | Makes up to 64 parked generation items ready |
| 12 | `STALE_PIECES` | Shrink of a referenced layer | Deletes a page of pieces the shrink hid |

Both inline and queued `SERIAL_RETIRE` stop before dropping any bytes or
inode metadata while a capture or its readers hold the generation. This
includes the gap between sealing and acquiring the first reader. Install,
failed capture resolution, closed capture release and reader release all
check the same condition. The final release queues the bounded wake.

The schema allows kinds 1 to 12; source uses no 10 or 11. A `FOLD` or
`RETIRE` item whose generation a captured reader holds is set `ready = 0`
instead of run. Source: [`ready.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/ready.rs),
[`garbage.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/garbage.rs),
[`pieces.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/pieces.rs),
[`operation_record.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/operation_record.rs).

No call drains the queue. Each roster has one thread, `layerfs-reclaim`,
that takes queued Workspaces in turn, one step each, and sleeps on a
condition variable while none has work ([`drainer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs),
[`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs)).

```text
job ends: maintenance_pending()      unlock, then hand the Workspace to
  read under the lock ------yes----> layerfs-reclaim; the call returns

layerfs-reclaim, per turn            lock one queued Workspace
  a caller waits for the lock -----> park; that caller hands it back
  else ----------------------------> one db.maintain(cursor), unlock,
                                     queue it again while work is due

mutation, far ahead of the thread    up to 16 steps of its own, one per
  (owed > 8 MiB)                     hold, then return
```

A step is due when the connection serves, no maintenance hold is live, no
deferred job left the queue for later, no step has failed and work may be
ready. A mutation on a nearly full device runs the queue first (Space below).

| Rule | Value or effect | Source |
| --- | --- | --- |
| One step is one atomic job over one `cleanup_task` row | `PAGE` = 14 cells, 64 rows; the widest row fits one page. On a dense layer one step drops one 32 KiB run | [`ready.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/ready.rs) |
| Order | Ready rows in key order from a cursor; wraps once to the start | same |
| `maintenance_ready` hint | False is exact; true may be a false positive the next turn clears | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |
| A step fails | Stored as `maintenance_error`; no more steps; the daemon refuses new Mounts. Both `guarded_step` (`step::turn`, `step::assist`) and `make_room` (`step_locked`) run `catch_unwind` while holding `Shared.state` so the lock is never observed poisoned: a panic inside `db.maintain` quarantines the connection via `retain_panic`, while a panic elsewhere in `step` records `maintenance_error` (preserving `db` so terminal close still unlinks the overlay file) and wakes `Shared.changed`. A failed capture still folding back stays unfinished: every later capture of that Workspace is refused with the stored cause (`OwnerError::MaintenanceStopped`) instead of waiting; filesystem requests go on, and terminal close deletes the file with the rows | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Inline release | A job that drops an orphan's last reference may finish one step's page itself | [`reclaim/orphan.rs`](../../../../engine/crates/layerfs-overlay/src/reclaim/orphan.rs) |
| What a call pays | Nothing that grows with the queue while the device has room. Before this rule the job that found work queued ran all of it before returning, so the first create after a large Commit, or a truncate or unlink of a large file, waited for one step per 32 KiB | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| The bound under load | While work is due, a mutation adds the payload bytes it wrote (at least 4 KiB) to `owed`, and every step, whoever runs it, subtracts the bytes it dropped, at least 4 KiB for each row; a step that leaves no work clears `owed`. Past `OWED_LIMIT` = 8 MiB the mutation runs steps itself, at most `HELP_STEPS` = 16 (512 KiB of dense rows, twice the largest write). So writing adds at most about 8 MiB of unmatched work on top of the queue it found, even with the thread never scheduled; nothing is owed while nothing is due | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) |
| Thread cost | One thread for all Workspaces of a roster, round-robin one step at a time. With nothing queued it waits on the condition variable: no timer, no polling | [`drainer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs) |
| Foreground first (#679) | The thread does not take a lock a foreground job or reply attempt waits for (std's Mutex is not fair): it parks the Workspace, and the waiter hands it back when it leaves, by any path (`HandBack`). A caller waits for at most the one step in progress. The one thread blocks on a held lock, so while one Workspace runs a job the others' steps wait for that job | [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) `foreground`, `HandBack` |
| Deferred jobs | A Commit's two releases (`release_captured_reader`, `release_operation_deferred`) and the Status observation leave what they ready queued, off the thread too. The next job that is not deferred, a reply attempt, `reclaim`, the end of a maintenance hold or a readiness wait hands it over | [`lifetime.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/operations/lifetime.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| After a Commit's answer | The daemon calls `reclaim_after_commit`, which hands the queue to the thread and returns, so the connection reads its next call at once (#679) | [`workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Observations (#679) | The daemon's control Status and the operator's Inspect read `state` through `observe_state`, a deferred job: they leave the queue to `reclaim_after_commit`. A Sandbox probes every Workspace's Status before most calls | [`lifetime.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/operations/lifetime.rs), [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs), [`list.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/list.rs) |
| Terminal unmount (#679) | The daemon's `unmount` takes a maintenance hold for the whole call: a counter on `Shared` outside the lock. While any hold is live no step runs, neither the thread's nor a caller's, and close deletes the queue with the file. The end of the last hold hands the queue over, so an unmount that leaves the Workspace bound (a refusal, or a failure before Close) still drains it | [`hold.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/operations/hold.rs), [`normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs) |
| Close and stop | Closing a connection removes the Workspace from the thread's queue and waits for at most the step in progress; `layerfs-reclaim` runs each loop iteration under `catch_unwind` with `RunningGuard` so a turn panic records `maintenance_error`, wakes `Shared.changed`, drops `Shared`, clears `queue.running`, notifies `released`, and keeps the thread serving other Workspaces. Roster stop ends and joins the thread | [`drainer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs) `forget`, `stop`, `RunningGuard`, [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Space | Rows not yet reached by a step still occupy pages of the overlay file (`auto_vacuum=NONE`: freed pages are reused, the file never shrinks). While work is ready and the file can grow by less than `ROOM_FLOOR` = 64 MiB (device available bytes, or a configured page quota counting free pages), a mutation first runs steps, one per hold, until none is ready, then runs once; a deferred job's hold-off does not apply. Its cost then follows the queue. With room, it is one `fstatvfs` per mutation while a queue waits. Other writers of the same device can still use the space first, and a step that itself meets `NoSpace` is retained as the maintenance failure | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) `make_room`, [`physical.rs`](../../../../engine/crates/layerfs-overlay/src/backing/physical.rs) `space_below` |
| A failed Commit's fold | `resolve_failed` sets `consolidating` and queues `FOLD`; until it runs, the active dirty counts are 0. The dirty check, like Commit's up-to-date check, counts `consolidating` as a change, and names no paths for it (`truncated`) | [`failed.rs`](../../../../engine/crates/layerfs-overlay/src/generation/failed.rs), [`dirty.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/dirty.rs) |

Deferring changes when reclamation runs, not what is queued: the overlay
file holds the same rows at any point, and terminal close deletes whatever
is still queued with the file.

## Terminal disposal

```text
close()             closed = true; no new mutation or acquisition;
                    queued maintenance is not drained
cleanup_state()     Live | Held (kernel, files, readers, lookups, capture,
                    base readers, tickets, owners) | Queued | Gone
retire(namespace)   Backing.terminal(); checked close_database()
                    -> Backing.closed(); last Arc<Backing> dropped
                    -> identity re-checked, remove_file, slot removed
```

| Rule | Source |
| --- | --- |
| Rows are not swept before deletion: the file goes as a whole | [`backing.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/backing.rs) |
| Unlink needs both marks and an unchanged device, inode and link count 1 | same |
| A failed close keeps the connection (`CloseFailure`); a failed unlink keeps the file handle (`OwnerError::Deletion`) and the slot `Failed` | [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs), [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Daemon stop closes every connection with `terminal = false`, so files are not deleted | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) `stop` |

## Related

- [Overlay](README.md): open state, whose released references start reclamation, and the Workspace lock.
- [Payload](payload.md): the cells, steps and pieces reclaimed.
- [Commit](../commit/README.md): the caller of capture, install and failure resolution.
- [Daemon: Control calls](../daemon/control-calls.md): terminal unmount.
