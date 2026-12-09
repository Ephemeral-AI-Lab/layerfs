# End-to-end walkthrough: cutting a Commit's round trips

One real LayerFS optimization (`#810`, `#815`, `#816`, `PR #821`, `PR #822`) traced through every stage, showing the tempting shortcut that would have failed at each step.

## 1. Symptom & Diagnose ([diagnose.md](diagnose.md))

After adding PostgreSQL behind the same Store seam as in-process SQLite, Commits slowed sharply (measured, cold local PG, 1 sample; caveat: the 5,309 and 26,740 "before" counts came from an older harness with statement logging on and hold to order of magnitude only):
- `B1` (`npm install`, 10,002 files): **5,309 round trips, 5.9 s** vs 2.1 s SQLite.
- `C4` (1,000 deep edits): **4,851 trips, 5.0 s** vs 0.88 s SQLite.
- `C4s4` (add 10k files in 3,942 dirs): **26,740 trips, 17.8 s** on loopback.

1. **Split by phase & role:** client round-trip counters placed the waits in Commit construction (before the publication lane), not publish.
2. **Name the carried assumption:** code written for in-process SQLite (microsecond lookups) looked up each changed dir, chain base, inode, and file base on demand — each a sequential network wait on PostgreSQL.
3. **Cause sentence:** *"Construction of C4s4 spends 26,740 round trips because each changed directory and file is read one dependent lookup at a time, and four phases reread the same pages; expected `≈ levels × windows` because the change list already names every changed item."*
4. **Find thresholds & add latency:** a 512 KiB cache overflowed at ~1,000 files, causing 4 phases to reread (`1,164 + 114 + 1,084 + 1,084` reads). On loopback, 729 vs 270 trips looked identical (`1,731` vs `1,725 ms`), while `+10.6 ms` latency exposed `8,426` vs `3,924 ms` ([count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md)).

## 2. Scale & Phase 1 Improve ([micro-optimizations.md](micro-optimizations.md), [databases-and-round-trips.md](databases-and-round-trips.md))

- **Scale:** Micro — the path-copying data model already made Commit `O(change × depth)`; only the access pattern was wrong.
- **Mechanisms landed (one per commit):**
  - Fetch changed dirs and chain bases **one tree level per bounded window** (≤ 128 dirs/statement).
  - **Read each page once** and pass facts forward via a bounded per-window cache (never sized to the whole Commit).
  - Send dependent pack upload + row registration as **one fenced pipelined flight**.
  - **Drop no-gain work:** joining locate + read moved `568 → 569` trips, with `472` statements in both arms (`#815`), because locates were already batched → dropped.

## 3. Hidden trade-off caught & removed ([trade-offs.md](trade-offs.md))

Larger batched statements made `tokio-postgres` retain batch-sized buffers per writer connection: retained RSS after Commit jumped `58,708 → 72,992 KiB`, and one cell's peak RSS hit `+10.36%` against a `+10%` cap. It was reported **exactly** (not rounded to "about 10%"). Splitting inserts into `≤ 256 KiB` statements **inside the same round trip** brought retained RSS to `57,556 KiB` and peak RSS to `+2%`, making the change free again (`PR #822`).

*(A separate read-path optimization — catalog ancestor lists, `+20%` locator bytes for `1,247 → 257` cold-read trips — was an explicit Phase 2 trade-off gated to PostgreSQL only, `PR #774`.)*

## 4. Prove & Land ([correctness.md](correctness.md), [measurement.md](measurement.md), [audit-and-land.md](audit-and-land.md))

- **Byte-identical control match:** same root identity and stored/inserted/reused counts on SQLite & PostgreSQL; caught and fixed a reorder that published a Save while a referenced file was still deferred (`PR #821`).
- **Fault sweep:** dropped/killed every server message across **202 Commit positions**; one attempt, no retries.
- **SQLite pinned unchanged**; two stale count pins caught by the full pre-merge test pass (`PR #822`).
- **Like-for-like caps:** `≤ 40` trip caps came from warm counts; cold baseline read `82–90`, so the owner waived them instead of chasing uninvolved reader trips.
- **Landed results (cold local PG, 1 sample):** `B1` `5,309 → 270` trips (1.72 s; `+10.6 ms` added 2,199 ms < `270 × 10.6`); `C4s4` `26,740 → 203`; `C4` `4,851 → 91` (1.0 s).

## What each step looks like done badly

| Step | Tempting shortcut | Why it fails |
| --- | --- | --- |
| Diagnose | Judge on loopback | 729 and 270 trips timed identically (1,731 vs 1,725 ms) |
| Diagnose | Test only small inputs | 512 KiB cache hid cross-phase rereads below ~1,000 files |
| Improve | Join every pair of statements | 568 → 569 trips: statements stayed at 472 in both arms, waits did not drop |
| Improve | Size cache to the whole Commit | `O(N)` memory — a cap waiting for a bigger change |
| Trade-off | Ignore retained driver buffers | +14 MiB retained per writer × every concurrent writer |
| Prove | Round `+10.36%` to "about 10%" | Hides a failed memory cap |
| Prove | Chase warm-counted caps cold | Builds work targeting trips the change never touched |
| Land | Bundle all changes in one commit | Hides the no-gain join and per-mechanism effects |
