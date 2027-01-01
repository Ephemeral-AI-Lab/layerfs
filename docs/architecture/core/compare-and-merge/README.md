# Compare and merge

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Diffing two trees, files or texts, and merging two lines of history into one
tree with decided conflicts.

| | |
| --- | --- |
| Layer | [Core](../README.md) |
| Crates | `layerfs-content` |
| Source | [`compare/`](../../../../core/crates/layerfs-content/src/compare), [`merge/`](../../../../core/crates/layerfs-content/src/merge) |
| Uses | [Filesystem trees](../filesystem-trees/README.md), [Files](../files/README.md), [Objects](../objects/README.md) |
| Used by | [Engine: Store calls](../../engine/store-calls/README.md), [Engine: Commit](../../engine/commit/README.md) |
| Flows | [Fork and merge](../../flows/merge.md), [A Commit](../../flows/commit.md) |

## Picture

```text
        engine: Store calls                   engine: Commit
   fs.diff_files, file.blame,           merge-on-commit (Workspace
   branch.diff_*, branch.merge          Commit onto a moved head)
          |               |                        |
          v               v                        v
 +----------------------------+   +-----------------------------------+
 | compare/                   |   | merge/ (merge.md)                 |
 |  sorted   page-skip diff   |<--|  serial   walk one side's changes |
 |  tree     inodes, names,   |   |  decide   base / ours / theirs    |
 |           paths, listings  |   |  text     merge3, marker blocks   |
 |  named    paths from hints |   |  lww      newer side wins         |
 |  changes  ChangeWalk, Plan |   |  units    whole-unit pick, revert |
 |  bytes    same file bytes  |   |  build    plan -> backed update   |
 |  text     line diff        |   |  branch  stamp changed files       |
 |  memo     bounded page memo|   |                                   |
 |  across   one path, many   |   |                                   |
 |           versions (H5)    |   |                                   |
 +----------------------------+   +-----------------------------------+
          | reads by ID                      | emits new objects
          v                                  v
   AuthenticatedObjects               FinalizedConsumer
```

Both modules work on checked immutable roots and open no database
([`lib.rs`](../../../../core/crates/layerfs-content/src/lib.rs)).

## What it does

| Engine call | Content functions | Answer | Source |
| --- | --- | --- | --- |
| `branch.diff_commits`, `branch.diff_branches` | `Plan::together`, `ChangeWalk`, `Memo`, `same_file_bytes` | one page of path pairs, resumable by cursor | [`compare/diff.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/diff.rs) |
| `fs.diff_files` | `line_diff`, `same_file_bytes` | `Equal`, `Text` lines or a binary verdict | same |
| `file.blame` | `match_lines_with_exactness` | line origins and comparison coverage | [`text/blame.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/blame.rs) |
| `branch.merge` | `unit_changes`, `decide_units`, `revert_units`, `merge_roots`, `stamp_branch_merge` | merged root with destination-relative file and folder times, or `Conflict` and nothing created | [`history/branch.rs`](../../../../engine/crates/layerfs-store-service/src/history/branch.rs), [`history/merge_units.rs`](../../../../engine/crates/layerfs-store-service/src/history/merge_units.rs) |
| Commit onto a moved head | `merge_roots`, `stamp_workspace_merge`, `MarkedFiles`, `root_changes` | merged root, each file with new content at [the merge's time](merge.md#workspace-commit-merge-times); a conflicted root is installed with markers | [`commit/merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |

The same timestamp pass prepares Layer publication roots. Full Store verification
qualifies a differing Layer root against its source Commit by allowing only
file and symlink mtime changes ([`branch_time.rs`](../../../../core/crates/layerfs-content/src/merge/branch_time.rs)).

A conflict is decided, not left open: text files get marker blocks, binary,
too-large or type conflicts keep one side, and each path is listed with a `ConflictKind`.
`branch.merge` refuses a conflicted result; merge-on-commit installs it as the
Workspace's base and refuses the next Commit while a file it marked still holds a
complete marker block, also after a rename ([Merge](merge.md#conflict-markers)). The Workspace's view changes where
the merge changed it; a merge whose changes rows written after the capture
cover is not installed at all, clean or conflicted (`LiveConflict`,
[Commit](../../engine/commit/README.md#what-it-does)).

### Tree comparison

```text
 difference(left, right): one ordered frontier per side
   left  [P a1][P a2][P a3]     right [P a1][P b2][P a3]    P = page (ID, level)
     same ID: pop both, pages_shared += 1, nothing read
     IDs differ: open the higher-level page (both if equal level)
     rows: equal key and value -> skip; key on one side -> visit(k, ..)
```

| Function | Answers | Source |
| --- | --- | --- |
| `difference::<F>` | every differing key in key order; counts `pages_read`, `pages_shared`, `rows_compared` | [`pages.rs`](../../../../core/crates/layerfs-content/src/compare/pages.rs) |
| `Difference::seek` | skips every key below a key without reading it: pages wholly before it are dropped, a page opened later keeps only rows at or after it | same |
| `TreeTable::open` | one root decoded once: its `FilesystemRoot` and inode table | [`entries.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/entries.rs) |
| `inode_changes` / `inode_differences` | inodes whose value differs, ignoring / including reference count and metadata form | [`tree.rs`](../../../../core/crates/layerfs-content/src/compare/tree.rs) |
| `binding_changes`, `new_bindings` | names whose binding differs; bindings only `right` holds | same |
| `ChangedDirectories`, `directory_bindings`, `listing_changes` | the directories whose listing an inode difference shows changed; their new bindings, or every rebound name, 128 directories a window with both root pages of a window read in one demand (#810) | same |
| `root_changes` | Returns a bounded list of `Added`, `Removed` and `Modified` paths with a `truncated` flag. A retained directory's own portable metadata change is reported at its path independently of child bindings. A hard-linked file appears at its first breadth-first path. | same |

An opened page is read in one demand with the pages after it at the same level
that the walk will certainly open too, leaving out any ID the other frontier
shows; at most `READ_AHEAD_PAGES` = 128 (1 MiB) are held, and each is opened
exactly once. Each frontier page carries the largest key its parent records:
when the other frontier still holds a page above the level, the walk takes
only the following pages whose largest key is at most the key before that
page (its hidden pages hold only larger keys, so none can share an
identity); when both fronts open at one level, both sides' pages go in one
demand (#810). `logical_size_and_directories` counts a root's logical size
and notes its changed directories in the same walk. `same_inode` compares the whole attribute set: two root forms are equal
only as one canonical attribute tree, so an opaque attribute change is a
change, and a root form equals an inline row only when its tree holds just
mode and mtime with the inline values (one page read, values read only then).

### One path across versions

A history call resolves the same path in each version it walks.
`PathAcross::resolve` takes a window of version roots and answers each
version exactly as walking it alone would (the store service's strict or
lenient path walk), refusals included: an intermediate symlink is
`Symlink { component }` where a strict walk refuses it, a bound
intermediate without an inode record is `Unbound`.

```text
 window of W roots (newest first), chain predicted by the previous window
   roots                 1 demand (<= 128 objects)
   inode values          all versions x all chain serials: one demand per
                         inode level (lookup_tables; pages shared by
                         versions read once, <= 128 pages a demand)
   directory bindings    DirectoryMemo (dir root, name) -> serial answers
                         unchanged directories; every miss of every version
                         and level: one demand per directory page level
   divergence            a binding != prediction: that version reads its
                         actual serial in one more inode wave
 window cost: 1 + h + m (+ h + m per diverged level); first window, no
 prediction: level by level, all versions together
```

| Function | Answers | Source |
| --- | --- | --- |
| `PathAcross::resolve` | one `PathAnswer` per root: `Entry`, `Absent`, `Symlink`, `Unbound`; with `batched = false` (no round-trip cost, `batched_chain_reads()` false) each root is opened and walked alone with today's reads | [`across.rs`](../../../../core/crates/layerfs-content/src/compare/across.rs) |
| `DirectoryMemo` | a call's `(directory root, name) -> serial` bindings, absence included, at most the caller's capacity; directory contents are immutable, so an equal root gives an equal binding. A window collects each missing root and name once. The memo takes a copy of the name only when it admits the binding | same |
| `lookup_tables` | inode values from several tables in one descent, one demand per level, each page checked where each table found it, answers as `lookup_many` per table | [`inode/read.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/inode/read.rs) |

A prediction never answers: a version's answer comes from its own bindings
and values, and a wrong prediction only costs the extra wave. A window
indexes only the component prefix reached by its versions. Equal names use
the earliest component index, while the directory root still identifies
each binding. Shallow paths resolve slots without allocating a table.
The slot table, values, and bindings are dropped when `resolve` returns.
Across windows, the resolver keeps the serial chain (path depth + 1) and
the caller retains its memo. An integrity failure
in any version of a batched window fails the window.

### Naming changed inodes

Paths are not stored in the tree, so a changed inode must be named.

| Way | Used when | Gives up when | Source |
| --- | --- | --- | --- |
| `locate` | no hints, or hints could not name every inode | `limit` directories listed (breadth first); unnamed serials are absent | [`entries.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/entries.rs) |
| `name_from_hints` | caller passes `BindingHints` (the engine's history catalog) | fewer checked bindings than `namespace_ref_count`, depth 4,096, or more than 1,024 paths per inode | [`named.rs`](../../../../core/crates/layerfs-content/src/compare/named.rs) |

The breadth-first walk reads each directory in one traversal of its pages and
checks candidate serials name by name. It constructs paths only for requested
serials and directories it can still visit and stops as soon as every requested
serial has its first name. At most 4,096 pending names share a child-kind lookup
when the walk still needs directories; a full group is looked up when a further
name arrives or the directory ends, so a hit right after it that names the last
requested serial costs no lookup.

A hint counts only when the tree binds that name to that serial, so a stale
hint can make naming give up, never give a wrong path.

A caller that needs every binding of an inode, such as a list of the changes
above a tree, asks for bindings instead of paths. Both functions answer an inode
whole, with as many bindings as its `namespace_ref_count`, or not at all
([`bound.rs`](../../../../core/crates/layerfs-content/src/compare/bound.rs)):

| Function | Reads | An inode it cannot answer |
| --- | --- | --- |
| `checked_bindings` | the recorded bindings the caller brings, in one inode wave and one wave per directory level | is returned as left over, with those of its bindings that the tree holds: the caller adds to them what an older part of the record has |
| `walked_bindings` | the directories from the root down, 128 in one demand, until each wanted inode has all its bindings, or until about as many directories were read as the caller allows, every 64 names of a large one counted as one, so that the pages read are bounded too; what waits is bounded for each level, a wide directory is read in parts | is returned as left over; without a limit it fails the walk: the tree lacks bindings its reference count promises |

### Change lists

```text
 Plan::together(hints, left, right)   (a merge: Plan::make, name by name)
   inode_differences --> changed serials (<= 65,536)
   per level of folders, up to /: one question of hints for its serials,
     then both trees check the recorded names together --> dirty names
   any binding missing --> None (use a full walk)
 ChangeWalk: stack of frames; next_pair() -> (path, L, R)
   enter(pair): same serial with a plan -> seek and merge dirty names
                and differing bindings; equal listing roots share lookups
                otherwise merge both listings
   next_pair(): refill names and inode facts per SDK page window
                or per directory for a full planned walk
```

| Mode | Reads | Source |
| --- | --- | --- |
| `ChangeWalk::planned` | only directories on a path to a changed inode, or whose listing or ID differs | [`changes.rs`](../../../../core/crates/layerfs-content/src/compare/changes.rs) |
| `ChangeWalk::full` | both trees, listings merged by name in windows | same |
| `ChangeWalk::prelocating` | a full walk whose caller enters every folder: each listing window (64 names) prelocates its folders' listings, both sides, in one demand (#355; the merge time phase's derived-artifact walk) | same |
| `enter_from(pair, from)` | a resumed page: names at or after `from` | same |
| `planned_page(..).reading_ahead(resume, scope)` | an SDK page: before a window is read, the walk's next windows of up to 64 names, over as many folders as they lie in, are taken from the plan and their pages read level by level together into the caller's memo | same, [`ahead.rs`](../../../../core/crates/layerfs-content/src/compare/ahead.rs) |

`Plan::together` checks up to `CHECKED_NAMES` (1,024) recorded names at a time
([`climb.rs`](../../../../core/crates/layerfs-content/src/compare/climb.rs)):
one descent of both inode tables for their folders, then one of the folders'
listings, a demand for each level. Both this check and read-ahead borrow
the names in each directory demand from the current window. While choosing
those windows, read-ahead borrows the paths of active walk frames and owns
only the paths it builds for further descent. The reads of a plan follow the
depth of the tree and its changed pages (layerfs-project#448).
`Plan::make` gives the same plan and checks one name after another; the merge
uses it. In both, a page that fails is the plan's failure.

Reading ahead changes no answer. The walk still reads and checks every page
itself, now mostly from the memo. What the plan does not hold (a name that
moved without a change to its inode, a folder replaced by another one) is
read where the walk reaches it. A page that cannot be read ahead ends the
walk with its failure, though the caller may have stopped before it; nothing
is read a second time.

A plan depends only on the two immutable roots, so the engine keeps plans by
root pair ([`compare/plans.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/plans.rs)).
Planned frames seek the dirty sets and the shared-page binding difference to
the inclusive cursor component. An SDK refill resolves up to 64 names or
8 KiB of name and serial data. A small SDK page requests a smaller window
that allows for the resume component and lookahead, then refills when
filtering requires more candidates. Full planned consumers batch the inode
facts per directory. Grouped binding lookups split wide levels into reads
of at most `MAXIMUM_READ_DEMANDS` pages. Suspended frames share one
budget for binding-page read-ahead. Both snapshots still read their own
inode facts.

### Bytes, text and memo

| Function | Rule | Source |
| --- | --- | --- |
| `same_file_bytes` | equal bytes whatever the roots: shared extents are skipped, unshared bytes compared in 256 KiB windows up to the first difference; a file edited away and back has its old bytes under another root | [`bytes.rs`](../../../../core/crates/layerfs-content/src/compare/bytes.rs) |
| `same_file_bytes_within`, `same_content` | the same within `limit` bytes; larger files with different roots answer `false` | same |
| `as_text`, `lines` | UTF-8 with no NUL, else binary; split on every `\n` | [`text.rs`](../../../../core/crates/layerfs-content/src/compare/text.rs) |
| `line_diff`, `match_lines` | longest common subsequence with removals before additions on ties | same |
| `match_lines_with_exactness` | the same line mapping with a flag indicating whether all two-sided gaps fit the shared table budget | same |
| `Memo` | wraps a reader for one comparison; an `ObjectLru` of 256 objects, so the least recently used go first and never one the current demand uses; upper pages stay because every lookup uses them | [`memo.rs`](../../../../core/crates/layerfs-content/src/compare/memo.rs) |

A diff whose `(m + 1)(n + 1)` table exceeds 2^20 cells keeps the common
prefix and suffix. If the trimmed middle still exceeds the budget, the diff
builds ordered unique-line anchors once and compares the gaps between them.
A two-sided gap that exceeds the remaining budget becomes a removed block
followed by an added block. Blame assigns the added lines to the newer
version. Merge reports a conflict when both sides change the same chunk
differently. Identical edits merge cleanly.
The mapping still includes matches in later gaps. A pure insertion or
deletion spends no table cells and remains exact.

## Invariants

| Rule | Enforced by |
| --- | --- |
| Comparing two sorted trees reads only pages whose IDs differ | `difference` in [`pages.rs`](../../../../core/crates/layerfs-content/src/compare/pages.rs) |
| A planned walk's work follows changed inodes times depth, not the tree | `Plan::make` and `Plan::together` in [`changes.rs`](../../../../core/crates/layerfs-content/src/compare/changes.rs) |
| A stale or absent hint never changes an answer | [`changes.rs`](../../../../core/crates/layerfs-content/src/compare/changes.rs), [`named.rs`](../../../../core/crates/layerfs-content/src/compare/named.rs) |
| A bounded listing reports truncation, never a smaller complete answer | `RootChanges::truncated` in [`tree.rs`](../../../../core/crates/layerfs-content/src/compare/tree.rs) |
| Unequal file roots prove nothing; equality is decided by bytes | [`bytes.rs`](../../../../core/crates/layerfs-content/src/compare/bytes.rs) |
| A merge walks only the deciding side's changes from the base | [`serial/walk.rs`](../../../../core/crates/layerfs-content/src/merge/serial/walk.rs) |
| A merge result is an ordinary tree, built by the same backed update as a Commit | `finish` in [`plan/build.rs`](../../../../core/crates/layerfs-content/src/merge/plan/build.rs) |
| One source inode can yield several values | `Plan::assign` reuses the first matching serial. Both assignment readers validate every entry in order without collecting decoded values. Appending requests space for the old record and one entry together. See [`plan/build.rs`](../../../../core/crates/layerfs-content/src/merge/plan/build.rs) |
| Conflicts and `.lww` decisions are reported in path order | [`merge/roots.rs`](../../../../core/crates/layerfs-content/src/merge/roots.rs) |
| Merge state beyond its memory hold spills to the caller's records | [`plan/spill.rs`](../../../../core/crates/layerfs-content/src/merge/plan/spill.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Largest file compared line by line (diff, blame, patch) and merged line by line in the publication lane | `MAXIMUM_TEXT_BYTES` 1 MiB; a larger diff has no text (`too_large`) | [`text.rs`](../../../../core/crates/layerfs-content/src/compare/text.rs) |
| Largest file merged line by line before the lane (`branch.merge`, a Commit onto a moved head) | `MAXIMUM_MERGE_TEXT_BYTES` 8 MiB a side, and for a side past 1 MiB `MAXIMUM_MERGE_TEXT_LINES` 2^18 + 1 lines; past either a `too_large` conflict, ours kept unmarked (#1265). With the line bound, which caps the per-line part of the merge's memory, no merge holds more than the costliest one before #1265 (180 MiB, 1 MiB of empty lines; `merge_text_cost`). A side within 1 MiB merges at any line count, as before. In the lane a side past 1 MiB but within 8 MiB refuses the Commit `LaneText` (nothing published; the next Commit decides it before the lane) | [`text.rs`](../../../../core/crates/layerfs-content/src/compare/text.rs), [`entries.rs`](../../../../core/crates/layerfs-content/src/merge/decide/entries.rs) |
| Marker check above the text merge limit | Pending conflict paths are read in 1 MiB windows on one mapping walk per file, whose pages are fetched ahead to the end of the file in calls of up to 32, with bounded mapping and parser state; a scan stops after the window holding the first NUL or invalid UTF-8 byte, having read no payload past it | [`markers.rs`](../../../../core/crates/layerfs-content/src/merge/decide/markers.rs) |
| Line-diff table | `MAXIMUM_DIFF_CELLS` 2^20 cells, then unique-line matching | same |
| Changed inodes a plan accepts | `MAXIMUM_CHANGED` 65,536; past it there is no plan (`None`) and the caller walks fully | [`changes.rs`](../../../../core/crates/layerfs-content/src/compare/changes.rs) |
| Recorded names checked together | `CHECKED_NAMES` 1,024, at most 8 MiB of pages in one demand (checked at compile time) | [`climb.rs`](../../../../core/crates/layerfs-content/src/compare/climb.rs) |
| Comparison memo | `MEMO_PAGES` 256; a batch size mismatch is `BatchCardinality` | [`memo.rs`](../../../../core/crates/layerfs-content/src/compare/memo.rs) |
| Objects one cross-version demand carries | 128 (the directory window; 1 MiB of pages, one storage `PREPARED_LEAVES` window); a wider wave takes more demands | [`across.rs`](../../../../core/crates/layerfs-content/src/compare/across.rs) |
| `/.lww` files per load | `MAXIMUM_RULE_FILES` 16, includes counted | [`rule/lww.rs`](../../../../core/crates/layerfs-content/src/merge/rule/lww.rs) |
| Changed serials a bounded merge decides | the caller's `bound`, else `BoundedCapacityExceeded { what: "merge.bound" }`; the publication lane passes `LANE_MERGE_PATHS` = 1,024. Files whose inline mode or time alone the walked side changed are held to 8 times the bound | [`serial/walk.rs`](../../../../core/crates/layerfs-content/src/merge/serial/walk.rs), [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| Merge state in memory | `HELD_BYTES` 8 MiB, then the caller's records | [`plan/spill.rs`](../../../../core/crates/layerfs-content/src/merge/plan/spill.rs) |
| Decoded tree pages one merge keeps | `MERGE_PAGE_BYTES` 1 MiB, least recently used go first | [`merge/pages.rs`](../../../../core/crates/layerfs-content/src/merge/pages.rs) |
| Ours and theirs in different scopes | `InvalidRecord("merge scope")` | [`merge/roots.rs`](../../../../core/crates/layerfs-content/src/merge/roots.rs) |
| Malformed merge unit | `Units::new` error naming the unit or pattern | [`rule/units.rs`](../../../../core/crates/layerfs-content/src/merge/rule/units.rs) |

Only `merge.bound` refuses a decision; every other disagreement becomes a
listed conflict with a defined result.

## Demonstration

`layerfs-content` tests use in-memory trees. The `layerfs-store-service` tests
run Project Init into a temporary SQLite Store and call the SDK
method table in process; they need no Docker, root or PostgreSQL server.
Each command gets a wall timeout of at most 120 s.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`full_resume.rs`](../../../../core/crates/layerfs-content/tests/compare/full_resume.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test compare full_resume` | any | A resumed full walk lists the same pairs as an uninterrupted one; reads before the first pair do not grow with the cursor |
| [`memo.rs`](../../../../core/crates/layerfs-content/tests/compare/memo.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test compare memo` | any | Past 256 objects, shared upper pages are still read once; a budgeted read counts the hits and gives the provider what they left (#272) |
| [`across.rs`](../../../../core/crates/layerfs-content/tests/compare/across.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test compare across` | any | Each version's answer equals walking it alone on seeded random histories; per-window demands on depth-12, 10k-entry, symlink, hardlink, created-path and kind-change histories |
| [`merge_units.rs`](../../../../core/crates/layerfs-content/tests/standalone/merge_units.rs) | `cargo +1.85.1 test --locked -p layerfs-content --test standalone merge_units` | any | Unit admission and coverage; a relink is no change; ours wins a tie |
| [`units.rs`](../../../../engine/crates/layerfs-store-service/tests/merge/units.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test merge units` | any | `branch.merge` with `units`: a unit both sides changed comes whole from the later side |
| [`by_serial.rs`](../../../../engine/crates/layerfs-store-service/tests/merge/by_serial.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test merge by_serial` | any | Moves follow their serial; crossed directory moves and delete-against-edit conflict |

## Pages

| Page | What it covers |
| --- | --- |
| [Merge](merge.md) | `merge/`: decisions, `.lww`, places and names, metadata, conflict markers, building the result, merge units and revert. |
