# Clean up

End a task with nothing running, nothing mounted, nothing half-committed,
and the record kept. Add `--caller <caller>` to every call.

## End of a task, in order

1. **Stop your commands.** `layerfs workspace list --by <caller>` shows your
   mounts; `layerfs workspace cancel <ws>` ends a command still running in
   one.
2. **Prune what the next build will not reuse**, before any commit: after
   the commit, the deletion is what gets recorded.
3. **Commit or discard.** `workspace status <ws>` shows what is left. Commit
   what a later step starts from; unmount the rest with `--discard`.
4. **Remove your files in the Sandbox's shared `$HOME`**
   (`$HOME/<task>.log`, `$HOME/<task>/`) with an `exec` in your last mount,
   **then unmount your own Workspaces.** An overlay keeps its peak size on
   disk until unmount.
5. **Remove only Sandboxes you made** and nobody else uses; say which you
   left running and why.
6. **Remove your plumbing Branches** (`<task>-pub`, `push-…`, `sync-…`,
   `check-…`) once their step is done; a pull request's `<task>-pub` once
   it is merged and `main` is synced.
7. **Report:** the task Branch and its head Commit, the checks and their
   results, anything still running, anything you could not resolve.

## Keep the record

- **Task Branches stay**, after delivery too. Only the user removes one.
  Never remove another agent's Branch.
- **No compaction, verify or upgrade.** `store compact`, `store verify` and
  `store upgrade` are the user's. Compaction and verify read the whole
  Store and can take hours on a large one; propose them with the Store's
  size (`store get <store> --with stats`), never start one.
- **A removed Branch's Commits stay** until the next compaction, and its
  name stays taken.
- Leave the home's call log, machine images and other agents' caches alone:
  the home and the machines are shared.

## Check

The task is [done](../SKILL.md#done-when): nothing of yours is mounted, the
task Branch answers the head you reported, and `home doctor` reports no
error you caused.
