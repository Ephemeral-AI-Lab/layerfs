# Directory checkouts: workspaces without a mount

`workspace mount` gives a Branch to ordinary programs through a kernel
mount: FUSE on Linux, a loopback NFS export on macOS. A FUSE mount needs
`/dev/fuse` and, inside a container, `CAP_SYS_ADMIN` in the container's
capability bounding set. An unprivileged container (Docker's default
capabilities, no `--cap-add SYS_ADMIN`, no `--privileged`) does not have it:
`fusermount3` opens `/dev/fuse` but its `mount(2)` fails with `EPERM`.

Directory checkouts are the path for those environments. They use ordinary
folders and need neither `/dev/fuse` nor any capability:

| Call | What it does |
| --- | --- |
| `project checkout <project> <directory> [--branch B] [--at C]` | Exports the Branch's head (or Commit `C`) into `directory`, which must be absent or an empty folder, as `project export` does, and records the checkout in this home |
| `project sync <project> <directory> [--branch B] [--base C] [-m MSG]` | Commits the folder's changes since the checkout to the Branch, as one Commit |

```bash
layerfs project checkout shop/api /work/api --branch agent
# ordinary programs read and write /work/api
layerfs project sync shop/api /work/api -m "agent changes"
```

## What a checkout records

A checkout records, under `<home>/checkouts/`, keyed by the folder's real
path: the project, the Branch, the base Commit and a manifest of the
exported tree (each entry's kind, permission bits, size, modification time
and, for a symbolic link, its target). `sync` uses that record when
`--branch` and `--base` are left out. A folder without a record needs both.

## What `sync` commits

`sync` first compares the folder with the manifest. When nothing differs
and the Branch is still at the base, it answers `unchanged` without
reading the Store's tree. Otherwise it exports the base Commit beside the
folder and compares the two trees entry by entry, without following
symbolic links:

- a file that is new, or whose bytes differ, is written with its
  permission bits;
- a file whose bytes are the same but whose permission bits differ gets a
  `chmod`;
- a new folder is created with its permission bits; a folder whose bits
  differ gets a `chmod`;
- a new symbolic link is created, and one whose target changed is replaced;
- an entry that is gone is removed, a folder with everything in it;
- an entry whose kind changed (a file replaced by a folder, a symbolic
  link by a file, and so on) is removed and created again.

All of it is one `file apply`, all or none, guarded by `--expected` on the
Branch head read at the start. The answer carries the Commit, `unchanged`,
the number of changed paths (`changes`), the Branch and the new `base`.
After a sync the record's base is that Commit, so the next sync compares
against it.

`file apply` takes a `symlink` change for this: `{"op":"symlink","path":
"/link","target":"a.txt"}` creates the symbolic link `path`, creating
missing parents. An existing entry is refused `Exists`, unless it is a
symbolic link with the same target, which changes nothing.

## Conflicts

When the Branch moved since the checkout (another writer committed to it),
`sync` refuses `Conflict` and commits nothing, whether or not the folder
changed. Committing the folder then could undo the other writer's changes.
The folder keeps its changes; check the Branch out again into a new folder
and reapply them.

`main` moves only by `branch publish`, so `sync` to `main` is refused.
Check out another Branch.

## Limitations

- **Not a live mount.** Changes reach the Store only when `sync` runs.
  Changes made after the last `sync` are lost if the folder is lost.
- **Cost.** A sync that finds changes scans the folder, exports the base
  Commit beside it and reads changed files whole. The folder and the base
  export need room side by side while it runs.
- **Modification times are not committed.** Only content, kind and
  permission bits count as changes. A file whose content is unchanged keeps
  its stored time.
- **Owners, extended attributes and hard links are not carried**, as with
  `project init` and `project export`. Hard links become separate files.
- **Special files** (FIFOs, sockets, devices) and **names that are not
  UTF-8** refuse the sync with `Unsupported` or `InvalidInput`.
- **Concurrent syncs of one folder** are not serialized.
- **Root folder mode.** The permission bits of the checked-out folder
  itself are not synced.
- A checkout folder must be outside the LayerFS home, as an export
  destination must.

## Verified

On Linux x86_64, in Docker containers started without `--cap-add
SYS_ADMIN`, without `--privileged` and without `/dev/fuse` (capability
bounding set `00000000a80425fb`, which has no `CAP_SYS_ADMIN`):

- SQLite Store on an ext4 volume, as root in the container and as UID
  30000: checkout, edits (content, new file, deletion, new and changed
  symbolic links, binary content, permission bits), sync, and export of the
  Branch showing the same tree.
- PostgreSQL Store shared by two containers with separate homes: a
  checkout in the second container saw the first container's sync; the
  second container's sync was seen by a new checkout in the first; a sync
  from a folder whose base the other container had moved past was refused
  `Conflict`, and the Branch kept the other container's changes.

SQLite Stores cannot live on overlayfs, the usual container root
filesystem; put the home on a volume, or use PostgreSQL.
