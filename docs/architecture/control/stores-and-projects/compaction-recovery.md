# Compaction and format upgrades

Compaction publication belongs to the engine. SQLite installs the rebuilt
Store by rename. PostgreSQL commits the generation swap under its Store key.
The SQLite `.compact-op` sidecar and the PostgreSQL `gc_op` row retain the
information the next explicit compaction needs to judge an interrupted swap
and recover totals. Control never deletes these artifacts.

The home marker identifies a live call and fences a worker close. A lost
answer remains `Unknown`. Recovery reads the engine for liveness and phase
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
schema. Legacy compaction rows can still prevent an upgrade.
