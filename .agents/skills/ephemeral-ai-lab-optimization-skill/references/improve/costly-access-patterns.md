# Costly access patterns: a catalog to check a diff against

Use this when you review or write code that reads or writes through a database, a
remote service or any layer where one call can become many, and you want to check it
against the shapes that have cost real systems hundreds to tens of thousands of waits.

**In short:**

- Most expensive access paths are one of a few shapes: one dependent call per item, the
  same thing read twice, something read that the call never needed, a fixed cost paid
  on every call, or a message sized to the whole job.
- Each shape is cheap in-process and expensive over a network, so it hides until the
  backend changes ([carried-assumptions.md](../diagnose/carried-assumptions.md)).
- Find them by counting waits per phase and per role, cold, above every cache and
  threshold ([detecting-slowness.md](../diagnose/detecting-slowness.md)).
- Fix by batching per level in bounded windows, handing facts forward, and reusing the
  batched helper that already exists, never by joining statements blindly.
- A shape that is local work (as slow in-process as remote) needs a different design,
  not batching.

LayerFS terms: a **Workspace** is a mounted writable view for one agent call; the
**Store** is the one database holding committed history (SQLite in-process or
PostgreSQL over the network); a **Commit** saves a Workspace's changes into it.

## The catalog

Counts are LayerFS round trips on local PostgreSQL unless stated, one sample each.
Status is as recorded in the [costly patterns lesson](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md).

### One dependent call per item

| # | Pattern | How to spot it | Fix | LayerFS cost seen |
| --- | --- | --- | --- | --- |
| 1 | One walk per changed container (directory, node, partition) | Waits in a "diff" or "bindings" phase grow with changed containers | Diff a window of containers per statement, or reuse what an earlier step already compared | 15,570 locates + 1,558 value reads for 10k files in 3,942 directories (~15 s, estimated); fixed |
| 2 | One base read per touched or removed container | Each changed container's root fetched on its own | Group a window's roots into one demand (256 ids) | 7,359 trips on a 10k-file add (~6.6 s, estimated); fixed |
| 3 | One write round trip per batch or publication | Each batch sends its own BEGIN, lock, write, COMMIT | Decide before publishing; send a batch as one fenced flight | 54 publications cost 216 trips; one flight per batch: 713 → 453; fixed |
| 5 | One base read per changed item, even for metadata-only changes | `chmod` or `touch` reads the file's length and content | Decide a whole page of items together; keep fully inherited items unread | 725 trips for 1,000 edits; after: 36 trips and no content read for a metadata case; fixed |
| 9 | Cold per-item reader reads | Readers fetch one page per trip when their cache is cold; warm counts hide it | Plan, then fetch a window of known ids | 25–38 reader trips per Commit, enough to break caps counted warm; open |
| 10 | A per-item loop hidden by a cache or size threshold | Fine at 1k items, explodes at 10k; a per-row loop behind a size switch | Count above every threshold; one multi-row statement per window | 31,041 trips importing 10k files into one directory (~3 per file); open ([#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818)) |
| 12 | History depth as a second chain of waits | A loop over versions does a full lookup (row, parent, root, path walk) per version | Batch the version chain, then resolve all versions' paths level by level | `blame` at 100 versions: 2,325 trips, 31.2 s at +10 ms vs 173 ms on SQLite; open (#818) |

### The same thing read twice

| # | Pattern | How to spot it | Fix | LayerFS cost seen |
| --- | --- | --- | --- | --- |
| 4 | Re-reading the same pages in each phase | The same page ids appear in several phases; a fixed cache overflows past some size | Walk once and hand facts forward; bounded per-window caches, never one per job | 1,164 + 114 + 1,084 + 1,084 reads over four phases for 1,000 edits; 4,848 → 950 → 91 trips; fixed |
| 11 | Fetching what the call already computed | A read whose answer an earlier step of the same call produced | Ask where each answer was first known; pass it along | 10,142 length lookups importing 10k files whose sizes the scan knew; open (#818) |
| 13 | The same path walked twice in one call | A precheck walks a path uncached, then the real read walks it again | Skip the precheck when it cannot apply; reuse the first walk | `stat` at depth 7: 73 trips, 918 ms at +10 ms vs ~5 ms on SQLite; open (#818) |

### Work the call never needed

| # | Pattern | How to spot it | Fix | LayerFS cost seen |
| --- | --- | --- | --- | --- |
| 6 | Reading a whole removed subtree | A delete reads every page under it and writes almost nothing; in-process is nearly as slow as remote | Account for the removed subtree without reading all of it (a design change, not batching) | Deleting 11,439 entries read 1,417 pages and 1,649 objects to write 4 objects: 1,075 ms on PostgreSQL, 904 ms on SQLite; open |
| 14 | A fixed cost on every call | The cheapest call (`stat /`) already costs many waits: project, branch, commit rows, each its own statement | One statement for the per-call context | 18 trips for `stat /`: 214 ms at +10 ms vs 0.8 ms on SQLite; open (#818) |

### Message shape

| # | Pattern | How to spot it | Fix | LayerFS cost seen |
| --- | --- | --- | --- | --- |
| 7 | Very large statements on a long-lived connection | One statement binds a whole batch; the driver keeps buffers at peak size | Split into statements with a named byte bound inside the same flight | Retained memory after a Commit 58,708 → 72,992 KiB; 57,556 KiB after splitting to ≤ 256 KiB; fixed |
| 8 | Locate, then read, as two waits | A lookup followed at once by a fetch of what it returned | Pipeline per level; join only where the locate is still its own wait, and count first | Joining moved 568 → 569 trips where locates were already batched; worth it only on an uncached reader; lesson |

### The fix exists, elsewhere

| # | Pattern | How to spot it | Fix | LayerFS cost seen |
| --- | --- | --- | --- | --- |
| 15 | A batched helper that serves one route only | A batched or joined form of a read exists, called from one place | Search for the batched sibling and list its callers; route the slow paths through it | No count of its own: the unused half of patterns 8, 10, 11 and 14; open (#818) |

## How to use it

**In review**, ask of the diff:

1. Does any loop await one call per item, container, page or value?
2. Does any phase read what an earlier phase read, or what the call already computed?
3. Does a delete or metadata-only change read content or a subtree it does not need?
4. How many transactions or flights does one batch send?
5. What is the largest single message the connection can send, and what bounds it?
6. Is every window bounded by rows or bytes, never by the whole job?
7. What does the cheapest call cost, and is it paid again per version or per item?
8. Does a batched form of this read already exist on another route?
9. Were the counts taken cold, by role, above every cache and threshold, flat and nested?

**In diagnosis**, match the symptom:

| Symptom | Patterns |
| --- | --- |
| Waits grow with the number of changed items at fixed depth | 1, 2, 3, 5, 9 |
| Fine at 1k, slow at 10k | 4, 10 |
| Waits grow with history length | 12 |
| A tiny call costs tens of waits | 13, 14 |
| As slow in-process as remote | 6: local work, needs a design change |
| Memory rose after a round-trip cut | 7 |
| Fewer statements, same waits | 8 |

**Prioritize** by measured cost first, then by how many call sites share the shape. A
shape that recurs across many routes (15) is a signal for a shared helper, and possibly
for a macro change ([macro-design.md](macro-design.md)).

## Don't

- Don't count statements as progress; count sequential waits.
- Don't size a cache or window to the whole job to remove rereads; that is a memory
  trade-off with no bound ([hidden-constraints.md](../prove/hidden-constraints.md)).
- Don't batch a shape that is local work (pattern 6); it cuts waits, not reading.
- Don't judge a shape on loopback or warm; both hide it.

## Checklist

- [ ] Every loop with a call inside identified; batched per level in bounded windows
- [ ] No phase rereads what an earlier phase or the call already knew
- [ ] Deletes and metadata-only changes read nothing they do not need
- [ ] One flight per write batch; largest message bounded by a named limit
- [ ] Fixed cost of the cheapest call counted
- [ ] Existing batched helpers searched before writing a new one
- [ ] Counts cold, by role, above every threshold, with a latency arm

## Sources

- [Costly patterns lesson](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md)
  (full catalog with code locations and evidence),
  [round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md).
- Issues and PRs: [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#815](https://github.com/Ephemeral-AI-Lab/layerfs/issues/815),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [#818](https://github.com/Ephemeral-AI-Lab/layerfs/issues/818),
  [#824](https://github.com/Ephemeral-AI-Lab/layerfs/issues/824),
  [PR #820](https://github.com/Ephemeral-AI-Lab/layerfs/pull/820),
  [PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822).
- Related: [round-trips-and-databases.md](round-trips-and-databases.md),
  [micro-optimizations.md](micro-optimizations.md),
  [end-to-end-example.md](../end-to-end-example.md).
