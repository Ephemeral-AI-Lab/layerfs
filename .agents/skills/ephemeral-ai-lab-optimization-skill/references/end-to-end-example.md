# End to end: cutting a Commit's round trips

Use this to see the whole skill applied to one real problem, from the first symptom to
the merged change: diagnose, improve, trade-off, prove, land. Each step links the
reference that covers it in depth.

LayerFS terms: a **Workspace** is a mounted writable view for one agent call; the
**Store** is the one database holding committed history (SQLite in-process, or
PostgreSQL over the network); a **Commit** saves a Workspace's changes into the Store.

## 1. The symptom

After LayerFS added PostgreSQL as a second Store backend, Commits on it were several
times slower than on SQLite (measured, one sample each,
[#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810)):

| Case | PostgreSQL | SQLite |
| --- | --- | --- |
| B1: Commit of an `npm install`, 10,002 files | 5,309 round trips, 5.9 s | 2.1 s |
| C4: 1,000 edits across a deep tree | 4,851 round trips, 5.0 s | 0.88 s |
| C4s4: add 10,000 files in 3,942 directories | 26,740 round trips, 17.8 s on loopback | — |

## 2. Diagnose

**Instrument and count** ([detecting-slowness.md](diagnose/detecting-slowness.md)). The
Store already counted client round trips, statements and connects per call. Counted by
role (writer, readers) and by phase, the trips sat in Commit construction, before the
publication lane, not in the publish itself.

**Name the carried assumption** ([carried-assumptions.md](diagnose/carried-assumptions.md)).
The construction code was written when the Store was in-process SQLite, where a lookup
is a function call. It located and read each changed directory's page, its chain bases,
its inode values and each changed file's base when it reached them. On PostgreSQL each
of those was a round trip waiting for the one before.

**Write the cause sentence:**

```text
Construction of C4s4 spends 26,740 round trips because each changed directory and file
is read when reached, one dependent lookup at a time, and four phases reread the same
pages; expected about levels × windows, because the change list already names every
changed directory and file.
```

**Look for thresholds.** A 512 KiB kept-value cache overflowed at about 1,000 changed
files, so four phases each walked the same roots again: C4 paid 1,164 + 114 + 1,084 +
1,084 inode value reads. Below 1,000 files the rereads were invisible.

**Add latency.** On loopback, an arm at 729 round trips and an arm at 270 took 1,731 and
1,725 ms: time said nothing changed. At +10.6 ms they took 8,426 and 3,924 ms. Loopback
recreates the in-process price list; a latency arm shows the real one
([count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md)).

## 3. Macro or micro?

Micro ([micro-optimizations.md](improve/micro-optimizations.md)). The data model already
made a Commit cost the change (path copying over stable identities,
[macro-design.md](improve/macro-design.md)); only the access pattern was wrong. The
reads depended on each other by tree level only, so they could be asked for one level
at a time. No Store format change was needed.

## 4. Improve: Phase 1

Each mechanism was its own change with its own counter
([round-trips-and-databases.md](improve/round-trips-and-databases.md)):

- **Read by level, in bounded windows.** Collect the directories and files the change
  list names; fetch pages for up to 128 directories per statement, then their chain
  bases a level at a time.
- **Read each page once.** Keep what construction read and hand it to the later phases,
  in a bounded per-window cache, instead of one sized to the whole Commit.
- **Send dependent writes as one flight.** Pack upload and row registration in one
  fenced pipelined message.
- **Drop what did not help.** Joining "locate" and "read" into one statement moved 568
  trips to 569, with 472 statements in both arms: the locates were already batched.
  It was dropped
  ([#815](https://github.com/Ephemeral-AI-Lab/layerfs/issues/815)).

## 5. A hidden trade-off found, and removed

Fewer round trips meant bigger messages. The PostgreSQL driver keeps its buffers at
their largest size for the connection's life, so memory retained after a Commit went
58,708 → 72,992 KiB (measured). That was a RAM-for-speed trade-off nobody had chosen
([hidden-trade-offs.md](trade-off/hidden-trade-offs.md)). Splitting large inserts into
statements of at most 256 KiB, still in the same round trip, brought it to 57,556 KiB,
and the change was free again
([PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822)).

Peak RSS on one case had read +10.36% against a +10% limit. It was reported exactly,
not rounded to "about 10%"; after the split it measured +2%.

A separate change on the read path was a deliberate trade-off, gated to PostgreSQL:
ancestor lists in the catalog (+20% locator bytes for 1,247 → 257 round trips on cold
reads). See [choosing-a-trade-off.md](trade-off/choosing-a-trade-off.md).

## 6. Prove

([correctness-of-a-speedup.md](prove/correctness-of-a-speedup.md),
[honest-measurement.md](prove/honest-measurement.md))

- **Same bytes.** Every arm stored the same result identity and the same stored,
  inserted and reused counts as the control. One reorder had published a save while a
  file it referenced was still deferred; it was caught and fixed
  ([PR #821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821)).
- **Fault sweeps.** Every server message of every new flight was dropped and killed in
  turn: 202 Commit positions passed. One attempt; a lost reply is reported, never resent.
- **SQLite unchanged.** Its statement counts stayed pinned by tests.
- **Pins moved only with a cause.** Two stale count pins were caught by the full test
  pass before merge (PR #822).
- **Targets counted the same way.** Caps of ≤ 40 round trips had been set from warm
  counts. Cold, the unchanged baseline measured 90 and 82, so the caps were counted
  another way; the owner waived them instead of commissioning new work to chase them
  ([state the cache behind a cap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/state-the-cache-behind-a-cap.md)).

## 7. Land

([landing-an-optimization.md](prove/landing-an-optimization.md))

One mechanism per commit, each measured cold against current `main`, one sample per
arm. The results (measured, cold local PostgreSQL):

| Case | Before | After |
| --- | ---: | ---: |
| B1 `npm install` Commit | 5,309 trips | 270 trips, 1.72 s |
| C4s4 10k files in 3,942 directories | 26,740 trips | 203 trips |
| C4 1,000 deep edits | 4,851 trips | 91 trips, 1.0 s |

At +10.6 ms latency, B1's 270 trips added 2,199 ms, under 270 × 10.6 ms: added time
followed the remaining waits. The rules learned went into the repository's lessons
([round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md),
[rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md)).

## What each step would have looked like done badly

| Step | Tempting shortcut | Why it fails |
| --- | --- | --- |
| Diagnose | Judge on loopback | 729 and 270 trips looked identical |
| Diagnose | Test only small changes | The cache threshold at ~1,000 files hid the rereads |
| Improve | Join every pair of statements | 568 → 569 trips: statements fell, waits did not |
| Improve | Grow the cache to the whole Commit | Memory sized by input: a cap waiting for a bigger change |
| Trade-off | Accept the retained buffers | About 14 MiB more retained per writer process, × every writer |
| Prove | Round +10.36% to "about 10%" | The limit looks met; the trade-off is hidden |
| Prove | Chase warm-counted caps cold | New work aimed at a target counted another way |
| Land | One commit for everything | No mechanism's own gain known; the no-gain join rides along |

## Sources

- Issues and PRs: [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#815](https://github.com/Ephemeral-AI-Lab/layerfs/issues/815),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [PR #821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821),
  [PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822).
- Lessons: [round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md),
  [costly patterns](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/costly-patterns.md),
  [rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md),
  [count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md),
  [state the cache behind a cap](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/state-the-cache-behind-a-cap.md).
