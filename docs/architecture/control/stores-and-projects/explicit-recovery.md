# Explicit recovery and missing answers

Only maintenance may resolve a preceding Store operation. Decide from
the operation's evidence outside locks. Recheck the complete record
under its lock before writing. Restore takes the home lock first and
rechecks the installed inode and live project claims. Worker close checks
the exact lease under the Store lock and never replays a close. An
unrecognized operation stays for a compatible version. Only an upgrade
whose format proves success is finished as a success during recovery.

After recovery, a new exclusive operation rechecks the Store under
its lock before publishing its intent. An intervening operation stays
in place even if its owner has already exited. Both certain and uncertain
dead intents must first be reconciled. Removal and local compaction no
longer save and restore a preceding intent on failure. An ordinary lease
still checks live ownership only.

A request ID names one immutable worker answer. The worker derives the
legacy doctor label from that answer. A missing delivery of a proven
Commit can age out. An unknown result cannot. A duplicate ID or occupied
temporary path cannot establish that the current answer was recorded.
The worker reports unsuccessful recording and retains drain diagnostics.
These receipts cover writes whose callers may no longer know the result.
The current head alone cannot establish which request wrote it.
