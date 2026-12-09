# Field lessons: 13 real LayerFS incidents

Real optimization traps distilled from LayerFS history — overturned measurements, rejected speedups, hidden costs, and subtle correctness failures. Read beside the stage references to avoid repeating them.

## Quick index by failure mode, stage, and scale

| Failure mode | Lessons (`stage / scale`) |
| --- | --- |
| **Measurement & diagnosis traps** | [#1 Shared counters](#1-shared-counters-can-invent-scaling) *(diagnose/micro)* · [#2 Harness memory](#2-subtract-the-harness-before-the-product) *(prove/both)* · [#3 Negative-control constants](#3-test-the-constant-before-blaming-it) *(diagnose/micro)* · [#4 Coldness cache domain](#4-coldness-has-a-cache-domain) *(prove/both)* · [#5 Idle-time sync cost](#5-cost-can-depend-on-idle-time) *(diagnose/micro)* |
| **Hidden trade-offs** | [#6 Wrong cache layer](#6-a-cache-can-hit-the-wrong-layer) *(improve/micro)* · [#7 Fewer transactions](#7-fewer-transactions-can-cost-more) *(trade-off/micro)* · [#8 Logical vs physical layout](#8-logical-layouts-fail-under-write-concurrency) *(improve/macro)* · [#9 Logical vs allocated bytes](#9-logical-bytes-are-not-allocated-bytes) *(prove/macro)* · [#10 Format vs speedup](#10-a-real-speedup-can-still-be-the-wrong-trade-off) *(trade-off/macro)* · [#11 Peer kernel memory](#11-a-bigger-window-spends-the-peers-memory) *(trade-off/macro)* |
| **Correctness quietly dropped** | [#12 Mtimes are cache semantics](#12-mtimes-are-cache-semantics) *(improve/micro)* · [#13 Authoritative data ≠ cache](#13-authoritative-data-is-not-a-cache) *(prove/macro)* |

---

## Measurement & diagnosis traps

### 1. Shared counters can invent scaling
- **Rule:** Prove per-call attribution under concurrency before trusting a scaling exponent; separate dimensions that merely grow together (tree size vs direct parent width). *(→ [diagnose.md](diagnose.md), [concurrency.md](concurrency.md))*
- **Incident (`#367`):** One-file `fs.rm` showed a SQL VM-step exponent of `1.573` (vs `0.05` limit) as tree size grew. The trace was a delta of shared Store session totals absorbing overlapping calls. Own-work windows dropped the exponent to `0.03` (7,831 → 7,963 steps across 1.70× tree growth). The real remaining cost scaled only with direct parent width (24–211 entries), solved outside the lane by remembering `subdirs` for ≤ 256 changed dirs per Commit. *(Caveat: own-work exponent was not replayed as a formal gate; a separate cold-process trend ~0.6 remained open.)*

### 2. Subtract the harness before the product
- **Rule:** A lifetime RSS peak is not product memory. Subtract pre-timer fixture/oracle residency, attribute remaining owners, compare full eligible ranges (never worst-old vs best-new endpoints), and don't credit a multi-step harness rewrite to the product. *(→ [measurement.md](measurement.md))*
- **Incident (`#226`):** A 100k-entry row peaked at `1,050.7 MB` RSS, but `1,013.2 MB` (96%) was already resident before the timer; the measured-region increment was `37.5 MB` (7.46% of 502.9 MB canonical bytes) and still mixed Store + harness owners. Streaming fixtures/plans cut eligible peaks from `153–168 MB` to `105.8–108.3 MB`, still `22.6 MB` over the `83.1 MB` target (~10.4 MB still harness-owned). Accepted with target left open.

### 3. Test the constant before blaming it
- **Rule:** Vary a plausible constant as a cheap negative control before "fixing" it. A reverted prototype proves a mechanism, not a landed repair; never credit a later commit whose counters did not move. *(→ [diagnose.md](diagnose.md), [concurrency.md](concurrency.md))*
- **Incident (`#272`, `PR #770`, `layerfs-project#311`):** Mounted 64 MiB sequential read regressed from `20` to `141` Store demands. `BATCH_BYTES = 512 KiB` looked guilty arithmetically, but bumping it to 1/4/8 MiB kept demands at `141`/`140` — it belonged to GC, not reads. Instrumentation revealed two FUSE workers delivering 128 KiB reads out of order, breaking exact-adjacency stream matching (127 missed continuations). A prototype cut demands to `20`/`27` but broke second-pass read-ahead and was reverted; a later P4a commit (`edca02a547`) showed `20 → 20` on normal `cat` and could not be credited. Final causality stayed honestly open.

### 4. Coldness has a cache domain
- **Rule:** Prove coldness positively across the exact producer-to-consumer data flow inside the timed operation. Evicting initial inputs doesn't prove command-created bytes are cold, and "no warning logged" is not proof. *(→ [measurement.md](measurement.md))*
- **Incident (`#286` `r044`):** Nine Workspace-write cells passed cold checks on initial Store/history pages (0/0 resident before launch, host device-read floor met). Audit found that Exec wrote private-backing bytes later read by Commit in the same command, and the evaluator used `cache_eligible = not cache_reasons`. All 9 rows kept `9/9 PASS` functionally, while numeric cold eligibility was corrected to `9/9 INELIGIBLE` without resampling.

### 5. Cost can depend on idle time
- **Rule:** Synchronization, quiescence, and kernel grace-period costs depend on arrival spacing; back-to-back loops hide idle-gap waits. Profile lock mode (writer vs reader) and measure at production cadence. *(→ [diagnose.md](diagnose.md), [concurrency.md](concurrency.md))*
- **Incident (`PR #719`, `layerfs-project#182`):** Writing PIDs to `cgroup.procs` acquired `cgroup_threadgroup_rwsem` as a writer, triggering RCU grace-period waits (`4–34 ms`) after 0.3–1 s idle gaps. Creating processes directly via `clone3(CLONE_INTO_CGROUP)` takes a reader lock: untraced execs after 1 s idle fell `49.1 → 28.1 ms` (Docker), `68.8 → 18.6 ms` (Lima), `28.5 → 24.8 ms` (Apple Container), with traced join medians `19.6 → 0.3 ms`, `5.5 → 0.2 ms`, `6.7 → 0.4 ms` (no silent fallback on `ENOSYS`/`EPERM`; native Linux x86_64 `NOT_RUN`).

---

## Hidden trade-offs

### 6. A cache can hit the wrong layer
- **Rule:** Cache at or above the layer that dominates cost, not merely the bytes easiest to store; test both alone and on top of existing caches. *(→ [databases-and-round-trips.md](databases-and-round-trips.md), [trade-offs.md](trade-offs.md))*
- **Incident (`#359`):** A shared pack-tier cache eliminated whole-pack reads (`0 B`), yet `ls -l` (10k entries) and `find` barely moved (`40,551 → 40,442` and `39,624 → 37,506` statements) because ~40,000 per-object *locate* calls sat above the pack layer, and `vitest` still read 5.4 MB of ranges. Beside a 64 MiB `CanonicalCache`, warm statements were already ~0 while `vitest` RSS rose `57.5 → 71.9 MB` (point sample). Dropped.

### 7. Fewer transactions can cost more
- **Rule:** Batching trades fewer transaction boundaries for larger transactions, longer lock holds, and higher RAM. A dropped counter does not prove the caller got faster. *(→ [trade-offs.md](trade-offs.md), [concurrency.md](concurrency.md))*
- **Incident (`#237`):** Grouping 10k-file waves cut `SaveOutcome.commits` `80 → 7` (−91%, meeting target ≤ 8) and waves `75 → 5`, yet caller wall time **slowed** `+75.1 ms` (`1.364 → 1.440 s`, throughput `219.9 → 208.4 MB/s`), max transaction grew `8.5 → 134.2 MB` (`634 → 8,354` rows), longest arbitration hold rose `22.3 → 267.9 ms`, and sampled max RSS jumped `4.12×` (`60.0 → 247.1 MB`). Rejected. *(Caveat: exploratory, `admission_eligible=false`, apparent Store +1.07 MB while `st_blocks` unchanged.)*

### 8. Logical layouts fail under write concurrency
- **Rule:** Static row width ignores index maintenance, tuple movement, WAL, vacuum dependence, and crash rules. Test storage layouts under concurrent writers. *(→ [databases-and-round-trips.md](databases-and-round-trips.md), [concurrency.md](concurrency.md))*
- **Incident (`PR #595`, `PR #596`):** Shrinking PostgreSQL `object_location` rejected in-place hash buckets (4-writer throughput collapsed `724 → 80 tx/s`, table exploded `3.7 → 1,179 MB` in 15 s, WAL `2.7×`), vacuum-dependent two-tier layouts, surrogate ordinals (`+1.1 MB`), `UNLOGGED` tables (crash loss), BRIN, and 8,100 B PLAIN chunks (`+0.8 MB`). The modest winner — narrow rows + non-unique 8 B `int8` prefix index + heap recheck + `INSERT ... WHERE NOT EXISTS` inside the existing lane — cut `object_location` `9.63 → 5.79 MB` (PG/SQLite `1.33× → 1.09×`, validated `1.07–1.10×`).

### 9. Logical bytes are not allocated bytes
- **Rule:** Disk-size claims require measuring physical allocated blocks (`st_blocks`) and extent geometry, not logical compressed bytes. Never promote a diagnostic estimate to a candidate result, and distinguish relaxed tolerances from strict passes. *(→ [audit-and-land.md](audit-and-land.md), [trade-offs.md](trade-offs.md))*
- **Incident (`#286`):** Level-12 codec cut logical pack bytes by `322 KiB`, yet strict allocated bytes hit `84.76 MB` vs `83.95 MB` gate (missed by `811 KiB`) because APFS jumped a `16.78 MB` extent on `217 KiB` apparent growth — reverted. Linux needed `FALLOC_FL_KEEP_SIZE` so `posix_fallocate` wouldn't extend EOF; the corrected v3 run timed out at `170 s`. Final v4 (levels 3/1) passed only an owner-approved 110% tolerance (`86.18 MB`, `+2.66%` over strict target; time `INELIGIBLE`).

### 10. A real speedup can still be the wrong trade-off
- **Rule:** Persistent-format compatibility, hash identity, migration, reserved padding, and test-helper validity all count against a hot-path speedup. Meet or explain preregistered predictions. *(→ [trade-offs.md](trade-offs.md), [correctness.md](correctness.md))*
- **Incident (`#209`, `PR #206`):** Reserved-directory + append-only-tail packs cut dirty pages/COMMIT `34.16 → 3.35` (10.2×) and `commit_ns` `2.94 → 1.39 s` (−52.8%, diagnostic pair). Yet it missed preregistered predictions (`≤ 1.0 s` commit, `−2.5 to −3.2 s` op vs `−1.30 s` actual), broke Store hash + bidirectional format compatibility (`FORMAT_PROFILE 1→2`, `SCHEMA_VERSION 7→8`), reserved `1.6%` + up to `32 KiB` padding per pack, and silently broke 4 tamper-check helpers that corrupted padding instead of live bytes. Reverted and closed by owner.

### 11. A bigger window spends the peer's memory
- **Rule:** A protocol transfer/buffer window allocates memory on **both** endpoints; when the peer is a kernel client, that cost sits outside your process RSS and can regress small writes and metadata. *(→ [trade-offs.md](trade-offs.md), [databases-and-round-trips.md](databases-and-round-trips.md))*
- **Incident (`PR #606`):** macOS XNU ties NFS cache block size to `max(rsize, wsize)` up to 1 MiB. A 1 MiB `wsize` experiment meant 2,000 small-file writes touched `2,000 × 1 MiB` (2 GiB modelled buffer blocks), slowed 4 B writes from `12.4 µs` (128 KiB) to `56.9 µs` (1 MiB), and regressed create (`+51.1%`), `rm` (`+24.9%`), and git (`+31.2%`) diagnostics (after isolating an unrelated AppleDouble `wcc_data` regression). Merged 256 KiB `TRANSFER_WINDOW == WRITE_WINDOW` instead (`READ_WINDOW` kept 128 KiB; note combined 4-PR stack timings cannot be attributed to `PR #606` alone).

---

## Correctness quietly dropped

### 12. Mtimes are cache semantics
- **Rule:** File `mtime` is a semantic contract, not cosmetic metadata. Choose per boundary: preserve for faithful history / bytecode validation, or stamp against the build-comparison snapshot so downstream builds don't reuse stale outputs. *(→ [correctness.md](correctness.md))*
- **Incidents (`PR #610`, `#903`, `#905`, `PR #912`, `PR #921`):** Preserving `mtime` during unpack let Python validate 21 bytecode files (`0 stale`; import `63.8 → 26.6 ms` diagnostic). Conversely, carrying an old source `mtime` across a merge made a mounted Cargo build see the changed source as older than the existing binary and keep printing `old`. Fixed per boundary: merges stamp changed files with merge clock (`PR #912`), publishes prepare Layer mtimes against previous `main` (`PR #921`), and export stays faithful by default with opt-in `--build-against`.

### 13. Authoritative data is not a cache
- **Rule:** Eviction is safe only for recomputable data. Silently evicting authoritative user metadata turns a cap into silent data loss hidden behind zero exit codes; use explicit pre-admission refusal or owned disk spill, and verify retention after client caches expire. *(→ [correctness.md](correctness.md), [hidden-constraints.md](hidden-constraints.md))*
- **Incident (`PR #636`, `PR #713`, `PR #714`, `PR #722`, `layerfs-project#331`):** Export-local macOS NFS AppleDouble companions are ephemeral yet authoritative while mounted. Baseline refused copy 4,096 (`EPERM`). An LRU-eviction prototype made `4,300/4,300` copies exit 0, but post-cache-expiry scans found `208/4,300` (4 KiB) and `204/4,300` (1 MiB) had silently lost xattrs. Final design bounds RAM (`32 MiB` resident, scoped owner-approved `HELD` 65,536 waiver), follows inode/hard-link ownership, and spills bodies to disk (`5,000/5,000` byte-identical in `29.4 s`; disk errors remain explicit).
