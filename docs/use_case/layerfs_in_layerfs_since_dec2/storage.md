# LayerFS in LayerFS storage: 3 TiB of trees in 100 GiB

> **Status:** Research; informative and not a product contract. Measured
> on 2026-12-12 at 06:09 UTC with read-only queries.

Both Stores keep every Branch and every Commit since the lab began; neither
was compacted. See [Sources and method](README.md#sources-and-method) for
how each number was counted.

## The Stores' totals

Each Store keeps a totals row (`layerfs.store_totals`), added to by every
new Commit and Layer of every project in it:

| Measure | Store `lab` (all projects) | Store `build` |
| --- | ---: | ---: |
| `logical` | 1,256,631,616,980 | 2,189,810,338,321 |
| `canonical` | 6,134,716,945 | 367,828,230,009 |
| `stored` | 2,682,399,610 | 98,331,899,457 |
| `metadata` (part of stored) | 19,109,541 | 843,176,906 |
| Database size | 2,873,194,163 | 104,587,794,099 |
| logical / canonical (dedupe) | 205× | 6.0× |
| canonical / stored (compression) | 2.3× | 3.7× |

Logical counts every Commit's whole tree, so dedupe mostly measures how
much one Commit repeats the one before. In git terms, canonical is close
to the size of every distinct object before zlib, and stored is close to
the size of the packfiles.

## Commits by day

Source, project `lab/layerfs`:

| Day | Commits | Branches | Sum of trees | New stored |
| --- | ---: | ---: | ---: | ---: |
| 12-02 | 3 | 3 | 664 MiB | 558 KiB |
| 12-03 | 1,228 | 47 | 268 GiB | 7.4 MiB |
| 12-04 | 809 | 99 | 180 GiB | 227 MiB |
| 12-05 | 435 | 84 | 80 GiB | 3.2 MiB |
| 12-06 | 26 | 13 | 4.8 GiB | 1.6 MiB |
| 12-07 | 1,041 | 51 | 197 GiB | 7.3 MiB |
| 12-08 | 430 | 36 | 87 GiB | 12 MiB |
| 12-09 | 787 | 28 | 166 GiB | 9.7 MiB |
| 12-11 | 35 | 14 | 13 GiB | 583 MiB |
| 12-12 | 8 | 5 | 7.8 GiB | 460 KiB |

A source Commit's tree is 186 MiB to 1,005 MiB (median 216 MiB). The median
Commit stored 647 bytes of new data; the mean is 182 KiB. Three Commits
account for most of the two large days: a bisect tree checked out on
2026-12-04 (223 MB) and two syncs with GitHub `main` on 2026-12-11 (264 MB
and 315 MB), which bring in a whole range of upstream changes, `.git`
objects included. Ordinary edits store bytes to kilobytes.

Build output, project `build/layerfs-target`:

| Day | Commits | Branches | Sum of trees | New stored |
| --- | ---: | ---: | ---: | ---: |
| 12-03 | 2 | 2 | 9.4 GiB | 1.9 GiB |
| 12-04 | 11 | 4 | 542 GiB | 15 GiB |
| 12-05 | 1 | 1 | 61 GiB | 5.5 GiB |
| 12-08 | 16 | 5 | 658 GiB | 31 GiB |
| 12-09 | 7 | 1 | 367 GiB | 22 GiB |
| 12-11 | 9 | 5 | 402 GiB | 17 GiB |

## Build Branches

Every build Branch with a Commit, by new stored bytes:

| Build Branch | What it is | Commits | Head tree | Sum of trees | New stored |
| --- | --- | ---: | ---: | ---: | ---: |
| `lane-l1` | Linux build lane, warm from task to task | 11 | 56 GiB | 526 GiB | 34 GiB |
| `bl` | `main` baseline builds | 4 | 61 GiB | 219 GiB | 24 GiB |
| `linker-speed` | linker comparison builds | 8 | 51 GiB | 405 GiB | 8.3 GiB |
| `rtb` | rebuild-cost probe | 3 | 40 GiB | 120 GiB | 7.4 GiB |
| `ex378-rust` | build and warm rebuild probe | 2 | 34 GiB | 66 GiB | 5.1 GiB |
| `lane-m1` | macOS build lane | 2 | 13 GiB | 26 GiB | 4.7 GiB |
| `fix12-target` | one task's test build | 1 | 40 GiB | 40 GiB | 2.3 GiB |
| `mac-base` | macOS warm base | 1 | 4.0 GiB | 4.0 GiB | 1.1 GiB |
| `stats-path` | one task's build | 1 | 58 GiB | 58 GiB | 1.0 GiB |
| `cprobe-new` | commit probe, new content | 4 | 56 GiB | 219 GiB | 1.0 GiB |
| `base-lto` | Linux warm base | 1 | 5.4 GiB | 5.4 GiB | 837 MiB |
| `stats-path-pub` | the same task's build after merging `main` | 2 | 59 GiB | 117 GiB | 756 MiB |
| `diag-fix` | one task's test build | 1 | 6.3 GiB | 6.3 GiB | 353 MiB |
| `rt-linux-20261209` | Linux release runtime build | 1 | 6.1 GiB | 6.1 GiB | 161 MiB |
| `cprobe-dup` | commit probe, duplicate content | 4 | 56 GiB | 219 GiB | 232 KiB |

`lane-l1` shows one warm line of builds. Over 11 Commits on 2026-12-08 and
2026-12-09, by several agents, each rebuild stored 36 MB to 6.0 GB: tens
of MB when the source barely changed, a few GB after a deep change or a
merge of `main`.

## Why it is cheap

- **A Branch is a name for a Commit.** Forking copies nothing, so the 82
  live build Branches, most of them forks with no Commit of their own, and
  the 211 live source Branches cost a few history rows each.
- **Objects are content-addressed.** A file that did not change is the same
  object in every Commit that holds it, so a source Commit stores only the
  files it changed and the tree pages above them: a median of 647 bytes.
- **Changed objects are delta-encoded and compressed.** In Store `build`,
  368 GB of new canonical bytes became 98 GB stored.
- **One warm build Branch per builder.** Builds along one Branch are
  incremental, so consecutive `target/` trees differ in a few crates and
  share almost all their storage; committing the same tree again
  (`cprobe-dup`) stores almost nothing.

## What the Stores do not hold

The Stores hold committed trees only. These live elsewhere and were not
counted:

- a Workspace's uncommitted changes, in its overlay file inside the
  Sandbox, deleted at unmount;
- the Sandboxes' homes: the Cargo registry, logs and scratch;
- the macOS lanes' local target folders, outside any mount;
- the Sandbox images.
