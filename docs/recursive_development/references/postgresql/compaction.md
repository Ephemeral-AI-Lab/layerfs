# Compaction: soft removal, and hard removal only when the owner asks

> **Status:** Current general guide. Part of the
> [`layerfs-recursive-development`](../../SKILL.md) skill. From the 2.0.0
> call contracts ([calls](../../../versioned/2.0.0/calls.md),
> [project SDK page](../../../architecture/api/sdk/project.md)) and the #887
> lab (2026-12-02 and 2026-12-03, a PostgreSQL Store). Uses only the calls
> that exist today; [#901](https://github.com/Ephemeral-AI-Lab/layerfs/issues/901)
> plans `project drop-path`.

Removing something from a Store happens in two steps:

1. **Soft removal** hides it at once. It is cheap and safe while others work.
2. **Hard removal** is `store compact`, which gives the bytes back. It needs
   the whole Store quiet.

## What each removal does

| Call | Effect now | Bytes freed by a later `store compact` |
| --- | --- | --- |
| `workspace unmount --discard` | Uncommitted changes dropped; the Workspace's overlay file deleted | Nothing to compact: it never reached the Store |
| `branch remove <project> <branch>` | Branch gone; its name stays taken until compaction | Yes, the content no other Branch holds |
| `project delete <project>` | Project retired, hidden from listings and names | Yes, its Commits and objects (refused `Busy` while a Sandbox of the Store is recorded) |
| `project hide-path <project> <path>` | The path hidden across the project's whole history | **No.** The contract says it frees no bytes. Use it to hide, never to save space (#901 replaces it with `drop-path`) |
| Old Commits of a Branch you keep | Stay as history | **Never.** Compaction reclaims removed Branches only |

Content is shared across the whole Store, so compaction frees only bytes
that nothing left references. A removed Branch whose content `main` also
holds frees almost nothing. In the lab, after syncing merged work into
`main`, removing about 13 task Branches left 2.16 MB of dead bytes, and the
compaction freed 0.

## During work: keep Branches, discard throwaway output

- **Branches.** Keep finished task, piece, probe, measurement and build
  Branches as the record (owner, 2026-12-06); remove one only when the owner
  asks. A removed Branch stays recoverable until the next compaction: fork
  a new Branch from its head Commit (the old name stays taken). The
  plumbing Branches that [sync-and-publish.md](sync-and-publish.md) removes
  in its own steps (`sync-`, `-pub`, `push-`, `pr-`) copy content held
  elsewhere and are not records; their removal stays soft.
- **Build output.** End a build Workspace whose remaining output is
  throwaway with `workspace unmount --discard`
  ([rust.md](rust.md#in-a-sandbox)).
- **Throwaway projects.** `project delete` them. It is refused while a
  Sandbox of the Store is recorded, so in a shared Store it waits for the
  same quiet window as compaction.
- **Do not compact during a run.** Nothing is lost by waiting: a removed
  Branch only keeps its bytes until the next compaction.

## Hard removal: `store compact` in a quiet window

Compaction runs only when the owner asks (owner, 2026-12-06): it makes
every earlier `branch remove` permanent.

`store compact` is refused `InUse` while any Workspace of the Store is
mounted, by any agent, in any project. On a shared Store it therefore never
happens by accident; it needs a deliberate quiet window.

**When.** Compaction is worth a window:

- at the end of a multi-agent run, as its closing step;
- after removing Branches that held unique content: per-piece build
  Branches, an old build base, a large experiment.

Removing Branches whose work was merged into `main` frees almost nothing.

**How:**

```text
layerfs workspace list                          # nothing of this Store mounted, on any Sandbox or the host
layerfs store compact <store> --progress --detail
```

- Record `freed_bytes`, `dead_bytes`, `kept_waste` and the time; post them
  with the run's storage numbers.
- On PostgreSQL the phases are `mark`, `build`, `swap`, `cleanup`. A run with
  nothing to reclaim took 4.4 s in the lab.
- **`InUse`** means it is not a quiet window. Wait; never unmount another
  agent's Workspace to force one.
- **`Busy`** means another compaction or machine operation is running.
- **`Unknown` or `Unresolved`** (a lost answer, or an earlier run left
  unsettled) is fixed by running `store compact <store>` again, which
  adopts and settles it.
- **To delete a project in the same window,** remove the Sandboxes of the
  Store that nobody uses, then `project delete`, then compact.
- A removed Branch's name is free again after compaction.

## What compaction cannot reclaim, and what to do instead

| What | Today | Planned |
| --- | --- | --- |
| Old builds in a build base you keep (`base`, `mac-base`) | Rebuild into a new Branch name, remove the old Branch, compact. Or keep the build-output project in its own Store and recreate that Store | `project drop-path` on the build folder (#901) |
| A large file committed by mistake into a kept Branch | Stays; hiding it does not free it | `drop-path` (#901) |
| A leaked secret | `hide-path` hides it from reads, but the bytes stay in the database and in backups; rotate the secret | `drop-path` frees it at compaction; backups already taken still hold it |
| Backups (`pg_dump` files) | Outside LayerFS: they keep whatever the Store held when they were taken | none |

## Checklist for a run's closing step

1. Every agent unmounts. Merged or finished task Branches are removed.
2. Unused Sandboxes of the Store are removed, then throwaway projects are
   deleted.
3. `workspace list` shows nothing of the Store mounted.
4. `store compact <store> --progress --detail`; record the answer.
5. Post the Store's size before and after, beside the run's storage
   numbers.
