# Quarry v4 storage: 79.3 GB of trees in a 4.78 GB file

> **Status:** Research; informative and not a product contract. Measured
> on 2026-12-12 after the run, with read-only calls.

Store `qv3` holds both Quarry v3 (2026-12-11) and Quarry v4. Each run
committed its cargo `target/` directories as well as its source, so the
Store holds build output too. Nothing was removed and the Store was never
compacted: every Branch and Commit of both runs is still there.

## The Store at the end

From `layerfs store get qv3 --with stats,format --json`:

| Measure | Bytes | In GB |
| --- | ---: | ---: |
| `logical_bytes` | 79,341,506,179 | 79.34 |
| `canonical_bytes` | 16,411,580,908 | 16.41 |
| `stored_bytes` | 4,687,110,741 | 4.69 |
| `metadata_bytes` (part of stored) | 128,977,967 | 0.13 |
| `size` = `file_bytes` (the SQLite file and its WAL) | 4,775,690,240 | 4.78 |
| `reusable_bytes` (free pages in the file) | 0 | 0 |
| `dedupe` = logical / canonical | 4.83× | |
| `compression` = canonical / stored | 3.50× | |
| logical / file size | **16.6×** (computed) | |

The Store is a SQLite Store on the machine `docker`, in format version 5,
the current one. It has two projects: `strata` (source) and
`strata-target` (build output).

## What the byte counts mean

The definitions are in the Store's source and architecture pages; this
section restates them for a git reader.

- **`logical_bytes`** is the size of the whole tree of every Commit, and
  of every Layer (a publication on `main`), added up. A file present,
  unchanged, in 500 Commits counts 500 times. It is what the run would
  take if each Commit were a full copy of its tree: like summing `du` over
  a checkout of every commit in git. It is not the sum of Branch heads.
  Each new Commit and Layer adds its own `logical` to a totals row
  ([SQLite Store, Schema](../../architecture/engine/store/sqlite.md#schema),
  [Store calls](../../architecture/api/sdk/store.md)). Check: the `size`
  of all 1,901 Commits and Layers that `commit list --detail` returns adds
  up to 79,337,271,963 bytes, within 4.2 MB of `logical_bytes` (two
  Commits could not be listed).
- **`canonical_bytes`** counts every distinct object once, in its canonical
  form, before compression or delta encoding. Objects are file contents
  (whole or in chunks) and the pages of the directory and inode trees. An object's id
  is a BLAKE3 hash of its canonical bytes
  ([Objects](../../architecture/core/objects/README.md)), so content that
  many Commits share is one object. Each newly inserted object adds its
  canonical length when it is published.
- **`stored_bytes`** is the total length of the packs written: objects after
  delta encoding against earlier versions and compression
  ([Physical storage](../../architecture/core/physical-storage/README.md)).
  `metadata_bytes` is the part of it in metadata packs.
- **`size`** is the SQLite file with its write-ahead log, from one `stat`.
  The 88.6 MB above `stored_bytes` is SQLite's own tables and indexes:
  history rows, object locations, page slack.
- The two ratios are fixed by the call: `dedupe` divides logical by
  canonical and `compression` divides canonical by stored. Because logical
  counts every Commit's whole tree, `dedupe` mostly measures how much one
  Commit repeats the one before; the Store calls page itself says
  `logical_bytes` "is not a deduplication numerator".

In git terms: canonical is close to the size of every distinct object
before zlib; stored is close to the size of the packfiles.

## Who holds the bytes

`commit list --detail` gives each Commit's tree size and the bytes its
save added (`new_canonical_bytes`, `new_stored_bytes`,
[Commit calls](../../architecture/api/sdk/commit.md)). Summed over every
Commit of every Branch, by caller (computed):

| Run and project | Commits | Logical (sum of trees) | New canonical | New stored | Logical / stored |
| --- | ---: | ---: | ---: | ---: | ---: |
| v3 source | 495 | 2.31 GB | 15.1 MB | 1.09 MB | 2,114× |
| v3 build output | 153 | 29.99 GB | 2.82 GB | 0.72 GB | 41.6× |
| **v4 source** | **1,117** | **5.13 GB** | **42.1 MB** | **2.41 MB** | **2,124×** |
| **v4 build output** | **73** | **41.66 GB** | **13.53 GB** | **3.96 GB** | **10.5×** |
| Layers on `main` and the two initial Commits | 61 | 0.24 GB | 0 | 0 | — |
| **All** (2 more could not be listed) | 1,901 | 79.34 GB | 16.41 GB | 4.687 GB | 16.9× |

The sums match the Store's totals within a few MB, so every stored byte
is accounted for. What it shows:

- **Source history is nearly free.** v4 made 1,117 source Commits, each a
  full tree of 3.6 to 6.9 MB, and stored 2.4 MB of new data for all of
  them: about 2 KB per Commit. Merges, plumbing Branches and failed
  publishes cost almost nothing.
- **Build output is the cost.** It is 99.9 % of what v4 stored. 73 kept
  builds of cargo `target/` directories took 3.96 GB, 54 MB per kept build
  on average, for 41.7 GB of trees.
- **v4 added about 4.0 GB to the file.** v3's report gives the file as
  739 MB at its end; it is 4.78 GB now. v4's new stored bytes are 3.97 GB.

For scale, the final source tree on `main` is 375 files and 6.9 MB
(`project stats qv3/strata`), up from 224 files and 3.6 MB at v3's end
(`project stats --branch final-verify-1`).

| Project | Branches | v4 | v3 and `main` |
| --- | ---: | ---: | ---: |
| `qv3/strata` | 175 | 104: 11 task, 77 `-pub`, 6 check and verify, 4 experiment, 6 probe and setup | 71 |
| `qv3/strata-target` | 22 | 14 build Branches | 8 |

## Build Branches

The 14 v4 build Branches hold 12.27 GB at their heads alone
(`project stats --branch`, summed). Per Branch, from `commit list
--detail` (computed):

| Build Branch | Commits | Head tree | Sum of trees | New stored |
| --- | ---: | ---: | ---: | ---: |
| `v4-b-parser` | 10 | 1.22 GB | 8.36 GB | 806 MB |
| `v4-b-window` | 13 | 1.16 GB | 7.89 GB | 656 MB |
| `v4-b-json` | 11 | 0.68 GB | 5.00 GB | 298 MB |
| `v4-b-wal` | 6 | 1.25 GB | 4.38 GB | 538 MB |
| `v4-b-schema` | 7 | 1.11 GB | 3.38 GB | 420 MB |
| `v4-b-trigger` | 8 | 0.65 GB | 3.31 GB | 315 MB |
| `v4-b-sorter` | 6 | 0.86 GB | 3.06 GB | 253 MB |
| `v4-b-planner` | 5 | 1.18 GB | 2.78 GB | 418 MB |
| `v4-b-shell` | 5 | 0.77 GB | 2.45 GB | 147 MB |
| `v4-b-main` (shared-build pilot) | 1 | 0.81 GB | 0.81 GB | 107 MB |
| `v4-b-lead` | 1 | 0.25 GB | 0.25 GB | 4 MB |
| three `v4-b-lead-exp-*` (pilot forks) | 0 | 0.71 to 0.81 GB | — | 0 |

The planner's build Branch shows how one line of builds grows:

| Commit | Time | Tree | New canonical | New stored |
| --- | --- | ---: | ---: | ---: |
| `129ff8ab` | 19:46 | 254 MB | 73.8 MB | 22.6 MB |
| `12736adf` | 19:53 | 258 MB | 20.6 MB | 5.1 MB |
| `123bf04a` | 20:23 | 373 MB | 138.5 MB | 46.6 MB |
| `1212432c` | 21:07 | 712 MB | 346.1 MB | 115.0 MB |
| `12d98357` | 21:53 | 1,179 MB | 740.2 MB | 228.9 MB |

The tree grows because cargo keeps old incremental data in `target/`; no
worker pruned it. Each build still stored only what changed since the last
one, compressed.

## Why it is cheap

- **A Branch is a name for a Commit.** Forking copies nothing. The three
  pilot Branches `v4-b-lead-exp-*` hold up to 0.81 GB each and added 0
  bytes; 77 `-pub` Branches and 6 check forks of a 6.9 MB tree cost a few
  history rows each.
- **Objects are content-addressed.** A file that did not change is the same
  object in every Commit that holds it, so a Commit stores only the files
  it changed and the tree pages above them. That is why 1,117 source
  Commits took 2.4 MB.
- **Changed objects are delta-encoded and compressed.** A new version of a
  file is stored against an earlier one where that is smaller, then
  compressed ([Physical storage](../../architecture/core/physical-storage/README.md)).
  For build output this is most of the saving: 13.5 GB of new canonical
  bytes became 3.96 GB stored.
- **One warm build Branch per builder.** The skill says so:
  [work.md › Build](../../../skills/develop-in-layerfs/references/work.md#build).
  Builds along one Branch are incremental, so consecutive `target/` trees
  differ in a few crates and share almost all their storage. Independent
  builds of the same source share little, because compiled output differs
  by path and flags. That is why each worker forked its build Branch once,
  from a warm build of v3's `main`, and kept building on it.

## What the Store does not hold

The Store holds committed trees only. These live elsewhere and were not
measured as bytes:

- A Workspace's uncommitted changes, in its own overlay file inside the
  Sandbox, deleted at unmount.
- The Sandbox's `$HOME`: the cargo registry, logs and scratch, emptied by
  each runtime swap and gone with the Sandbox.
- The Sandbox image.

The docker machine's free disk fell from 84.4 GiB to a low of 71.1 GiB in
the 10-minute samples (`logs/monitor.log`); that covers the Store's growth
and everything above.

## Comparisons

| Run | Store on disk | What it holds |
| --- | ---: | --- |
| Quarry v2 (2026-11-13) | 4.93 GB | one run, 4,330 Commits (v3's report) |
| Quarry v3 (2026-12-11) | 0.74 GB | v3 alone at its end (v3's report) |
| Quarry v3 and v4 (now) | 4.78 GB | both runs, 1,901 Commits and Layers, 197 Branches |

These are not strictly comparable. v2 ran on an older LayerFS through a
different front end (dsh-layerfs and MCP tools) and rebuilt cold on every
build; v3's build directories stayed small (0.23 to 0.32 GB at the heads)
while v4's grew to 1.25 GB.
