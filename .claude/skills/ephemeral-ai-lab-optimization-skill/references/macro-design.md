# Macro design: choose the data model that sets the cost

Use this when designing or redesigning a data structure, storage layout, or I/O architecture — or when deciding whether a slow path needs a model change instead of local fixes.

## 1. When a micro problem is really macro

Micro work removes amplification and constant factors inside an existing model ([micro-optimizations.md](micro-optimizations.md)). It cannot turn `O(file)` copy-up into `O(change)`. Switch to macro design when you see:

| Signal | LayerFS example |
| --- | --- |
| Same fix needed at many call sites | Setting an "overlay written" flag at 11 sites risked missed writes; moved to one write hook restored on rollback (`PR #1014`, `#1042`) |
| Cost grows with tree, file, or history size instead of change | overlayfs copies whole files on first write and walks `L + 1` layers per lookup |
| Speed requires a cap | Docker caps at 128 lower layers; only whole-tree squash shrinks the stack |
| Correctness fights speed in local fixes | `redirect_dir` avoids copy on rename, but forbids offline lower changes and reintroduces path identity |
| Foreground waits on work not owed to caller | First create after a large Commit waited on reclaim steps until reclaim moved to a background thread |
| Remote backend turns calls into waits | `fs.stat` at depth 7 cost 73 round trips (918 ms at +10 ms, measured) |
| Memory grows with data, not a window | GC mark peaked at 1.73 GB in memory; sorted temp files + bounded lists cut it to 187 MB (measured) |
| Counter wins do not move wall time | Removing 10k overlay SQL statements left cold 100k-file `find` at 13.75 s → 14.03 s (Store reads dominated, `PR #1042`) |

## 2. Derive the design from the workload

1. **State the dominant workload and rate** in one sentence (LayerFS: one Workspace per agent call — mount, run, commit, unmount — thousands/hour).
2. **List requirements as "cost follows X, not Y".**
3. **Trace the incumbent design** on that workload and record each failure.
4. **Find the data-model root causes** (unit of change, unit of identity, history layout). Several failures usually share one cause.
5. **Change the model at the root causes**, re-cost every operation at worst-case sizes, and publish a **give-up table**.

### Worked derivation: overlayfs vs LayerFS (*modelled* from docs/source)

| Requirement | Incumbent failure (overlayfs) | Root cause | LayerFS model change |
| --- | --- | --- | --- |
| Instant mount, any tree size | Missing commit extracted whole (312 MB) | Layer = local directory, not stored object ref | Base = stored B+ trees on demand; mount copies 78 KiB template |
| Commit follows change | 40 B edit archives 24 MiB layer, paused | Unit of change = whole file; tar-only commit | 4 KiB cells/rows; path-copied persistent trees |
| Depth independent of history | Lookup walks `L + 1` layers; call 131 refused | Stack of path-addressed trees sharing nothing | Tree of roots sharing pages; ≤ 3 layers |
| Renames cost what they name | `mv src lib` copies 1,000 files | Path-addressed directories | Names point at never-reused serials |
| Cheap disposal | Kept plates reach ~3.5 GB by call 130 | Whole-file copies per layer | Private unsynced overlay deleted at unmount |
| Start from latest commit | Cannot stack another agent's layer | Path-only identity | Three-way merge by serial |

Three root causes explained six failures. Symptom fixes (caching extraction, periodic squashing, `redirect_dir`) would have preserved all three.

## 3. Eight reusable architectural patterns

### 1. Shared immutable Base + private ephemeral overlay
- **Design:** Base = committed hash-named B+ trees read on demand through one shared daemon cache (64 MiB). Overlay = private SQLite file copied from a prebuilt template, no disk journal, never synced, deleted at unmount. Keys end with generation number so newest visible row is one seek. Refusing a new seal while another is sealed/folding caps lookup depth at ≤ 3 layers (2 local + Base).
- **Effect:** Mount `O(L + T)` → copy 77,824 B template (`O(1)`, *modelled*). Lookup `L + 1` layers → `O(log R + h)` (name seek 1.02–1.61 µs from 1k–1M rows, *measured on schema model*). Space by call 200: 5.30 GB → 10.9 MB (*modelled*).
- **Gives up:** Separate kernel page cache per mount; overlay file never shrinks before unmount; uncommitted changes have no crash durability.
- **Lesson:** Give ephemeral per-call state its own disposable container with weakest durability; bound depth by construction, not later compaction.

### 2. Route names through stable serials
- **Design:** Never-reused 63-bit serials (allocated in 1,024-serial ranges). Name rows map `(parent_serial, name, gen)` → serial or whiteout; commits materialize whiteouts as removals so Base holds none. Directory rows maintain `entries`/`subdirs` counts in the same transaction. `st_ino` survives rename/commit/remount. Directory listing merges ≤ 3 sorted streams in 1,024-row windows.
- **Effect:** `mv src lib` (1k files): 29.3 MB copied (*modelled*) → 3 rows. `rmdir` emptiness: `O(n log n)` merge → `O(1)` count. Listing memory: `O(n)` → ≤ 3 × 1,024 rows.
- **Gives up:** First mutation in a Base dir lists it once for `subdirs` (16,384-entry daemon cache); cross-parent move walks ≤ 256 links for cycle check; `rm -r` stays `O(m)` (`2m + 3` rows); merges can retire a serial (`ESTALE`).
- **Lesson:** Separate identity from path so renames touch only names; maintain derived counts on the mutating row.

### 3. Smallest unit of change: cells, masks, pieces, and shrink staircase
- **Design:** 4 KiB cells with a 512 B validity mask distinguishing written zeros from holes. Dense runs ≤ 32 KiB never cross 32 KiB slots (single seek). Pieces point at committed bytes without copying. Truncate bumps an epoch and appends one step to a monotone staircase without visiting rows; stale rows reclaim lazily.
- **Effect:** 40 B edit in 24 MiB file: 25.2 MB copy-up/call (*modelled*) → one ≤ 4,608 B row, zero Base read. Truncate `O(F)` → `O(log R + log P + log h·log S + 32 KiB)`.
- **Gives up:** Every write is a ≤ 128 KiB daemon round trip; reads compose ≤ 2 layers + Base; chunk matching skipped for writes < 8 KiB / files < 128 KiB and stops after 1 MiB unmatched; rename-over creates new cells; stale rows occupy disk until reclaimed.
- **Lesson:** Match unit of change to edit granularity; use masks for sparse/zero fidelity; invalidate in bulk with epochs instead of row walks.

### 4. Snapshot by renumbering (capture without copy)
- **Design:** Every row carries a generation. Seal flips integers in memory (`sealed ← live`, `live ← live + 1`) after waiting only for already-issued reply tickets (≤ 2 via FUSE); later writes pause at the frontier so the wait strictly shrinks (readiness wait, not retry). A generation-first index streams sealed rows in 1,024-row pages; two counters answer "dirty?" in `O(1)`.
- **Effect:** Seal `O(U)` tar → 0 SQL statements at 10 or 100k rows (*modelled*); "dirty?" `O(E)` → `O(1)`.
- **Gives up:** Visibility-window check on reads; old generations hold disk until background retirement; failed Commit folds back step-by-step; dirty kernel writeback pages sit outside the seal.
- **Lesson:** Snapshot versioned rows by bumping an epoch; bound waits by gating new entrants at a frontier, never polling or retrying.

### 5. Persistent path-copying + `O(1)` CAS publish + merge by serial
- **Design:** Rewrite only B+ tree pages along paths to changed items; leave untouched subtrees unread. One producer streams batches (queue of 32, ≤ 256 KiB / 512 objects) to the committing thread's single Save before the serial publication lane. Inside the lane: re-read head, optional 3-way merge by serial (capped at 1,024 changed serials), and one `UPDATE ... WHERE head = :expected`. Outcomes are success, definite failure (fold back), or uncertain (resolve with one head read; never resend).
- **Effect:** Commit `O(U)` → `O(change × depth)` (1-file edit: 11 objects, ≤ 54.8 KiB vs 25.2 MB tar; by call 130: 7.1 MB stored vs 3.23 GB archived, *modelled*). Merge uses ≤ 8 MiB memory.
- **Gives up:** Fixed path overhead (new 4 KiB file = 36,909 B uncompressed upper bound); writers serialize on the lane; 1 producer is 1.50–1.65× slower on construction than parallel workers (*measured*, accepted); merged install can return `LiveConflict`.
- **Lesson:** Persistent trees make commit `O(change × depth)` with constant history depth; anything inside the serial section that grows with tree, history, or branch count is a defect.

### 6. Cheapest filter first: CAS + CDC + event-driven delta
- **Design:** Pipeline filters cheapest-first: keep files < 128 KiB whole; content-chunk ≥ 128 KiB files into 8–32 KiB chunks; hash-lookup index first (known hash = 0 bytes written); take delta base from observed FS events (same offset/file/renamed target), never similarity search; compress, try 1 delta, keep only if strictly smaller (a tie adds a read dependency for nothing).
- **Effect:** Insert near start of 1 MiB file: 37,029 → 3,941 B (*measured*); git workload with rename hints: 1.46 MB → 297 KB (*measured*, `layerfs-project#88`).
- **Gives up:** Fresh chunked data compresses ~20% worse than whole-file (*modelled*); single delta try is not globally optimal; tree/dir metadata dominates small-commit growth (2,990 B/commit on a 9,404-file repo, *measured*).
- **Lesson:** Stack filters cheap-to-expensive and stop at the first hit; capture hints from events you already observe.

### 7. Content identity separate from physical representation
- **Design:** Canonical BLAKE3 hash over fixed domain tag + strict canonical encoding (one spelling per value), never over the storage box (raw/compressed/delta). Reader re-hashes rebuilt bytes and trusts only the label. Delta chains are capped in both steps and rebuilt bytes (16 steps / 512 KiB whole files; 8 / 256 KiB chunks).
- **Effect:** Known-label saves skip read-back (removing 50,183 read-backs / 396 MB in one profiled run, *measured*); read work stays bounded regardless of history length.
- **Gives up:** Re-hashing on every read (`O(n)`); chain restart traded +22.5% rebuilt bytes/read for −53.5% pack bytes (*measured*, `layerfs-project#89`); edited files with identical bytes can have distinct tree roots.
- **Lesson:** Decouple identity from representation so storage layout can evolve without invalidating references; cap chains in the unit that actually costs (bytes + steps).

### 8. Large files as counted trees (ropes)
- **Design:** B+ tree (fan-out 64–128) of `(chunk, offset, len)` slices with subtree byte counts per child. Seek byte `i` by subtracting counts; edit by slicing edge chunks, re-chunking only new bytes, and path-copying ancestors. Compare first so unchanged saves write nothing.
- **Effect:** 40 B edit across 8 MiB → 1 GiB (128× file size): 4 → 7 pages read, 5 → 9 written (*modelled*); tree metadata ~0.2% of file.
- **Gives up:** Root depends on edit history; rename-over re-chunks `O(n)` (mitigated by dedupe + rename hint).
- **Lesson:** Counted trees + CDC turn mid-file edits from `O(file)` to `O(log file + change)`.

## 4. Structural invariants across every design

- **Bounded windows, never totals:** fixed pages (1,024 rows), transfer windows (128 KiB), queues (32), spill thresholds (8 MiB). Past the window, work continues ([hidden-constraints.md](hidden-constraints.md)).
- **One lock, one short job:** never hold a local lock across Store/remote I/O; return "needs X", fetch outside, re-run over current state ([concurrency.md](concurrency.md)).
- **Deferred, bounded reclamation:** run cleanup off the reply path, foreground first; writer helps only past a debt ceiling (8 MiB, ≤ 16 steps).

## 5. Mandatory give-up table

Every macro design must ship with a give-up table naming where the incumbent wins, unsupported features, and tiny-input overhead, with every number labelled (*measured* vs *modelled*). Unpublished give-ups are hidden trade-offs.

*LayerFS example:*

| Give-up | Size | Label |
| --- | --- | --- |
| Kernel-speed writes (≤ 128 KiB daemon round trips) | 0.31× seq write, 0.40× rand write, 0.81× seq read vs libfuse passthrough | *measured* (1.0.0) |
| Shared page cache across mounts | Per-mount kernel cache; shared 64 MiB daemon object cache | design |
| Full POSIX surface (xattrs, ACLs, special files, real `statfs`) | 76% of overlayfs POSIX passes kept | *measured* (1.0.0) |
| Tiny-change overhead | New 4 KiB file: 36,909 B vs 4,096 B | *modelled* upper bound |
| Fresh chunked compression | ~20% more bytes than whole-file | *modelled* |
| Delta-chain read work | +22.5% rebuilt bytes/read for −53.5% pack bytes | *measured* |

## Design-review checklist

- [ ] Dominant workload, rate, and "cost follows X, not Y" requirements written; each incumbent failure mapped to a model root cause
- [ ] Every operation costed worst-case at two sizes of dimensions that should not matter (tree, file, history, call count)
- [ ] Stable identity decoupled from path and representation; versions share structure; depth bounded by construction
- [ ] Serial section holds only `O(1)` publish; no lock held across remote I/O
- [ ] Every buffer windowed (work continues past it); reclamation off reply path with bounded debt
- [ ] Give-up table published with labelled numbers
