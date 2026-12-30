# Reads

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How the read calls of [Store calls](README.md) answer from one saved, immutable snapshot within bounded windows and pages.

| | |
| --- | --- |
| Source | [`engine/crates/layerfs-store-service/src/filesystem`](../../../../engine/crates/layerfs-store-service/src/filesystem), [`history/saved.rs`](../../../../engine/crates/layerfs-store-service/src/history/saved.rs), [`history/pages.rs`](../../../../engine/crates/layerfs-store-service/src/history/pages.rs) |

Nothing in `read/` reads a live Workspace. A read fixes its head once, when
the snapshot resolves, and then reads only immutable objects under that
root, so a publish during the read cannot mix two heads.

## Snapshots

```text
name: "main" | Branch name | 66-hex Commit or Layer id
  |  snapshot::resolve           (published lookups via session 0)
  +-- "main"      -> Layer(stack.head_layer)          Kind::Main
  +-- 66 hex      -> Commit | Layer                   Kind::Commit/Layer
  +-- Branch name -> head Commit, else base Layer     Kind::Branch
  v
Snap { kind, label, node, root, tree, serial }  --> later steps read by root
```

The resolve reads the node's Commit or Layer row once: the ownership check
and the root come from the same record. A read call (`stat`, `read`, `list`,
`glob`, `grep`, `blame`, through `snapshot_full`) also keeps that record and
reads the node's `history_serial` together with the project's
`project.remove_file` markers in one statement (`node_path_removals`) where
the serial alone was read (#818 R2). The record builds the answer's `at`
without a second read; the markers reach the visibility filter at the place
the marker read used to be, so its failure still refuses there: a failed
serial read refuses instead of falling back to serial 0 (an order change
approved by the owner, 2026-11-27). A node with
no row, or a provider without the combined read, reads the markers alone.

A read naming `main`, a valid Branch name or a full Commit or Layer identity
reads its history context with one catalog call, `read_context` (#818 R5):
the project's stack, the Branch, the node's record and, on PostgreSQL, the
node's serial, the project's markers and a Commit's recorded Branch, all in
one fenced statement (`read_context_named`, `read_context_node`). The store
service decodes it in the order the reads ran one by one: `NoSuchProject`,
then the Branch (with the identity-shaped rule), `NoSuchCommit`/`NotFound`,
another project's node, the root's tree, then the path. The markers (with
the serial) and the recorded Branch are each decoded into their own result,
so a row that does not decode refuses where the reads one by one meet it:
the markers at the marker step after the path, the recorded Branch where
the answer's `at` reads it (read again there). A failure of the statement
itself refuses before the path, as the project read's did (also when it
hits what was the marker read: an order change approved by the owner,
2026-11-27). SQLite's provider
answers with the default, `read_context_serial`: the stack, Branch and node
reads one after another, with the markers and the recorded Branch read later
where they always were, so its statements do not change. A `commit` prefix,
an invalid name or an identity that does not parse keeps the reads one by
one.

| Rule | Detail | Source |
| --- | --- | --- |
| Header | Every answer starts with `kind`, `snapshot` (label such as `feat@<short id>`), `root`, `path`. | [`root.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/root.rs) |
| Saved anchor | Every read also returns `at`: the full id, kind, originating Branch and root of the node it read. | [`results.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/results.rs), [`history/saved.rs`](../../../../engine/crates/layerfs-store-service/src/history/saved.rs) |
| Wrong-length id | A hex name of 8 or more characters that is no Branch and not 66 long is `InvalidInput`, not `NoSuchBranch`. | [`root.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/root.rs) |
| Branch-qualified pin | `branch` plus `commit` resolves through `resolve_context`: the Commit must be on that Branch's first-parent history (or a publication Layer of `main`) within 10,000 steps, and in the same project. | [`history/saved.rs`](../../../../engine/crates/layerfs-store-service/src/history/saved.rs) |
| File size | From Store metadata (`file_lengths`), never from payload. | [`root.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/root.rs) |

## Text windows

| Call | Answer | Bound | Source |
| --- | --- | --- | --- |
| `fs.read` | Lines `startLine`..`endLine` as one `text`. A truncated answer can carry `nextLine`, `nextOffset` and `nextOffsetProof`. On a fixed Commit or Layer, a positive `startOffset` requires the returned proof as `offsetProof`. The Store authenticates the path, immutable snapshot, line and byte offset so a continuation can skip the validated text prefix. | 48 KiB (`BYTES`); an answer that can carry `nextOffset` keeps 88 bytes (`NEXT_OFFSET_PROOF_BYTES`) of that budget for `nextOffsetProof`, so its text ends up to 88 bytes earlier. Explicit SDK line windows may request 1 to 2,000 lines. | [`positional.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/positional.rs), [`reply.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/reply.rs) |
| `fs.stat` | `type`, `inode`, `size`, `mode`. | One entry. | [`positional.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/positional.rs) |

| Window rule | Value | Source |
| --- | --- | --- |
| Binary check window | 16 KiB; NUL or invalid UTF-8 ends the text there and fails `Binary` | [`window.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/window.rs) |
| Decode block | 256 KiB (16 windows), one decode pass per file | same |
| Long line | Clipped, flagged `lineTruncated`; buffers stay bounded for any line length | same |

## Walk and search

```text
list: checked visible directory -> hiding direct-child markers only
  windows of HIDDEN_WINDOW = 64 names -> grouped checked bindings
  -> page-independent hidden count (no inode reads)
  count 0: the pagePos and afterName pages filter no entry of their own
  checked directory and inode reads share a 512 KiB decoded-page budget

walk_within(snap, path)          depth-first, name order, one memo per walk
  directory windows: 64 names / 8 KiB
    (unpaged grep and glob on PostgreSQL: 256 names / 8 KiB, #818 R6)
  unpaged grep and glob on PostgreSQL: a folder's first window together with
    those of the folders the walk comes to next: as many as it has come to, at
    least 16 and at most 64, fewer where they may hold more than 1,024 names,
    and none ahead while 4,096 names are held. One demand takes their root
    pages. If the folder come to has more, a second one takes the leaves of
    its window with those of the others; if it has pages between the two, it
    is read on alone. A folder ahead that needs more than was read waits until
    the walk comes to it. The first folder below the start is read alone, as a
    search may end in it. A folder that cannot be read refuses where the walk
    comes to it
  glob: enter only folders matching the globs' common literal leading
        folders (Globs::leading, from walk::leading of each)
  |
grep: files gathered in windows of ROOTS = 64 (PostgreSQL: then 256, then
      GATHERED = 1,024)
  Cached::batched the window's lengths first, then its files in batches of
                  at most 4 MiB of root bytes, 1 MiB past 256 files
  Cached::open    a batch's roots in one demand, once the scan comes to it
  Options::absent on PostgreSQL a file stored whole, of at most 1 MiB of text,
                  is searched once as one text; only one with a match goes
                  line by line, and each when the pattern is a literal of
                  more than 256 bytes, which would be costly to compile
  search::matches literal substring over whole text parts
  search::Reuse   content already scanned this call answered from kept lines
```

| Call or part | Rule | Source |
| --- | --- | --- |
| `fs.list` | One page of a directory: `name`, `path`, `type`, `inode`. Name cursors use `afterName` and `nextAfterName` to seek in the directory tree. Legacy numeric `pagePos` cursors remain supported. Specify one starting position. Name-keyed requests return `nextPagePos: null` and use `hasMore` with `nextAfterName` to indicate continuation. | [`positional.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/positional.rs) |
| `fs.glob` | Paths matching any of the `/.lww`-syntax globs `pattern` and `patterns` (`search::Globs`), each answered once as a `fs.list` entry without `name`: `path`, `type`, `inode` (a plain path string before call surface 31). The numbered `page=` arm takes one glob only. The visible walk follows the globs' common literal leading folders. Both the visible walk and the page-independent hidden count prune folders that match the query exclusion. Unanchored whole-path rules that cannot consume a slash check only the final name. Other unanchored rules advance the union of component starts in one pass per token. | [`walk.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/walk.rs), [`search.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/search.rs), [`visibility.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/visibility.rs), [`lww.rs`](../../../../core/crates/layerfs-content/src/merge/rule/lww.rs) |
| `fs.grep` | The direct Store method defaults to literal matching. The SDK selects regex by default and can add context or request one result per matching file. All paths are walked at one saved snapshot. Keyset cursors resume across files via `afterPath`/`afterRoot` (using `afterDone: true` when the previous file finished or in summary mode so it is not reopened) and within a file via `afterOffset`/`afterLine`/`afterFollowing` and the returned proof (passed as `afterProof`), which authenticates the position and the search filters at the pinned snapshot (the proof signs a BLAKE3 digest of that input, so neither the control record limit nor the 16 KiB authenticator payload limit applies and any accepted filter list can resume). It scans from the saved byte offset with absolute 16 KiB binary-check windows. A resumed chunked scan can finish after checking the initial partial window and one complete window. Store chunk reads still follow the read budget, and partial scans are kept out of `search::Reuse`; legacy `afterSkip` cursors remain supported. Keyset fields without `afterPath`, `afterSkip` with `afterOffset` or `afterDone`, and `afterProof` without `afterOffset` are refused `InvalidInput` rather than read as a first page. | [`search.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/search.rs) |
| Per-call cache | `Cached` keeps pack bodies, decoded groups, pooled inode values and the decode arena for the call's later demands. When the call ends and no read of it failed, all but the arena is left to the next call on the same open Store (`ReadSession::leave`), at most 1 MiB (`LEFT_BYTES`): one set per Store, taken by the first call that asks, so calls at the same time share nothing. A Store is opened anew after a compaction, so nothing is left across one. The five reads build it before the snapshot resolves, so the root's tree opens through it, and file sizes and grep's lengths read through it too (`lengths_with`, #818 R4). | [`cache.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/cache.rs) |
| Searches beside small reads | On a SQLite Store `file.grep` and `file.glob` read each folder when they come to it and look at every text line by line. All calls of a host worker share one SQLite reader, which serves one demand at a time and in no order: a search that asks for more at once, or computes less between two demands, ends sooner, but the small reads beside it wait longer. Folders read ahead and the search of whole texts are for PostgreSQL, where each call has a session of its own. Search checks the bound inode before skipping a query-excluded entry and creates no descent frame for it. Hidden markers still require traversal for validation and counting. | [`walk.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/walk.rs), [`positional.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/positional.rs) |
| One path walk | These reads walk the requested path once, strictly, through their call caches (#818 R3). A symlink component or read failure refuses there, a hidden entry refuses `Removed`, and the entry found is where the read, listing or walk starts. An absent path is refused `NoSuchPath` by the read after checks on the arguments it reads first. The numbered paging forms keep their own walk. | [`visibility.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/visibility.rs), [`positional.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/positional.rs) |
| List page reads | `fs.list` retains up to 512 KiB of charged decoded directory and inode pages for checked path lookup, marker counts and cursor traversal. Kept pages avoid a byte copy and decode on reuse, and the read still checks their position in the tree. | [`list.rs`](../../../../engine/crates/layerfs-store-service/src/families/file/list.rs), [`decoded.rs`](../../../../core/crates/layerfs-content/src/filesystem/tree/pages/decoded.rs) |
| List hidden children | `fs.list` counts existing, hidden direct children on every page. Only markers of direct children whose frontier reaches the snapshot are looked up (an active ancestor marker would have hidden the directory itself), in grouped checked binding lookups of up to `HIDDEN_WINDOW` (64) names from the resolved visible directory, one descent per level, so a window reads at most 64 directory leaves. A bound name is an existing child, the entry the listing returns; the hidden children's inodes are not read (#287 E2: in a 100,000-entry directory with 1,000 hidden names, about 1,000 inode leaves). The work still grows with the number of hiding markers in the directory, since each needs its leaf. A count of zero means no entry the listing returns is hidden, so the `pagePos` and `afterName` pages then run no per-entry marker predicate and only add `removed_count` to their answer; a positive count, the numbered `page=` arm and `file.glob` keep that predicate. | [`visibility.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/visibility.rs), [`list.rs`](../../../../engine/crates/layerfs-store-service/src/families/file/list.rs) |
| Marker frontier | A path is hidden at a snapshot when the greatest marker frontier over the path and its `/`-boundary ancestors reaches the snapshot's serial. A call that asks for that frontier at its eighth question builds an exact-path map once, each marker path to its greatest frontier, and answers by hashing the path and each of its `/` prefixes; a read or a small listing keeps the linear scan, and a project with no marker is answered before either. The map belongs to the call and is dropped with it; the hidden-child count and the glob hidden walk still scan the markers directly. | [`visibility.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/visibility.rs) |

## Numbered pages and continuations

```text
args.page present?  no  -> offset paging: pagePos skipped by walking
                    yes -> query::result_page { limit, skip, number }
                             (page cannot combine with pagePos or cursor)
  boundary for (node, mode, path, pattern, size, page) kept? -> seek there
  else walk from the start, counting matches; Work::step per candidate
  candidates > MAXIMUM_QUERY_WORK (10,000) -> Capacity, whole page refused
  answer > 48 KiB                           -> Capacity "reduce page_size"
  keep boundary for page + 1  (at most 128 kept; eviction changes cost only)
```

| Part | Rule | Source |
| --- | --- | --- |
| Result page | One-based `page`, `pageSize` 1..=1000 (default 50); a page counts matching results, never silently filtered candidates. | [`query.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/query.rs) |
| Paged `fs.list`, `fs.grep`, `fs.glob` | Opt-in with `page`; resume from indexed name boundaries, not by re-walking earlier names. `project.list_branches` takes `page` too, over catalog offsets. | [`results.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/results.rs), [`boundaries.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/boundaries.rs) |
| `fs.revision` | Pages of revisions where a literal path changed; `traversal` `provenance` (persisted first parents) or `branch` (Commit parent, else base Layer). | [`revision.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/revision.rs), [`revision_boundaries.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/revision_boundaries.rs) |
| `branch.commits` boundaries | At most 128 kept per process, keyed by Store, start, Branch, size and page. | [`history/pages.rs`](../../../../engine/crates/layerfs-store-service/src/history/pages.rs) |
| Continuation token | `lfq1:<payload>:<tag>`: query and position encoded with the bridge Answer codec, authenticated by the history catalog's `query_authenticator`. Decode checks the tag (constant-time), then that every query field matches. Payload at most 4 KiB; nothing is stored. | [`continuation.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/continuation.rs) |

Boundary caches hold immutable positions keyed by immutable ids, so
eviction changes only how far a page walks, never what it answers.

## Blame and attribution

```text
file.blame(path, fromLine, lineCount <= 2000)
  tip = regular file at snapshot (else NotFile)
  loop over persisted first parents, while lines lack an owner:
    versions budget (10,000) or bytes budget (64 MiB) spent -> stop, limited
    older file absent / not regular -> remaining lines owned here
    same content root               -> step back
    both texts complete             -> one diff gives matches and exactness
    else                            -> equal byte prefix/suffix only (coarse)
  answer: lines[{n, text, commit, message}], versions, comparisonCoarse,
          nextLine   (within 48 KiB)
```

When both texts are complete, matched line pairs and lines still awaiting
an owner are each in increasing order. Blame walks them together once per
comparison. An inserted line belongs to the current revision (a Commit or
a Layer) and leaves the next match available. The lookup scans each mapping
entry at most once and checks every line on the page, including those with
an owner. It uses constant extra space beyond the mapping.

In a coarse comparison the lines awaiting an owner keep that order too:
lines before the changed middle keep their numbers, and lines after it
shift by one offset. Blame finds each one's byte range in one walk of the
newer text that stops after the last of them, so a page near the start of
a large file does not walk the rest of it.

| Part | Rule | Source |
| --- | --- | --- |
| First parents | A Commit's parent, or its base Layer; a Layer's source Commit, else its parent Layer. | [`blame.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/blame.rs), [`operator/files.rs`](../../../../engine/crates/layerfs-store-service/src/families/operator/files.rs) |
| Coarse comparison | For complete texts, blame uses the [line mapping and exactness](../../core/compare-and-merge/README.md) from one comparison per changed revision pair. A two-sided gap that exceeds the remaining table budget sets `comparisonCoarse` for the rest of the walk. Incomplete texts use the coarse equal-edges path. | [`blame.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/blame.rs), [`compare/text.rs`](../../../../core/crates/layerfs-content/src/compare/text.rs) |
| Attribution | `includeAttribution` on a comparison runs blame per changed file under one shared budget (10,000 steps, 64 MiB); byte equality is never taken as an owner. Exhaustion is reported as incomplete coverage or `Capacity`. | [`attribution.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/attribution.rs) |
| Rows read once | A blame, revision or `fs.list_revisions` walk reads its rows through one per-call `Rows` (#818 H1): the last 8 Commit/Layer rows are held, so a node read as a parent is not read again as the next node or for a `ref`, `comparedTo` or record; each Branch name is read once per call on the control reader (it was read on the writer's session), at most 1,024 names kept; a name met once the memo is full is read each time. Where the Store batches reads (PostgreSQL), blame's and `fs.revision`'s walks read their parent Commits with each one's serial in windows of 16, 32, 64 then 128, never more than the walk's remaining work bound (`first_parent_window`, #818 H4); a window's row that failed to read refuses only when the walk reaches it, and a node outside the window is read alone as before. SQLite reads no window. Blame takes the resolve's row and recorded Branch, keeps each owner's `ref` from the row held when the owner was assigned, and carries the older text of one comparison to the next. | [`history/rows.rs`](../../../../engine/crates/layerfs-store-service/src/history/rows.rs) |
| One walk per node | `fs.revision` and `fs.list_revisions` read a node's path entry (and, in `fs.revision`, its serial when the entry exists) once: a node's parent side is the next node's own and is carried to it (#818 H2). A hidden parent ends the walk, so nothing is carried past it. | [`revision.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/revision.rs), [`operator/files.rs`](../../../../engine/crates/layerfs-store-service/src/families/operator/files.rs) |
| One cache across versions | `fs.blame`, `fs.revision`, `fs.diff_files`, `fs.list_revisions` and `fs.get_storage` read every version's objects through one call `Cached` (roots, inode and directory pages, file lengths, text windows, byte ranges and comparisons; 3 MiB bound) and bind path names through its directory memo, `(directory root, name) → serial`, at most 4,096 names: a directory root's contents never change, so a name bound once is bound in every version holding that root (#818 H3). `fs.diff_files` keeps its strict lookup (`raw`) instead of walking again, and its attribution's blame pages read through the same cache; a branch comparison's owners share one cache per path. | [`cache.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/cache.rs) |
| Version windows | Where the Store pays a round trip per demand and its reader serves per-object reads at once (`reads_each_at_once`), blame's and `fs.revision`'s walks look their path up in windows of the versions their row window holds: 16, 32, 64 then 128 versions resolved level by level together (`PathAcross`: one roots demand, one per inode level, one per directory page level of the memo's misses; #818 H5). Each batched window shares the first component index for repeated names across versions and evaluation rounds. It keeps indices only for the traversed path prefix and allocates no slot table on shallow walks. A window reads ahead through per-object reads (`read_canonical_each`): an object that is missing, mismatched or undecodable is recorded by the call's caches and never read again, and the window's versions are then walked alone as the walk reaches them, so the failure refuses only at a version the walk reads, as before; a failure of a demand itself refuses at once. An object's own failure is any storage failure the storage reader reports per object (the complement of `layerfs_storage::read::call_failure`: a refused or malformed pack, a missing dependency, a collision or a bound included); each object is read once however often a demand names it, and the call records at most 4,096 failed objects: a per-object read that could overfill the record is not made, so the window's versions are walked alone and each object is read once where the walk needs it. A strict-walk refusal (intermediate symlink, unbound component) is reproduced by walking that version alone. The Store's reader serves a per-object demand at once, with the batched read's calls (`Storage::read_each_with`, `lengths_each_with`, #818 lane S), so PostgreSQL's history calls read in windows. SQLite, and readers without per-object demands, walk each version alone. | [`versions.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/versions.rs), [`cache.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/cache.rs) |
| Reads planned ahead | Under the same condition (#818 H6), a version window also reads ahead what the walk reads at its versions, through per-object demands: its regular files' lengths in one demand (`lengths_each_with`); for blame, the roots of the older texts it compares, in walk order while each comparison's `(newer + older) * 3` bytes fit the remaining budget, at most 64 roots and 4 MiB of root bytes in one demand; for `fs.revision`, its entries' attribute-tree roots. `fs.diff_files` locates both sides, then reads both sides' lengths and text roots (within the text bound) together; the left side's text is still read, and the right side's refusal still met, in that order; a failure while locating the right side now comes before the left text's demands (an order change approved by the owner, 2026-11-27). The call's caches keep each length or file's own failure, and hold the roots read ahead (at most 4 MiB, released by the next plan); a demand naming only kept lengths or held roots is answered from them, and a kept failure refuses where the call first asks for that file. Each comparison's `equal_edges` stays per pair, and the content-comparison budget is charged in the same order. | [`versions.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/versions.rs), [`cache.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/cache.rs), [`file_rows.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/file_rows.rs) |

## Compare

```text
fs.diff_files {left, right}          branch.diff_commits / diff_branches
  each side resolved, same project     from, to resolved (from first)
  both text <= 1 MiB -> line_diff      same node -> empty page
  else Equal | Binary                  plan = plans::find(roots) or make
  hunks in 48 KiB, else hunksOmitted   walk changes after pagePos / cursor
                                       <= pageSize, <= 48 KiB
                                       (commit.diff narrowed by path: 128 KiB)
                                       no lines: noText binary | too_large
```

| Call | Sides | Answer | Source |
| --- | --- | --- | --- |
| `fs.diff_files` | Two `{path, commit?}` selectors (default the call's `branch`, else `main`); `allowMissing`, `includeAttribution`, `page` select the extended view with aligned rows. | `kind` `Equal`, `Text` or `Binary`; `contentEqual`, `sameInode`, `hunks`, `hunksOmitted`. | [`file_rows.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/file_rows.rs), [`diff.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/diff.rs) |
| `branch.diff_commits` | Two Commit or Layer ids. | One page of path-level changes. | [`diff.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/diff.rs) |
| `branch.diff_branches` | Two Branch names or `main`; with `fromCommit`, `toCommit`, `pathPrefix`, `includeAttribution`, `page` or `continuation` it becomes a pinned, numbered comparison. | Path-level changes, optional attribution. | [`tree_pages.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/tree_pages.rs), [`boundaries.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/boundaries.rs) |

| Rule | Value | Source |
| --- | --- | --- |
| Whole-text bound for a line diff | `MAXIMUM_TEXT_BYTES` 1 MiB | [`compare/text.rs`](../../../../core/crates/layerfs-content/src/compare/text.rs) |
| Kept plans | `PLANS` = 4, least recently used out; a difference over `MAXIMUM_CHANGED` (65,536) or without recorded bindings takes the full walk, kept as `None` | [`plans.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/plans.rs), [`compare/changes.rs`](../../../../core/crates/layerfs-content/src/compare/changes.rs) |
| Rows read ahead | A page gathers at most `ROWS_AHEAD` (64) rows, and never more than one past its `limit`, before it decides them: their contents' lengths in one demand, then the contents together, at most `CONTENT_BYTES` (128 KiB) of stored bytes or one row at a time; the call keeps no pack caches from one demand to the next. An object that fails there refuses the page, though the page may have ended before it, at its `limit` or its reply budget; nothing is read a second time (layerfs-project#448) | [`diff.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/diff.rs) |
| Byte-equality payload per query | `CONTENT_QUERY_BYTES` 64 MiB; beyond it the answer is `Capacity`, never a guessed change | [`facts.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/facts.rs) |
| Listing | A directory whose only change is its children is not listed; equal bytes under different roots count as unchanged; `hunks: false` lists paths only | [`diff.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/diff.rs) |
| Cursor | The last listed path; a later page enters only directories on its path | same |

## Tree statistics

`project.stats` resolves a Branch-qualified pin, then walks its tree
counting files, directories and symlinks (root excluded, links never
followed). A Commit pin on a named Branch must be on the current head's
first-parent chain. The Store checks a historical Commit through the indexed
first-parent runs as the start of a one-record history page
([`project.rs`](../../../../engine/crates/layerfs-store-service/src/families/project.rs)).
The tree walk is bounded by `MAXIMUM_QUERY_WORK`; when it runs out the
answer says `complete: false` with a reason. The pin's
[logical size](../../core/filesystem-trees/updates.md#statisticsrs)
counts each regular file once per path. For the whole tree, the walk
subtracts the length of each hidden file path it reaches, including
each hidden hard link. Below a folder it sums only the visible file
paths it reaches. Both cases read lengths in batches of up to
[`LENGTH_WINDOW`](../../../../core/crates/layerfs-content/src/filesystem/construction/statistics.rs)
(1,024) roots, one per measured path. A partial count includes the
last batch up to the work limit
([`stats.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/stats.rs)).

The walk is breadth first, not the ordered `Walker` that diff, paged
results and resume use
([`level.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/level.rs)).
It takes up to `WIDE_ROOTS` (256) frontier folders at a time, so a level
of N folders takes N / 256 chunks, rounded up. A chunk reads its folders'
root pages in one demand (`Cached::hold_each`), lists each folder's next
window of up to 256 names or 8 KiB of names (`list_after`), and binds the
names it listed through the inode tree, one demand per level of that tree
for each 1,024 names (`VALUES`: 1,024 pages of 8 KiB are 8 MiB, checked
at compile time to be within the storage reader's object limit and a
quarter of its byte limit for one demand; each wave is a PostgreSQL round
trip, so it stays that wide). A folder whose names fill more than one 8 KiB
tree page has pages below its root, and `list_after` reads each of those
in a demand of its own for that folder, so a level of large folders still
costs reads per folder. Two `Memo`s of 256 pages serve pages read before,
one for directory pages and one for the inode tree's, so a chunk's root
pages do not evict the inode tree's upper pages. The walk lists at most
the budget and one more name, the entry that shows the count stopped. A
chunk takes 256 folders even when fewer names are left, so a walk near
its budget with many empty folders queued still reads their root pages
256 at a time, and the chunk that reaches the limit may have read root
pages of folders it then does not list. Memory at the most, for 10,001
names and however long the paths (a path is built when its entry is
answered): about 10 MiB of walk state (each name listed once, with the
index of its folder, the folders to list and the bound values not yet
answered), one chunk's root pages (2 MiB), one inode wave (1,024 pages
held twice while the memo answers, then beside their decoded rows: about
22 MiB when every serial lands on a leaf of its own) and the two memos
(4 MiB): about 38 MiB beside the call's object cache.

## Caches

| Cache | Lifetime | Holds | Source |
| --- | --- | --- | --- |
| `Memo` | One call or page | Upper pages of inode and directory B-trees | [`positional.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/positional.rs) |
| `Cached` | One call | Pack bodies, decoded groups, decode arena | [`cache.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/cache.rs) |
| `search::Reuse` | One grep call | Scan results by content identity, up to 48 KiB | [`search.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/search.rs) |
| Difference plans | Process | Up to 4 by root pair | [`plans.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/plans.rs) |
| Page boundaries | Process | Up to 128 per kind, held by a weak Store reference | [`boundaries.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/boundaries.rs), [`boundaries.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/compare/boundaries.rs) |

Every cache holds immutable objects or positions keyed by identity, so none
can show a stale head.

## Related

- [Store calls](README.md): the service, read sessions and method table.
- [Core: Compare and merge](../../core/compare-and-merge/README.md): plans, change walks, line difference.
- [Core: Physical storage](../../core/physical-storage/README.md): object reads and file lengths.
- [API: SDK](../../api/sdk/README.md): the public read calls.
