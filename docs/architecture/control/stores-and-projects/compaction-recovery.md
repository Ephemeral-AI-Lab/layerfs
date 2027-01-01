# Compaction and format upgrades

Compaction publication belongs to the engine. SQLite installs the rebuilt
Store by rename. PostgreSQL commits the generation swap under its Store key.
The SQLite `.compact-op` sidecar and the PostgreSQL `gc_op` row retain the
information the next explicit compaction needs to judge an interrupted swap
and recover totals. Control never deletes these artifacts.

The home marker identifies a live call and fences a worker close. A lost
answer remains `Unknown`. An idle engine may already have finished its swap.
Current callers record only `mark`. The engine and home use independent
operation IDs. Even an unresolved PostgreSQL build can belong to another
home. Explicit maintenance checks liveness and drops only the dead home
marker. Killing the caller before or after installation leaves any prior
`last_op` intact. The next compaction checks the installed generation.
Older callers’ progress records still populate `last_op`.
Unreadable SQLite markers and unrecognized worker replies defer recovery.
PostgreSQL recovery and live status query the schema in the Store record.
Recovery reads the engine for liveness and phase
without copying its residue into home `leftovers`. An explicit stop retains
its phase. A successful receipt clears the marker even if cleanup left
artifacts. Only a complete, clean receipt retires an older build's duplicate
residue entry on success. Querying status after a successful compaction
could see another owner's run. On an engine failure, local checks still
preserve uncertain outcomes and legacy cleanup information.

Upgrade records one dispatch boundary before entering the format transaction.
A killed pre-dispatch call can be classified without inspecting the Store.
After dispatch, the committed format decides the result. Remote SQLite
recovery requires a guarded worker read. PostgreSQL checks the recorded
schema. Legacy compaction rows can still prevent an upgrade. Stops interrupt
both home and Store lock waits before dispatch. A committed conversion still
reports its outcome if recording the end fails, with a warning.

Read calls leave dead upgrade records alone. Neither ordinary writes nor
workspace execution performs this recovery. Engine callbacks retain their
own progress lists. The common call table and admission matrix are unchanged.
The engine alone decides that an Init is dead before it removes what the Init
left. SQLite proves the owner dead. PostgreSQL holds the Store key alone, which
no live Init allows
([Dead imports and compactions](../../engine/store/postgresql.md#dead-imports-and-compactions)). A home marker
or a failed status probe grants no such authority. So the marker of a PostgreSQL
compaction whose process is gone goes when the server answers, unless a session
of the server still runs the recorded rebuild: a label alone, also one this
computer left before a reboot, does not keep it, and the key decides.
