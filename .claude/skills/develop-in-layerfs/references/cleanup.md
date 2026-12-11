# Clean up

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. End a task
> with nothing left mounted, nothing half-committed and the record kept.

## End of a task, in order

1. **Prune what the next build will not reuse.** Ask the build tool to list
   the artifacts it will keep and delete the rest — stale variants, old test
   executables, a cache of files nobody imports. Do it **before** the Commit;
   after it, the deletion is what the Commit records.
2. **Commit or discard.** `workspace status` shows what is left. Commit what
   a later step starts from; end anything else with
   `workspace unmount <ws> --discard`.
3. **Unmount your own Workspaces.** A mounted overlay keeps its peak size and
   blocks compaction. A `Busy` unmount names its holder; see
   [diagnose](diagnose.md#common-failures).
4. **Remove only your own Sandboxes.** A shared one stays for the other
   agents; say which you left running and why.
5. **Report:** the Branch and its head, what was checked, what is still
   running, and anything you could not resolve.

## Keep the record

- **Task Branches stay.** They are the record of the work, even after
  delivery; the owner removes one. Never remove another agent's task
  Branch.
- **A delivery, sync or push Branch is plumbing.** One its creator made
  (`<task>-pub`, `sync-<stamp>`, `push-<stamp>`) may be removed once its
  publication is on `main`, its push is done, or it was abandoned after a
  `Conflict`; the task Branch is what is kept. Remove only what you made.
- **No compaction or verify in this skill.** `store compact` and
  `store verify` are the owner's: both read the whole Store. Verify read
  about 11 MB/s on a 91 GB PostgreSQL Store, hours in all
  (layerfs-project#388, 2026-12-11). Compaction is refused `InUse` while any
  Workspace of the Store is mounted, and reclaims dead bytes, not live
  history. Propose either with the Store's size; never start one.
- **A removed Branch's Commits stay** until compaction; that is why removing
  Branches is a decision, not housekeeping.

## Disk

| What takes space | See it | Free it |
| --- | --- | --- |
| a Store's history | `machine stats <m> --with space` (`stores`), `store get <s> --with stats` | compaction by the owner; removing a Branch only after its work is delivered |
| a mounted Workspace's overlay | `sandbox get <s> --with stats` (`overlay_bytes`), `machine stats <m> --with space` | commit what matters, then unmount |
| a Sandbox's own disk and images | `machine images <m>`, `machine stats <m> --with space` | `machine prune <m> --unused`; `sandbox remove <s>` |
| logs | `home log` lists the calls; the home's `log/` and `trace/` folders are on disk | `home clear-log` clears the call log; leave the rest |
| the machine's other data | `machine stats <m> --with space` (`outside`) | not LayerFS's to delete |

A Workspace's overlay grows until unmount and does not shrink when its
changes are committed. Memory, not only disk, is shared: every Sandbox on a
machine uses the machine's memory, and a build is what fills it.

## Check

- `workspace list` shows nothing of yours.
- `sandbox list` shows no Sandbox you made that nobody needs.
- `branch get` on each Branch you touched shows the head you reported.
- `home doctor` reports no error caused by the task.
