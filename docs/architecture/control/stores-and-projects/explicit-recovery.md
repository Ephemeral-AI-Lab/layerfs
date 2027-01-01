# Explicit recovery and missing answers

Only maintenance may resolve a preceding Store operation. Decide from
the operation's evidence outside locks. Recheck the complete record
under its lock before writing. Restore takes the home lock first and
rechecks the installed inode and live project claims. Worker close checks
the exact lease under the Store lock and never replays a close. An
unrecognized operation stays for a compatible version. Maintenance keeps an
unreadable intent, an invalid owner PID or an incomplete move route.
Absent and null owners still represent unowned operations. An older move
marker with no arguments settles as stopped without creating a cleanup
entry. Legacy transfer hints stay visible but
an interrupted cleanup never supplies a missing placement ID. Only an upgrade
whose format proves success is finished as a success during recovery.

After recovery, a new exclusive operation rechecks the Store under
its lock before publishing its intent. Cleanup plans from the record returned by recovery. Each destructive step
still checks its authority under protection. Upgrade checks the planned engine
and binding again at admission before choosing a recovery phase. Both compaction
engines use the admitted record directly for identity and one engine request
for owner evidence and failure attribution. Only the compaction that owns
the marker can clear prior history or legacy residue. An intervening operation stays
in place even if its owner has already exited. Both certain and uncertain
dead intents must first be reconciled. Removal and local compaction no
longer save and restore a preceding intent on failure. An ordinary lease
still checks live ownership only.

## Which evidence must survive an interruption

The [Store lifecycle inventory](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/473)
counts situations a caller must distinguish. It includes compatibility
cases. Several situations can share one implementation.

| Original rows | Evidence and the decision it supports |
| --- | --- |
| 1–4 | A live owner excludes incompatible work. A lost answer, a dead owner and a local end that failed to publish each require evidence before another maintenance call can proceed. |
| 5 | The worker-close fence reserves the handoff while the exact worker gives up its cache. A free lock alone does not reserve the next turn. |
| 6 | Store status exposes `last_op`. Backup uses its link and attempt for transfer decisions. Completing a different operation must preserve the history. |
| 7–8, 13 | A whole copy and a partial transfer require different deletion proofs. Legacy `incoming_on` and unretired transfer hints identify a location only. |
| 12 | A remote Init staging copy can outlive its owner. Cleanup needs its project, machine and copy identity. |
| 14–15 | A live lease from an older process still protects its Store. A stale lease can be removed only after checking the process identity. |
| 16–17 | An unknown result and a committed answer that failed delivery have different eviction rules. |
| 18–19 | Restore checks the installed inode. Backup records the digest of the object being sent. Neither fact proves the other. |
| 20–22 | A live project claim excludes conflicting work. A dead Init and a missing index field share a catalog lookup, but only the former carries an operation identity. |
| 24–25 | Before a delete is marked, retry must verify the original Stack. After marking, retry only finishes the matching entries. |
| 27–30 | Backup, worker Init, export and restore each have a resource lock. They protect different files, including destinations outside the home. |
| 31 | The engine owns compaction recovery and its accounting, including PostgreSQL `gc_op`. |

These are 26 cases. New operations no longer write the three separate
backup, restore and compaction leftover records (9–11), publish a Stack
without its initial main branch (23), or need a final delete marker (26).
Readers still recognize older records. Do not drop the compatibility
readers while an older home or worker can still supply them.

## Compatibility and migration

A records-only probe defers upgrade or compaction when it needs a worker
or PostgreSQL. An explicit call propagates the error. A live local
compaction still refuses both kinds of probe. Publication still compares
the full record under lock, including fields this version does not know.

Ordinary opens read older Store operation records in place. Only explicit
maintenance may reconcile a previous intent. Keep an unmatched
`last_op` even when the current operation succeeds. A duplicate
`incoming_on` may disappear in the write that records the matching
partial. A bare location or an old transfer without its original copy
identity is a hint, never permission to delete a file. A legacy leftover
retains its kind and identity through cleanup.

Opening a home can update its layout marker. LayerFS checks native names
for layout 3 and upgrades the marker of compatible layout 3 and 4 homes
to layout 5. An older CLI can refuse the upgraded home.

The CLI, Node and MCP interfaces still carry operation details. The
[dsh-layerfs progress display](https://github.com/Ephemeral-AI-Lab/dsh-layerfs/blob/7aa9eaa050440d6f39289774661fa749f4d0c5f9/src/client/storage/JobProgress.tsx#L157-L158)
reads the live operation name and phase. Doctor uses leftover identities.
Keep `detail.recorded` and `detail.settle` for uncertain responses and
secondary errors. A stopped call can already have committed. Once the entry
and deletion receipt are gone, another delete answers `NotFound` while
the project remains absent. Check the name before another deletion.
A new project can reuse it. The
[plugin's removal hook](https://github.com/Ephemeral-AI-Lab/dsh-layerfs/blob/7aa9eaa050440d6f39289774661fa749f4d0c5f9/src/host/routes/projects.ts#L1250-L1257)
runs its success callback only after the deletion returns successfully.

## Backup and restore

A backup advertises the candidate digest before upload. Its commit point
is the bucket publishing the complete object or manifest. After an unknown
answer only an explicit create checks the object again. Interrupted transfer
recovery updates the link and attempt without replaying a bucket operation.

A new restore links its verified download without replacing a destination.
It refuses a pre-existing project directory, writes the project index first
and publishes the Store record last. A failed rollback reports cleanup
alongside the original error and keeps the staged inode until the orphan
link and project directory can be removed safely.

An in-place restore checks coverage, then under the home and Store locks
checks that the operation, link, current heads and local SQLite binding still
match before rename. Rename commits the replacement. After interruption
only the staged inode proves that rename happened. The transfer handler
reads the catalog outside the locks, then rechecks both the installed file
and project record versions under the locks. A newly completed Init or
a live claim blocks a stale rebuild. An explicit retry must pass all the
destination checks again.

## Worker replies

A request ID names one immutable worker answer. The worker derives the
legacy doctor label from that answer. A missing delivery of a proven
Commit can age out. An unknown result cannot. A duplicate ID or occupied
temporary path cannot establish that the current answer was recorded.
The worker reports unsuccessful recording and retains drain diagnostics.
These receipts cover writes whose callers may no longer know the result.
The current head alone cannot establish which request wrote it.
