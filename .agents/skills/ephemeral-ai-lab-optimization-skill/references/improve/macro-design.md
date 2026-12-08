# Macro design: choose the data model that sets the cost

Use this when you are about to design or redesign a data structure, storage format or I/O
path for performance, or must decide whether a slow path needs a new design, not a local fix.

**In short**

- Derive the design from the dominant workload. List its requirements, find each failure's
  root cause in the data model, and fix the model, not the symptom.
- Choose the unit of change and the unit of identity first. Together they decide whether an
  operation costs O(change) or O(tree, file or history).
- Name by stable identity (a never-reused number, a content hash), not by location. Renames,
  dedupe and merges then cost what they name.
- Make a new version by sharing structure (path copying, renumbering), never by copying.
  Bound depth by construction, not by compacting later.
- Keep the serial section to an O(1) publish, bound every buffer by a window, and move
  reclamation off the reply path with a cap on the debt.
- Ship every design with its give-up table. Speed with an unpublished give-up is a hidden trade-off.

Terms: **Workspace** = a mounted writable view for one agent call; **overlay** = its private
SQLite file of changes; **Store** = the one database of committed history; **Commit** = a
saved new root; **Branch** = a line of Commits; **publication lane** = the short serial
section where a Commit publishes.

## Macro vs micro

**Macro** design decides which costs are O(change) and which are O(tree, file, history),
and what is traded on purpose. **Micro** work removes amplification and constant factors
inside that model ([micro-optimizations](micro-optimizations.md)). Micro cannot fix a macro
cost: no constant factor turns "copy the 24 MiB file on every call" into a cost that
follows a 40-byte edit.

Build architecture instead of tweaking when you see one of these signals:

| Signal | LayerFS example |
| --- | --- |
| The same micro fix is needed at many sites | A first version set an "overlay written" flag at 11 call sites, where one missed site would hide written rows; the rework sets it once in the write hook, restored on rollback ([#1014](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1014), [#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042)) |
| Cost grows with tree, file or history size where a design could make it constant or depth-bound | overlayfs copies the whole file on every call's first write, and each lookup walks one more layer per call |
| A cap is needed to keep it fast | Docker refuses more than 128 lower layers, and only a squash that copies the whole tree gets the pile down |
| Correctness fights speed in the local fix | overlayfs's `redirect_dir` avoids copying on rename, but the lower may then not change even offline, and the redirect is a path again |
| Foreground work is not owed to the caller | The first create after a large Commit waited for one reclaim step per 32 KiB until reclaim moved to a background thread ([lifetimes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/lifetimes.md)) |
| A remote backend turns calls into waits | `fs.stat` at depth 7 took 73 round trips, 918 ms at +10 ms network (*measured*, [costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md) #13) |
| Memory grows with the data, not a window | GC mark held its tables in memory and peaked at 1.73 GB; sorted temp files and bounded lists took it to 187 MB (*measured*, [SQLite Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/sqlite.md)) |
| A counter win does not move wall time | The empty-overlay flag removed overlay reads, yet cold `stat` of 100k files was 13.751 s before and 14.034 s after (*measured*, [#1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042)): the Store read dominated |

## Derive the design from the workload

1. **State the dominant workload** in one sentence, with its rate. LayerFS: one Workspace
   per agent Bash call (mount, run, commit, unmount), thousands of calls an hour.
2. **List its requirements**, each phrased as "cost follows X, not Y".
3. **Play the workload on the incumbent design** and write what fails at each requirement.
4. **Find the root cause in the data model**: the unit of change, the unit of identity, how
   history is kept. Several failures usually share one cause.
5. **Change the model at that cause**, then re-cost every operation and write the give-ups.

The worked example, from *Math Zen, "Why LayerFS Has Its Own Overlay"* (overlayfs numbers
are *modelled* from its documentation and source, not run):

| Requirement | What fails on overlayfs | Root cause in its model | LayerFS's change |
| --- | --- | --- | --- |
| Instant mount, whatever the tree size | A commit this machine lacks is extracted whole first: 311,881,728 B | A layer is a local directory, not a reference to stored objects | Base = stored trees read on demand; mount copies a template |
| Commit cost follows the change | A 40-byte edit archives a 24 MiB layer, container paused | Unit of change is the whole file; no commit, only a tar | Rows per changed cell; path-copied commit |
| Depth does not grow with history | Lookup walks L + 1 layers; call 131 refused at 128 | History is a stack of path-addressed trees sharing nothing | History is a tree of roots sharing pages; at most 3 layers |
| Renames cost what they name | `mv src lib` copies 1,000 files | Directories are addressed by path | Names point at serials |
| Cheap to throw away | Plates kept as history hold about 3.5 GB by call 130 | Whole-file copies, kept once per layer | One overlay file per call, deleted at unmount |
| Start from the latest commit | Another agent's layer cannot be stacked; files match only by path | No identity across layers but the path | Three-way merge by serial |

Three causes explain six failures. Fixing symptoms (cache the extraction, squash every N
calls, add `redirect_dir`) would have kept every cause.

## The designs

### 1. Shared Base, private overlay per call

- **Problem:** every call mounts, writes a little, commits and is discarded; mount and lookup
  must not grow with the tree or history.
- **Design:** the Base is a committed root of hash-named B+ trees in the Store, read page by page
  through one daemon cache keyed by page hash. The overlay holds only changed rows. It is copied
  at mount from a template built before readiness, keeps no journal on disk, never syncs, and is
  deleted at unmount. Keys end in the generation number, so "newest visible row" is one seek. A
  new seal is refused while another page is sealed or folding back, so a lookup asks at most two
  local pages and the Base.
- **Before → after:** mount O(L) plus O(T) extraction → copy a 77,824-byte template (*modelled*)
  and check one root record, O(1) in files and history (structural; no mount timing exists).
  Lookup of an unchanged name L + 1 layers → O(log R + h), at most 3 layers. A name seek took
  1.02–1.61 µs from 1,000 to 1,000,000 rows (*measured on a model* of the schema). Space by call
  200: 5.30 GB vs 10.9 MB (*modelled*).
- **Gives up:** each mount has its own kernel page cache; only the 64 MiB daemon object cache is
  shared. A daemon admits 16 Workspaces by default. An overlay file never shrinks until unmount.
  Uncommitted changes have no crash durability, and none is claimed.
- **Lesson:** give state that dies with the unit of work its own container, weakest durability,
  built from a template. Bound layers by refusing a new one until the old folds; never let depth
  grow and compact it later.

### 2. Names point at stable serials

- **Problem:** with path identity, renaming a directory moves everything under it, and a deleted
  name's marker stays in every later layer.
- **Design:** every file has a never-reused 63-bit serial, handed out in ranges of 1,024. A name
  row maps (parent serial, name, generation) to a serial, or to nothing (a whiteout). A directory
  row carries `entries` and `subdirs` counts, updated in the same transaction as the names. The
  commit applies whiteouts as removed bindings, so the Base holds none. `st_ino` (serial plus
  one) survives rename, commit and remount. Listing is an ordered merge of at most three sorted
  lists in windows of 1,024, keeping nothing between windows.
- **Before → after:** `mv src lib` (1,000 files) 29,257,728 B copied (*modelled*) → 3 rows for
  any m. `rmdir` emptiness O(n log n) merged listing → one count. Lookup of a name removed at
  call 3, at call 130: 128 layers → O(log R + h). Listing memory O(n) while open → at most 3 ×
  1,024 rows.
- **Gives up:** the committed format has no `subdirs`, so the first change in a Base directory
  lists it once and remembers the count (16,384 per daemon). A move to another parent walks up to
  256 links to rule out a cycle. `rm -r` stays O(m): 2m + 3 rows (203 for 100 files). A merge can
  retire a serial, which then answers `ESTALE`.
- **Lesson:** route names through a stable identity number, so a rename costs the names touched,
  not the subtree. Keep derived counts on the row that changes them.

### 3. Cells, masks, pieces and the shrink staircase

- **Problem:** the unit of change was the whole file, copied up again on every call.
- **Design:** bytes live in 4 KiB cells. A partly written cell carries a 512-byte validity mask,
  so a written zero differs from a hole. Dense runs of up to 32 KiB never cross a 32 KiB slot, so
  "who holds this byte" is one search. A piece points at committed bytes instead of copying them.
  A per-layer cutoff makes bytes past a shrink read as zero. A truncate raises an epoch and adds
  one step to a monotone staircase, visiting no row; stale rows are reclaimed later.
- **Before → after:** a 40-byte edit in a 24 MiB file: 25,165,824 B copied on every call
  (3,196,059,648 B by call 130, *modelled*) → one 1,269-byte row, at most 4,608 B, no Base read.
  Truncate O(F) → O(log R + log P + log h · log S + 32 KiB); one step stales a million rows. A
  full 24 MiB rewrite stores O(d · 32 KiB) for d changed chunks.
- **Gives up:** every write is a daemon round trip of at most 128 KiB, committed as a small
  transaction, not a kernel-speed write. A read composes up to two layers and the Base. Matching
  against committed chunks is skipped for writes under 8 KiB and files under 128 KiB, and stops
  after 1 MiB unmatched: CPU not spent where dedupe would not pay. A file saved by rename-over is
  all new cells. Stale rows hold disk until maintenance.
- **Lesson:** pick the smallest unit that still matches the change. Use a mask to tell holes from
  written zeros. Invalidate in bulk with an epoch and a monotone step, not by visiting rows.

### 4. Capture by renumbering

- **Problem:** a Commit needs a frozen set of changes while background jobs keep writing.
- **Design:** every row carries a generation. A seal flips three integers in memory: sealed ←
  live, live ← live + 1. A second, generation-first index lets the Commit read the sealed page in
  key order, 1,024 rows at a time. The seal waits only for reply tickets already out (at most 2
  through FUSE). While it waits, later writes wait before taking effect, so the set can only
  shrink: a readiness wait, not a retry. Two counters answer "anything to commit?".
- **Before → after:** seal O(U) tar (25,165,824 B per call that edits the file, 3,225,321,472 B
  by call 130, *modelled*) → 0 SQL statements at 10 or 100,000 rows (*modelled*). "Anything to
  commit?" O(E) walk → O(1).
- **Gives up:** every read checks a visibility window. Old generations hold disk until retired,
  in steps of at most 14 cells or 64 rows after the Commit answers. A failed Commit folds back
  one row per step (3n + 2 steps for n one-cell files, *modelled*). Bytes still in the kernel
  page cache are outside the seal.
- **Lesson:** snapshot by renumbering versioned rows, not by copying. Bound a wait by stopping
  new entrants at a frontier, never by polling or retrying.

### 5. Commit by path copying, publish by compare-and-set, merge by serial

- **Problem:** a commit must cost the change and must not deepen history, while other agents
  commit to the same Branch.
- **Design:** new pages only on the paths to the changes; every other child is kept unread. One
  producer thread streams objects through a bounded queue (32 messages, batches of at most 256
  KiB or 512 objects) to the committing thread's single save. Everything that grows with the
  Commit runs before the lane. Inside it: re-read the head, then one transaction ending in an
  `UPDATE ... WHERE head = :expected`. If the head moved, merge three ways by serial; an in-lane
  merge is capped at 1,024 changed serials, else nothing is published. Outcomes are success,
  definite failure (fold back) or uncertain (keep everything, resolve with one head read).
  Nothing is resent.
- **Before → after:** commit O(U) plus one more plate → O(s · h + Σ(log E + k) + F), the same at
  every call. Call 1's edit is 11 objects, 3 of 707 inode pages, at most 54,761 B against
  Docker's 25,165,824 (*modelled upper bound*). Merge: extract a 311,881,728 B tree → O((c_o+c)
  log M) with at most 8 MiB memory; agent B's merge wrote 3 pages, at most 24,692 B. By call 130:
  7,067,991 B stored vs 3,225,321,472 B archived (*modelled*).
- **Gives up:** fixed path overhead: a new 4 KiB file costs 36,909 B against 4,096 B (*modelled
  upper bound*, before compression). Concurrent Commits serialize on the lane. One producer was
  1.50–1.65× slower on dedup/CDC construction than parallel workers (*measured*, accepted, [0.1.6
  waivers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/release-notes/0.1.6/waivers.md)). A merged install holds writes and
  can refuse with `LiveConflict`.
- **Lesson:** persistent trees make a commit O(change × depth) and keep history one root deep.
  Put only the O(1) publish in the serial section, and anything that grows with tree, history or
  Branch count inside it is a defect.

### 6. Cheapest answer first: CAS, CDC and delta

- **Problem:** a save should store about what changed, and identical bytes only once.
- **Design:** a pipeline of filters, cheapest first. Cut files of 128 KiB or more by content into
  8–32 KiB chunks; keep smaller files whole. Name each by hash, and ask the index first: a known
  name costs nothing. Take a delta base from events the filesystem saw (the same place in an
  edited file, the file a rename replaced, the same path), not from a search. Compress, then try
  one delta, kept only if strictly smaller. Append to packs.
- **Before → after** (six-save notes model, *modelled*): a revised chapter 54,884 B whole →
  14,418 B chunked → 506 B with deltas; a backup copy 0 B by names alone. Fixed 16 KiB cuts would
  make 11 of 11 pieces new after an insert, against CDC's 1 of 10. *Measured*: an insert near the
  start of a 1 MiB file 37,029 → 3,941 B; recording renames took a git workload 1,463,988 →
  297,095 B; rename-saves 808,429 → 436,551 B once the base was the previous version
  (layerfs-project#88).
- **Gives up:** chunks of brand-new data compress worse: 65,914 B against 55,170 B whole, about a
  fifth more (*modelled*). One delta try is not the best possible delta, but it runs on every
  save. Bookkeeping, not content, dominates growth: 2,990 B per commit, 1,957 of it trees and
  directories (*measured*, 500 commits of a 9,404-file project).
- **Lesson:** stack filters from cheap to expensive and stop at the first that answers. Get hints
  from events you already observe instead of searching for similarity.

### 7. Identity by content, separate from representation

- **Problem:** storage tactics (compression, deltas, pack moves) must change freely without
  breaking references, caches or dedupe.
- **Design:** the label is BLAKE3 over a fixed tag, an envelope, a role marker and the bytes,
  with strict decoding: exactly one spelling, so one value cannot get two labels. The box (raw,
  compressed or prefix delta) is never hashed. The reader re-hashes what it rebuilt and trusts
  only the label. Delta chains are capped in steps and in rebuilt bytes: 16 steps and 512 KiB for
  whole files, 8 and 256 KiB for chunks.
- **Before → after:** saving a known label is one index lookup with no read-back. Reading back
  reused pieces at save had cost 50,183 read-backs and 396 MB read in one profiled run
  (*measured*). A chain read is bounded at 4 × or 2 × the 128 KiB cutoff, whatever the history.
- **Gives up:** restarting a full chain from its oldest piece cut pack bytes 2,585,612 →
  1,201,562 (−53.5 %) and made the average read rebuild 212,662 → 260,555 B (+22.5 %)
  (*measured*,
  layerfs-project#89): disk
  traded for read work, with both numbers published. Every read re-hashes, O(n). Edited files can
  give equal bytes two labels (a 234,915-byte file did), so "same content?" walks both trees.
- **Lesson:** separate identity from representation, so the box can be re-chosen for space or
  speed without invalidating anything. Cap chains in the unit that actually costs.

### 8. Large files as counted trees (ropes)

- **Problem:** an edit in the middle of a large file must not cost the file.
- **Design:** a large file is a B+ tree (fan-out 64–128) of slices (chunk name, offset, length),
  each page holding the byte count under each child. Find byte i by subtracting counts on the way
  down. An edit slices the edge chunks, chunks only the new bytes and path-copies the pages
  above. A save first compares; an unchanged save writes nothing.
- **Before → after:** a 40-byte change from 8 MiB to 1 GiB (128× larger) reads 4 → 7 pages and
  writes 5 → 9 (*modelled*); the 24 MiB test edit reads 4 pages and writes 5 (test count). The
  tree costs 40 B per piece, 0.2 % of the file. Height grows one level per ~128× size.
- **Gives up:** a root depends on history (kept slices), so equal bytes may have different roots.
  A save by rename-over is not an edit: it re-chunks the whole file, O(n), rescued only by dedupe
  and the rename hint.
- **Lesson:** content-defined pieces plus a counted tree turn an edit in the middle from O(file)
  into O(log file + change). Compare first, so a no-op save is free.

## Rules that every design above follows

- **Bounded windows, not totals:** 1,024-row pages, 128 KiB read windows, a 32-message queue,
  64 records per job, 8 MiB of merge memory before spilling. Past a window the work goes on;
  it is never refused ([hidden constraints](../prove/hidden-constraints.md)).
- **One lock, one short job:** an overlay job never waits on the Store while holding the overlay;
  it returns what it needs and writes nothing, the page is fetched outside, and the job runs
  again over the rows current then.
- **Deferred, bounded reclamation:** one thread reclaims one step at a time, foreground first; a
  writer helps only past 8 MiB owed, at most 16 steps ([lifetimes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/lifetimes.md)).

## Publish what the design gives up

Rule: **every design ships with a give-up table**: where the incumbent wins, what the design
does not support, and its fixed overhead for tiny inputs. A speedup whose give-ups are not
on the table is a hidden trade-off. LayerFS's own, from *Math Zen, "Why LayerFS Has Its Own Overlay"*:

| Give-up | Size | Label |
| --- | --- | --- |
| Kernel-speed writes: every request is a daemon round trip of at most 128 KiB | fio vs libfuse passthrough: 0.31× sequential writes, 0.40× random writes, 0.81× sequential reads | *measured*, release 1.0.0 only; 2.0 and overlayfs not in the run |
| One page cache for all mounts | each mount has its own; Workspaces share a 64 MiB object cache | design |
| The whole of POSIX: ownership, xattrs and ACLs, special files, real `statfs`, separate times | 76 % of overlayfs's POSIX test passes kept | *measured*, release 1.0.0 |
| Fixed overhead for tiny changes | a new 4 KiB file: 36,909 B vs 4,096 B | *modelled upper bound* |
| Fresh data in chunks | about a fifth more bytes than one whole file | *modelled* |
| Delta chains cost reads | +22.5 % rebuilt bytes per read for −53.5 % pack bytes | *measured* |

The overhead rows are where a free win stops and the owner decides
([auditing a speedup](../prove/auditing-a-speedup.md)).

## Design-review checklist

- [ ] Workload, rate and requirements ("cost follows X, not Y") are written down; each
      failing requirement names a root cause in the data model that the design changes.
- [ ] Every operation is costed with named sizes, worst case, at two sizes of the
      dimension that should not matter (tree, file, history, call number).
- [ ] Identity is stable, apart from location and representation; new versions share
      structure; depth is bounded by a rule, not by later compaction.
- [ ] The serial section holds only an O(1) publish; nothing in it grows with tree,
      history or Branch count; no lock is held across remote I/O.
- [ ] Every buffer is bounded by a window (work continues past it); reclamation runs after
      the reply, with a bound on the debt a writer leaves.
- [ ] The give-up table lists where the incumbent wins, unsupported features and the
      tiny-input overhead, each number labelled.

## Sources

Math Zen (mathzen.me), LayerFS chapters: *"Why LayerFS Has Its Own Overlay: LayerFS and
overlayfs"*, *"The Workspace View: Base and Overlay in LayerFS"*, *"Names Without Copy-Up:
Serials, Whiteouts and Renames in LayerFS"*, *"Bytes in the Overlay: Cells, Pieces and
Fall-Through in LayerFS"*, *"Capture: Sealing the Overlay While Writes Go On in LayerFS"*,
*"Commit, Merge and Install, Seen From the Workspace in LayerFS"*, *"CAS, CDC and Delta
Encoding Together in LayerFS"*, *"Files as Ropes and Trees in LayerFS"*, *"Canonical
Identity and Physical Representation in LayerFS"*.

Repository: [overlay](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/README.md),
[overlay lifetimes](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/overlay/lifetimes.md),
[Commit construction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/commit/construction.md),
[CAS/CDC/delta handbook](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/cas_cdc_deltaencoding_handbook.md),
[costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md),
[SQLite Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/sqlite.md),
[0.1.6 waivers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/release-notes/0.1.6/waivers.md).
Issues and PRs: [layerfs PR #1014](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1014), [layerfs PR #1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042),
layerfs-project#88,
layerfs-project#89.
