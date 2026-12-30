# Project Init

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Turning one complete native directory into a project's genesis LayerStack and first Branch: import, construction, then seal and install or a live add.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-project` |
| Source | [`engine/crates/layerfs-project/src/import`](../../../../engine/crates/layerfs-project/src/import), [`engine/crates/layerfs-project/src/store`](../../../../engine/crates/layerfs-project/src/store) |
| Uses | [Store](../store/README.md), [Core: Files](../../core/files/README.md), [Core: Filesystem trees](../../core/filesystem-trees/README.md), [Core: Physical storage](../../core/physical-storage/README.md), [Core: History](../../core/history/README.md), [Bridge](../bridge/README.md) (install) |
| Used by | [Control: Stores and projects](../../control/stores-and-projects/README.md), [Control: Sandboxes](../../control/sandboxes/README.md) (install), [Daemon](../daemon/README.md) (receives install) |
| Flows | [Project Init](../../flows/init.md) |

A project is a named LayerStack in a Store. Init reads the whole source:
`.git`, ignored files, dependencies, caches and outputs are imported; there
is no Git-ignore filtering. Every file keeps its bytes but one kind: a git
index gets the numbers a mount shows for its files ([Git index](#git-index)).

## Picture

```text
 source dir                              Store (SQLite file or PG schema)
   | Scan: breadth first, name order,    +------------------------------+
   | never follow links  --------------->| acquisition tables (one      |
   |                                     | operation's working rows)    |
   |                                     +------------------------------+
   | Files: 4 workers construct_stream          | keyset windows
   |   --> batches --> 1 Save owner             v
   | Tree: build_directory, build_table, FilesystemRoot --> Save
   v
 discard working rows -> Save::finish -> binding hints
   -> initialize_project (genesis + first Branch in one transaction)
        |                                        |
        v                                        v
 live add (project.init)                  init / create_store
 close session; Store stays open          seal -> install_file --> daemon
```

## What it does

### Entries

| Entry (`ProjectApi`) | Reads | Writes | Product caller |
| --- | --- | --- | --- |
| `add_project` | the complete source | objects, hints, a LayerStack and first Branch, through the live Store's writer lane | `project.init`: [`init/sqlite.rs`](../../../../control/crates/layerfs-store/src/data/project/init/sqlite.rs), [`init/postgresql.rs`](../../../../control/crates/layerfs-store/src/data/project/init/postgresql.rs) |
| `create_store` | nothing | a new empty SQLite Store with acquisition tables, sealed | `store.create`: [`identity.rs`](../../../../control/crates/layerfs-store/src/admin/record/identity.rs) |
| `create_postgresql_store` | nothing | a new PostgreSQL schema with acquisition tables, in one transaction | [`init/postgresql.rs`](../../../../control/crates/layerfs-store/src/data/project/init/postgresql.rs) |
| `init`, `init_observed` | the complete source | a new SQLite Store holding one project and its Init statistics, sealed | tests and examples |
| `install`, `install_file` | a sealed Store file | the file, streamed to a daemon | [`channel/exchange.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/exchange.rs) |
| `projects` | the catalog | nothing | [`identity.rs`](../../../../control/crates/layerfs-store/src/admin/record/identity.rs) |

Every route runs the same namespace Init,
[`init_observed`](../../../../engine/crates/layerfs-project/src/import/run.rs);
only the opened handles differ ([`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs),
[`store/live.rs`](../../../../engine/crates/layerfs-project/src/store/live.rs)).

### Import

| Step | What happens | Source |
| --- | --- | --- |
| Root | A real directory, not a symlink, at position 0. The Store's directory, resolved through links, must not be the source or under it (`BackingInsideSource`, before anything begins). | [`import/scan.rs`](../../../../engine/crates/layerfs-project/src/import/scan.rs), [`import/source.rs`](../../../../engine/crates/layerfs-project/src/import/source.rs) |
| Order | Directories read in position order, so each parent's children are contiguous and sorted by name bytes. | [`import/scan.rs`](../../../../engine/crates/layerfs-project/src/import/scan.rs) |
| Observe | `symlink_metadata`, never followed; a symlink target is read once, re-stat'ed and kept as bytes. Dangling, external and cyclic links are stored as they are. | [`import/source.rs`](../../../../engine/crates/layerfs-project/src/import/source.rs) |
| Wide directory | At 512 children the buffer is written unpositioned; the backing orders them and `place_wide` positions them a window at a time. A window binds and places its children in set statements, not two statements per child, on both backends ([PostgreSQL](../store/postgresql.md#acquisition), #818 I2a; [SQLite](../store/sqlite.md#acquisition), I2b). | [`import/scan.rs`](../../../../engine/crates/layerfs-project/src/import/scan.rs) |
| Hard links | The backing answers each regular file's canonical position (first path with that device and inode). Later paths bind the same serial and are never constructed; `check_aliases` re-stats them. Equal bytes alone make no alias. | [`import/backing.rs`](../../../../engine/crates/layerfs-project/src/import/backing.rs), [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| Copy counts | Into a sqlite Store on another machine, the caller sends the entries, regular files and bytes its walk counted; the worker counts the staging folder before the add and refuses `Failed` a copy that is short, removing it whole. Hard links are one path per link on both sides (the copy carries the paths, not the link). | [`init/send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs), [`init/staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs), [`init/run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs), [`init/worker.rs`](../../../../control/crates/layerfs-store/src/data/project/init/worker.rs) |
| Copy records | `D`, `W` and `L` write entries; `M` carries a directory's or link's mode and times; `E` is an `M` of a regular file with the hash of the source's stat data (`evidence`), which the copy keeps as the file's access time until Init reads it. An older caller's `M` of a file is read as metadata with no evidence: its copy keeps the copy's own access time, so Init digests that file, and the import is right (slower). A newer caller's `E` is not read by an older worker: a sealed worker of another build is refused at its hello by the bundle hash before anything is sent; a worker with no sealed bundle (a development build) is checked by protocol alone, and protocol 3 is unchanged, so its older code refuses the part `InvalidInput` malformed and the caller discards the copy. | [`project/init/tree.rs`](../../../../control/crates/layerfs-store/src/data/project/init/tree.rs), [`project/init/send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs), [`project/init/staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs), [`route/guest/hello.rs`](../../../../control/crates/layerfs-machine/src/route/guest/hello.rs) |

| Kind | Stored mode | Allowed bits |
| --- | --- | --- |
| Directory | `mode & 0o7777` | `0o1777` |
| Regular file | `mode & 0o7777`, with a 44-byte host evidence stamp (length, mode, mtime, ctime) | `0o777` |
| Symlink | `0o777` | `0o777` |
| Device, FIFO, socket | refused `InvalidInput { Special }` | — |

### Construction

```text
 init_observed                                     InitStep
   check_root, outside_source, acquisition.begin   Scan
   Save #1: scan rows + symlink targets; finish
   Save #2: files (4 workers -> 1 owner),         Files
            logical bytes summed; finish
   reserve_inodes(scope, entries)                  Tree
   Save #3: git indexes, directories, inode table, root
   discard working rows                            Publish
   Save #3 finish; record_new_bindings
   publish genesis and first Branch together
 caller: seal or close                             Seal
```

| Step | Library call | Source |
| --- | --- | --- |
| Files | Content `construct_stream`, one job per host identity | [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| Serials | `reserve_inodes`: one contiguous range, serial = start + position; scope from `scope_for_seed` | [`import/run.rs`](../../../../engine/crates/layerfs-project/src/import/run.rs) |
| Directories, table, root | Content `build_directory`, `empty_directory` (once), `build_table`, `FilesystemRoot::new` | [`import/namespace.rs`](../../../../engine/crates/layerfs-project/src/import/namespace.rs) |
| Logical bytes | Each constructor sums its files' scanned lengths (`stamp.len`, which construction checked equal to the built length); `check_aliases` adds the identity's length for every later path. That is `logical_size` of the built root (length × namespace references, regular files only), with no read of the roots (#818 I1); tests keep `logical_size` as the oracle | [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| Binding hints | Every binding of the new root, 4096 rows per write | [`import/hints.rs`](../../../../engine/crates/layerfs-project/src/import/hints.rs) |
| Genesis and Branch | `initialize_project` creates both in one history write before Init releases its admission | [`import/run.rs`](../../../../engine/crates/layerfs-project/src/import/run.rs), [`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs) |

Three Saves keep each step reading only finished objects. Init adds no
encoder: `layerfs-project` depends only on Content, Storage, History,
Persistence, Bridge and Telemetry, the same libraries a Workspace Commit uses
([`Cargo.toml`](../../../../engine/crates/layerfs-project/Cargo.toml),
[Commit](../commit/README.md)). Each of the three Saves publishes in fenced
flights (`Save::publishing_in_flights`, #818 I3c): one round trip per
publication on PostgreSQL, with the ordinary publication's custody
([Namespace Init's Saves](../store/postgresql.md#captured-save-registration));
SQLite publishes as before.

```text
 owner thread (holds Save and backing)
   backing.jobs --> job feed sync_channel(512) --> workers 1..4
                    construct_stream, stamp checks, deadline
   <-- ImportBatch sync_channel(QUEUE_SLOTS = 32): <= 256 KiB,
       <= 512 objects, <= 512 completions
   Save::accept; complete_files every 4096 roots
```

Init keeps this parallel profile (`INIT_WORKERS` = 4, fixed in source); every
other measured operation uses one construction producer. The constructors'
threads are admitted before the owner feeds a job: one the OS refuses to
start ends the import `WorkerUnavailable` with nothing fed. The owner waits on
batches with a 500 ms timeout only to check the deadline; that is a
readiness wait, not a retry ([`import/batch.rs`](../../../../engine/crates/layerfs-project/src/import/batch.rs)).

### Git index

git keeps the times, inode number, owner and length of every tracked file
beside its object in the index and reads the file again when one of them
differs. The source's numbers never match a mount's, so without this step the
first `git status` in every Workspace reads the whole work tree.

```text
 Scan    a child named .git --> its index, copied to a file without a name;
         in place of its stat data an entry gets the hash of its path, the
         entry before it in that hash's chain and evidence of the stat data
 Files   a constructor finds its file's entry there and, unless git in the
         source would not look at the file, also takes git's name of the
         content (SHA-1 of "blob <length>" and the bytes it reads anyway);
         when that is the entry's object, it notes the file's position and
         time in the entry
 Tree    reserve_inodes --> each copy read once: stat data as a mount shows
         it, checksum --> Save #3
```

| Rule | Why | Source |
| --- | --- | --- |
| An entry is filled only when the file's content is the entry's object: Init compared them, or the source's stat data is the entry's to the nanosecond and older than the index, which is when git there takes the file for unchanged too. Any other entry (another content, a filter such as CRLF or LFS, a later path of a hard link, a link in a wide directory) has no stat data left. | git takes a file for changed whose entry has no length, also with `core.checkStat=minimal`, and compares it itself. A copy of a source, as a SQLite Store in a container imports it, has other inode numbers and change times; each file of it keeps a hash of the source's as its access time (`evidence`), so nothing of a clean repository is digested there either. | [`import/git_index.rs`](../../../../engine/crates/layerfs-project/src/import/git_index.rs) |
| What is filled: the stored modification time as both times, the inode number of the file's serial, the command identity as owner, the length. | The numbers [every route shows](../kernel-routes/README.md); 501:20, but for a SQLite Store on a Mac's own machine, whose Sandboxes run as this user (`CommandUser`). A PostgreSQL Store always writes 501:20: shared from a Mac whose user is not 501:20 it answers correctly, and its first `git status` reads every tracked file, as without this step. | [`import/git_index.rs`](../../../../engine/crates/layerfs-project/src/import/git_index.rs), [`init/sqlite.rs`](../../../../control/crates/layerfs-store/src/data/project/init/sqlite.rs), [`init/postgresql.rs`](../../../../control/crates/layerfs-store/src/data/project/init/postgresql.rs) |
| Not noticed: a file whose bytes are its object, although git's own conversion would now make another object of it (committed with CRLF, a `text` attribute added since). | git compares what its conversion makes of a file, Init the file. In the source git calls it modified, in a mount only once its time changes. | same |
| Found at `.git/index` of any directory, and through a `.git` file with a relative `gitdir` inside the source (a submodule, a linked worktree). | An absolute `gitdir` does not exist in a mount. | same |
| Versions 2, 3 and 4 with SHA-1 names and a right checksum (or none, `index.skipHash`). Paths, objects, flags and extensions stay; a side of an unfinished merge and a submodule's entry stay whole. | Anything else, a split index among it, is imported as it is, and so is an index there is no room or no directory for a copy of: the first `git status` is slow, never wrong. One replaced or written after the scan is refused as any other file is. The copies on disk are bounded: at most 256 MiB of one index and 1 GiB of all copies together; a larger index is imported as it is. `stop` and the Init deadline end a copy or a construction, looked at at least once per 64 KiB window. | [`import/git_index.rs`](../../../../engine/crates/layerfs-project/src/import/git_index.rs) |
| The index keeps its modification time, or moves one second behind the newest file it was filled with, never past the start of Init. | git reads again every file that is not older than its index. | same |
| Not noticed: a file written in place with content of the same length whose old time is then put back. | A mount shows the one stored time as change time too, so nothing that git compares differs. The same holds for every index that a `git status` in a Workspace wrote. | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |

### Seal and install

```text
 SqliteHandles::seal                        install_file  -->  daemon
   sole session (else Busy)                 manifest      Request, Claim
   take the writer lane (Linux and macOS)   <= 65,519 B   Transfer
   wal_checkpoint(TRUNCATE) (busy -> Busy)  per record
   close; no -wal/-shm/-journal remains     "LFSF\x01"    Publish (rename)
   release the writer lane                  Open, check binding
   macOS: release unused allocation
   --> SealedStore{path, profile, ..}       <-- Installed(manifest + daemon
                                                 SQLite version)
```

| Rule | Source |
| --- | --- |
| Seal consumes the sole session after `Save::finish` and publication; it is never called on a live daemon's shared Store. `initialize` then builds a `StoreManifest` and returns a `SealedProject`. The lane is held across the checkpoint, the close and the sidecar check, so an opener waiting for the lane cannot create a `-wal` in the gap and turn a sealed Store into `Refused`. | [`config/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs) |
| Install checks the Normal profile, file kind and length against the manifest, streams `MAX_PLAINTEXT_BYTES` records from one fixed buffer, then the finish marker; it never opens the file as a database. A reply manifest that differs from the sent one plus the daemon's SQLite version is a protocol mismatch. | [`store/install.rs`](../../../../engine/crates/layerfs-project/src/store/install.rs), [`install.rs`](../../../../engine/crates/layerfs-protocol/src/provision/install.rs) |
| On a failure after the request was attempted the caller closes its send side (the fence), unless the failure was a channel error. | [`store/install.rs`](../../../../engine/crates/layerfs-project/src/store/install.rs) |

The receiving side is in [Daemon](../daemon/README.md); the wire records are
in [Bridge](../bridge/README.md).

### Live add

`add_project` opens a writable session on a Store already in use (SQLite
file, or a PostgreSQL schema with the feature), refuses a taken name
(`Exists`), runs the same Init through the Store's admission and writer lane,
publishes the genesis and first Branch together and closes the session. A
failed fork rolls back the new stack. No seal or replacement is needed. On
PostgreSQL the release of the last operation empties the acquisition tables
([`store/live.rs`](../../../../engine/crates/layerfs-project/src/store/live.rs),
[`store/live_open.rs`](../../../../engine/crates/layerfs-project/src/store/live_open.rs),
[`acquisition/cleanup.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/acquisition/cleanup.rs)).

| Route | Store | Seals | Init statistics |
| --- | --- | --- | --- |
| `init` | new SQLite file | yes | `record_init` |
| `create_store` | new SQLite file, no project | yes | none |
| `create_postgresql_store` | new PostgreSQL schema | no | none |
| `add_project` | existing SQLite file or PostgreSQL schema | no | none |

## Invariants

| Rule | Enforced by |
| --- | --- |
| The source is the complete tree; nothing is filtered. | `InitRequest::source` in [`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs); [`complete_root.rs`](../../../../engine/crates/layerfs-project/tests/init/complete_root.rs) |
| Full-root acquisition is explicit: only a `ProjectApi` call runs it; mount and Commit never do. | No production dependency on `layerfs-project` from Workspace, daemon, Store-call or NFS crates (dev-dependencies only); see each [`Cargo.toml`](../../../../engine/crates/layerfs-store-service/Cargo.toml) |
| One encoder: objects come from Content and go through the Storage Save. | [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs), [`import/namespace.rs`](../../../../engine/crates/layerfs-project/src/import/namespace.rs) |
| A SQLite Store must be Normal. | `explicit Normal Store profile required` in [`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs), [`store/live.rs`](../../../../engine/crates/layerfs-project/src/store/live.rs), [`store/install.rs`](../../../../engine/crates/layerfs-project/src/store/install.rs) |
| Symbolic links are stored, never followed. | [`import/source.rs`](../../../../engine/crates/layerfs-project/src/import/source.rs) |
| Each host file identity is constructed once; hard links share its serial. | [`import/backing.rs`](../../../../engine/crates/layerfs-project/src/import/backing.rs), [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| Working rows are removed before the tree Save finishes and before any history is published. | [`import/run.rs`](../../../../engine/crates/layerfs-project/src/import/run.rs) |
| Input-sized state lives in the acquisition backing, and git indexes in a file without a name beside it; resident buffers are fixed windows. No total file, entry or byte cap. | [`import/backing.rs`](../../../../engine/crates/layerfs-project/src/import/backing.rs), [`import/git_index.rs`](../../../../engine/crates/layerfs-project/src/import/git_index.rs); [`namespace_scaling.rs`](../../../../engine/crates/layerfs-project/tests/init/namespace_scaling.rs) |
| git is told that a file is unchanged only when its content was compared or git in the source takes it for unchanged. | [`import/git_index.rs`](../../../../engine/crates/layerfs-project/src/import/git_index.rs); [`git_index.rs`](../../../../engine/crates/layerfs-project/tests/init/git_index.rs) |
| Every backing call, Store write and install send is one attempt; an unknown outcome is kept, never replayed or deleted. | [`import/backing.rs`](../../../../engine/crates/layerfs-project/src/import/backing.rs), [`store/install_outcome.rs`](../../../../engine/crates/layerfs-project/src/store/install_outcome.rs) |

Init opens the Store with the Normal profile (WAL, `synchronous=NORMAL`). Durable
execution is `NOT_RUN — disabled by owner until explicit reauthorization`.

### Native Windows import

The [live Store entry](../../../../engine/crates/layerfs-project/src/store/live.rs)
adds a stable local directory to an existing Normal Store on private NTFS.
The [Windows source](../../../../engine/crates/layerfs-project/src/import/windows.rs)
must be on the same local drive, separate from the Store directory. Keep
the source unchanged until the call returns. No snapshot of a changing
host tree is promised. Check the source before opening the writer and
refuse a missing acquisition schema or an existing operation without
taking its rows.

Empty and populated directories use the same acquisition, bounded scan,
streaming file constructors and namespace builder. Sort siblings by UTF-8
name bytes. Use the backing for wide directories and discard its working
rows before publishing with the live Init holder. A known acquisition
failure uses the same cleanup path as Unix. An uncertain result retains
its operation. Never substitute an empty project for a failed scan.

On Windows import regular files, empty folders, dotfiles and ignored files.
The Windows host supplies the bytes of a Git index unchanged. Unix keeps
its Git index handling. Directories have mode 0755, writable files 0644
and read-only files 0444. Retain modification time and reject pre-epoch
timestamps. Do not copy host ACLs. Reject unsupported names, reparse points
and multiply linked files. Host evidence is local to acquisition, outside
the committed namespace. Direct sealed-tree import and Windows PostgreSQL
import remain unsupported.

The [NTFS tests](../../../../engine/crates/layerfs-project/tests/windows_project.rs)
reopen the public Branch, compare bytes, page through a wide directory,
check foreign acquisition custody and reject linked inputs.
With another holder live, the test also checks that the loss of the
Init's original label still prevents publication.

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Platform | Unix and live local Windows NTFS Store add | [`import/run.rs`](../../../../engine/crates/layerfs-project/src/import/run.rs) |
| Child buffer, job queue | 512 rows (`WINDOW_ROWS`) | [`import/backing.rs`](../../../../engine/crates/layerfs-project/src/import/backing.rs) |
| Backing read / write window | 512 rows, 256 KiB / 4096 rows, 1 MiB | [`contract.rs`](../../../../core/crates/layerfs-storage/src/port/acquisition/contract.rs) |
| Git indexes | The first 4,096 of a source (`INDEXES`), each at most 256 MiB (`INDEX_BYTES`) and all copies at most 1 GiB (`COPIES_BYTES`): on disk a copy of each, in memory 65,536 chain heads (`CHAINS`, 512 KiB, twice while an index is read) and 64 KiB for each stream; an index past that, or one that would pass either bound, is imported as it is. Stop and the Init deadline are checked at least once per 64 KiB read window of a copy or a construction | [`import/git_index.rs`](../../../../engine/crates/layerfs-project/src/import/git_index.rs) |
| One object over `CANONICAL_LIMIT` | `ObjectLimitExceeded` | [`import/batch.rs`](../../../../engine/crates/layerfs-project/src/import/batch.rs) |
| Deadline | `Deadline`; set by the caller | [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs), [`init/worker.rs`](../../../../control/crates/layerfs-store/src/data/project/init/worker.rs) |
| Device, FIFO or socket | `InvalidInput { Special }`, naming its path | [`import/scan.rs`](../../../../engine/crates/layerfs-project/src/import/scan.rs) |
| A name over 255 bytes in UTF-8 (macOS can make one: 200 Chinese characters are 600 bytes); a name with a backslash or not UTF-8 | `InvalidInput { NameLength \| Name }`, naming its path | [`import/error.rs`](../../../../engine/crates/layerfs-project/src/import/error.rs) `check_name`, [`import/scan.rs`](../../../../engine/crates/layerfs-project/src/import/scan.rs) |
| Set-ID or sticky file; mtime nanoseconds out of range | `InvalidInput { Mode \| Mtime }` | [`import/error.rs`](../../../../engine/crates/layerfs-project/src/import/error.rs) |
| Source changed while read (stamp, length or symlink re-stat) | `InvalidInput { Changed }`, no second read | [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| A source entry the host cannot read (permission, gone, a failed read) | `Unreadable { path, error }`; a failure of a working file is `Io` | [`import/scan.rs`](../../../../engine/crates/layerfs-project/src/import/scan.rs), [`import/source.rs`](../../../../engine/crates/layerfs-project/src/import/source.rs), [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| Store inside the source | `BackingInsideSource`, nothing begun | [`import/source.rs`](../../../../engine/crates/layerfs-project/src/import/source.rs) |
| Worker or channel gone; a constructor thread the OS refused to start | `WorkerUnavailable` | [`import/files.rs`](../../../../engine/crates/layerfs-project/src/import/files.rs) |
| Position or serial overflow (`i64::MAX`) | `Capacity` | [`import/namespace.rs`](../../../../engine/crates/layerfs-project/src/import/namespace.rs) |
| Unknown Store, history or backing outcome | `Uncertain { cause, retained }`: record and rows left exactly | [`import/error.rs`](../../../../engine/crates/layerfs-project/src/import/error.rs) |
| Removing working rows failed | `Cleanup { cause, error, retained }`; nothing published | same |
| Add: name taken, no acquisition tables, another add's rows remain | `Exists`, `NoAcquisition`, `Busy` | [`store/live.rs`](../../../../engine/crates/layerfs-project/src/store/live.rs) |
| Seal with the session still shared, or checkpoint busy | `Busy` | [`config/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`lifecycle/seal.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/seal.rs) |
| PostgreSQL schema exists; feature off | `Refused { "schema exists" }`; `BackendUnavailable` | [`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs) |
| Init, add or install failed | `InitFailure`, `AddFailure`, `InstallFailure` (phase, attempted, accepted, acknowledged): the output file and anything acknowledged are kept | [`store/init.rs`](../../../../engine/crates/layerfs-project/src/store/init.rs), [`store/install_outcome.rs`](../../../../engine/crates/layerfs-project/src/store/install_outcome.rs) |

While retained working rows remain, a later add into that Store is `Busy`.
The acquisition port offers `abandoned` and `discard_abandoned` for rows of
a fenced owner; no product caller uses them.

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`sqlite.rs`](../../../../engine/crates/layerfs-project/tests/init/sqlite.rs) | `cargo +1.85.1 test --locked -p layerfs-project --test init sqlite` | macOS or Linux (elsewhere only the refusal test) | Normal Init matches the in-memory root, passes the namespace oracle, leaves no working rows; refusals for missing acquisition tables and a Store inside the source. |
| [`complete_root.rs`](../../../../engine/crates/layerfs-project/tests/init/complete_root.rs) | `cargo +1.85.1 test --locked -p layerfs-project --test init complete_root` | Unix; the SQLite-backed case macOS only | `.git`, ignored files, `node_modules`, caches, outputs, hard links and symlink targets imported exactly. |
| [`git_index.rs`](../../../../engine/crates/layerfs-project/tests/init/git_index.rs) | `cargo +1.85.1 test --locked -p layerfs-project --test init git_index` | Unix | Entries, checksum and time of an imported git index in versions 2 to 4; what is compared and what is taken over; entries that share a chain; submodules and worktrees; a file that is no whole index, or cannot be copied, stays as it is. |
| [`custody.rs`](../../../../engine/crates/layerfs-project/tests/acquisition/custody.rs) | `cargo +1.85.1 test --locked -p layerfs-project --test acquisition custody` | Unix | Backing placement refusal, cleanup before publish, untouched rows on an unknown outcome, a git index replaced after the scan, and source entries that are refused, unreadable or gone, by their path. |
| [Native SQLite acquisition](../../../../engine/crates/layerfs-persistence/tests/acquisition/main.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test acquisition -- --ignored` | Windows with a fresh [private NTFS root](../../../../engine/crates/layerfs-persistence/tests/acquisition/ntfs.rs) in `LAYERFS_TEST_NTFS_ROOT` | Normal Store batching, typed reads, alias and placement failures and bounded disposal. Test inputs are acquisition rows. They do not establish host file identity, source import or Workspace removal. The operator owns the retained test directory. |
| [SQLite placement](../../../../engine/crates/layerfs-persistence/tests/acquisition/placement.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test acquisition placement::sqlite_` | Windows with private NTFS temporary storage | With Normal selected explicitly, compare batched placement with single-row answers and check primary key probes. |
| [`threads.rs`](../../../../api/crates/layerfs-api/tests/project_init/threads.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test project_init thread_limit` | Linux, non-root (`prlimit`; `NOT_RUN` elsewhere) | An import whose first constructor thread the OS refused to start is refused `Project(WorkerUnavailable)`; the same folder is imported once threads are admitted. |
| [`namespace_scaling.rs`](../../../../engine/crates/layerfs-project/tests/init/namespace_scaling.rs) | `cargo +1.85.1 test --locked -p layerfs-project --test init namespace_scaling` | Unix | Backed counts grow with the tree while buffers and windows stay fixed. |
| [`postgresql.rs`](../../../../engine/crates/layerfs-project/tests/init/postgresql.rs) | `cargo +1.85.1 test --locked -p layerfs-project --test init postgresql` | Unix with `LAYERFS_TEST_POSTGRES_URL`; otherwise it reports NOT_RUN | The same folder in SQLite and PostgreSQL gives the same root and no leftover acquisition rows. |
| [`verify_namespace.rs`](../../../../engine/crates/layerfs-project/examples/verify_namespace.rs) | `cargo +1.85.1 run --locked -p layerfs-project --example verify_namespace -- <store> <unused> <root-hex> <stack-hex> <manifest.tsv> <manifest-sha256> normal` | macOS or Linux; `LAYERFS_HISTORY_CURSOR_KEY` (hex) | Independent check of a Store's genesis root against a manifest; it skips `.git` index `index` paths in its sampled content check and its metadata check (Init rewrites them), while their path, kind and count still compare; seals the Store at the end. Pass `normal` explicitly: an omitted profile selects the pre-existing `durable` default, which the owner's policy forbids running. |
