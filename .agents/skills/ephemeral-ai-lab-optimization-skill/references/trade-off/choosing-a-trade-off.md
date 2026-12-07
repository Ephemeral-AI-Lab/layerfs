# Choosing a trade-off: which exchanges are acceptable

Use this when the free wins are gone and a change makes one axis better by making another
worse, for example a little more RAM for a lot of speed, or a little speed for a lot less
RAM or disk, and you must decide whether to take it or propose it.

**In short:**

- Measure the exchange rate honestly first: raw before and after on both axes, cold,
  with the percent taken of the whole thing users pay for, not of one component.
- The rate puts the trade-off in a zone. Favourable (gain several times the cost) is a
  candidate. Close (about even) is the owner's call. Unfavourable is refused, and
  about 10:1 against (50% for 5%) is never taken.
- A good rate is necessary, not sufficient. The trade-off must also pass eight conditions:
  the gain is felt, the cost is bounded, it is multiplied out, the right party pays,
  frequency is weighed, it is reversible enough, it holds under concurrency and no
  guarantee is lost.
- Spend what is cheap where you are, protect what multiplies: per-instance RAM on a hot
  path, the user's local disk, stored bytes kept forever.
- Rare, offline or bulk work can trade time for memory. Hot per-call paths rarely can.
- Gate the trade-off to where it pays. The owner approves every trade-off; record the numbers.

Terms: a **Workspace** is a mounted writable view for one agent call; the **Store** is the
one database holding committed history; a **Commit** publishes a Workspace's changes.

## Step 1: measure the exchange rate

- **Both axes, raw and relative.** "Peak RSS 57,236 → 63,164 KiB (+10.36%), wall 661 →
  317 ms (−52%)". A percent without the absolute numbers hides the size of the trade-off.
- **Say what the percent is of.** Take it of what users pay for: end-to-end call time
  (not one phase), whole-process RSS at the supported number of instances, the whole
  stored size. "+20% of the locator catalog" and "+1% of the Store" can describe the
  same bytes, so write the denominator next to the number.
- **Write speed as time saved and as a factor.** "50% faster" is ambiguous. Write
  "−52% time (2.1×)".
- **Cold, same conditions, two sizes.** A cost measured at one size may grow with input;
  a gain measured warm may not exist cold ([honest-measurement.md](../prove/honest-measurement.md)).
- **Apply the floors.** A time change under about 5 ms per call is neither a gain nor a
  loss. A memory cut that costs under 5 ms per call is close to free on the time axis.
  Counters, storage and correctness have no floor.

Then write the rate as **gain : cost**, both in percent of their own totals. For
example, −50% time for +5% RAM is 10:1 in favour; −5% RAM for +50% time is 10:1 against.

## Step 2: place it in a zone

| Zone | Rate (gain : cost) | Examples | Default |
| --- | --- | --- | --- |
| Free | nothing worse | fewer round trips, same bytes and RAM | Phase 1: take it ([micro-optimizations.md](../improve/micro-optimizations.md)) |
| Favourable | about 2:1 or better | 5% RAM for 50% less time; 5% slower for 50% less disk | Candidate: check step 3, recommend accepting, owner approves |
| Close | between about 1:2 and 2:1 | 5% RAM for 5% speed | Owner's call; default no unless the saved axis is the binding limit |
| Unfavourable | about 1:2 or worse | 20% more disk for 5% speed | Refuse unless the owner names the saved axis a hard limit |
| Lopsided | about 1:10 | 50% more RAM or disk for 5% speed; 50% slower for 5% less RAM or disk | Never. Made to hit a target, it is reward hacking |

Only the two anchors are written LayerFS policy: refuse about 50% speed loss for about 5%
storage, and 5% for 5% "can be acceptable when both axes are measured under declared,
comparable conditions" ([measurement workflow §3, item 9](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md)).
The RAM direction rests on an owner ruling: memory must be "bounded and justified for
multi workspace and multi exec workload"
([2026-10-09](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PROMPT-R7-NEXT-AGENT-20261009.md)).
The band edges (2:1, 1:2) are this skill's guidance, not policy. Treat them as where the
burden of proof shifts, not as a pass mark.

## Step 3: the eight conditions

A favourable rate still fails if any of these fails. Check each; write the result down.

| # | Condition | Fails when | LayerFS case |
| --- | --- | --- | --- |
| 1 | **The gain is felt** | It shows only in a counter, only warm, only after an earlier call, or under 5 ms per call | Removing 10,022 statements from a cold 100k-file `find` left wall time 13.75 → 14.03 s: real work removed, no speed to trade for |
| 2 | **The cost is bounded** | The cost grows with input, history or time; "5%" was measured at one size of an O(N) structure | Deferred unlink rows: at most 4,096 per Workspace, ≈ 360 KiB (estimate), exact old path past it. Accepted |
| 3 | **It is multiplied out** | Cost is quoted per instance while it is paid × processes × Workspaces × connections, or forever × copies and backups | Overlay page cache 4 → 32 MiB is 1 GiB → 8 GiB at 256 Workspaces, gain unmeasured. Refused |
| 4 | **The right party pays** | The cost lands where it is dear (a user's local disk, a small machine) while the gain lands elsewhere, or on a deployment where the gain does not exist | Ancestor lists: server catalog bytes on PostgreSQL only; SQLite has no round trip to save and keeps its catalog on the user's disk |
| 5 | **Frequency is weighed** | A per-call hot path is slowed to save memory in a rare path, or a rare path is made to cost RAM all the time | GC mark memory 1.73 GB → 187 MB for a slower, rare rebuild. Accepted |
| 6 | **It is reversible enough** | A permanent format or on-disk change is justified by a margin that would do only for a runtime setting | A new stored column needs a read rule for old data, verification and diagnostics: demand a larger margin |
| 7 | **It holds under concurrency** | It was judged on one serial workload, and many instances contend for the spent axis | glibc `arena_max=2` to cut daemon RSS doubled Commit time with eight busy Workspaces. Refused |
| 8 | **No guarantee is lost** | The "trade-off" is really a cap, a weaker durability or coherence setting, a retry, or a fallback that changes results | See [hidden-constraints.md](../prove/hidden-constraints.md): a cap is not a trade-off, it is a smaller problem |

## Step 4: choose by situation

What is cheap depends on where the work runs and how often. Start from the situation, not
from the axis you happen to have.

| Situation | Usually fine to spend | Usually protect | LayerFS example |
| --- | --- | --- | --- |
| Hot per-call path, many concurrent instances | Small fixed bytes per instance; server-side disk | Per-instance RAM (it multiplies), wall time, threads | Overlay page cache kept at 4 MiB per Workspace; bounded deferred unlinks |
| Latency-bound remote database | Server disk and catalog bytes; bounded batch memory | Sequential round trips | Ancestor lists in the PostgreSQL catalog: +20% locator bytes (192 → 231 MB), round trips 1,247 → 257, 661 → 317 ms. Gated to PostgreSQL |
| In-process database or local files | Almost nothing: a lookup is a function call | The user's local disk; the in-process path's statement counts | No ancestor lists on SQLite; a test pins its statement counts |
| Rare, offline or bulk work (GC, import, Init) | Time, temporary disk, cores | Peak RAM | GC mark 1.73 GB → 187 MB with sorted temp files; namespace Init keeps its parallel workers |
| Many writers at once | Wall time of one operation | Cores, RAM, contention, simplicity of ordering | One producer per Commit: 1.50–1.65× slower construction accepted rather than parallel workers |
| History kept forever | Bounded extra read work | Stored bytes, × every copy and backup | Restarting a full delta chain: −53.5% pack bytes for +22.5% bytes rebuilt per read; chains capped in bytes and steps |

## The two common cases

### "A little more RAM or disk for a lot of speed" (for example 5% for 50%)

Usually **yes**, after step 3. It is favourable and often the right call on a
latency-bound path. Accept it when:

- the time saved is on the call users wait for, cold, above 5 ms per call;
- the extra RAM is a fixed bound per instance and its total at the supported maximum
  fits the machine; extra disk is on a server or shared, not every user's laptop;
- the gain exists where the cost is paid, and the trade-off is gated there;
- a stored-format change has its upgrade, verification and diagnostics counted.

Refuse it when the extra memory grows with input, lives past the call to make a later
call fast, or is unmeasured. The 32 MiB overlay page cache failed all three.

### "A little speed for a lot less RAM or disk" (for example 5% for 50%)

Usually **yes** off the hot path, and often on it, after step 3. Accept it when:

- the time lost is under 5 ms per call, or the operation is rare, offline or bulk;
- the saving removes a scaling risk (memory that grew with data now has a fixed window)
  or is paid on something that multiplies (per-instance RAM × instances, stored bytes ×
  copies);
- the time loss was measured **under the concurrent load** the change affects, not on
  one serial run.

Refuse it when "5% slower" was measured serially and concurrency multiplies the loss. Two
arenas looked like a memory win and doubled Commit time with eight busy Workspaces.

## Step 5: write the proposal

```text
Trade-off:   spend <axis> <before> -> <after> (<+x%> of <denominator>)
             to save <axis> <before> -> <after> (<-y%> of <denominator>)
Rate/zone:   <y>:<x> -> <favourable | close | unfavourable | lopsided>
Measured:    cold, both arms, one sample, sizes <a> and <b>;
             per instance and at the supported maximum of <n> instances
Conditions:  felt / bounded (<bound>, past it: <behaviour>) / multiplied (<total>) /
             payer (<where>) / frequency (<hot | rare>) / reversibility (<runtime | format>) /
             concurrency (<load measured>) / guarantees unchanged
Gate:        <flag or deployment>; other paths unchanged, pinned by <test>
Recommend:   <accept | refuse | owner's call>, because <one sentence>
```

The owner decides. Record the decision with the numbers; a refused trade-off stays recorded
too, so nobody proposes it again without new evidence.

## Checklist

- [ ] Phase 1 exhausted; this change is labelled a trade-off
- [ ] Raw and relative numbers on both axes, with the denominator stated
- [ ] Rate computed; zone named; band edges treated as guidance, anchors as policy
- [ ] All eight conditions checked and written down
- [ ] Situation identified; the protected axis is not the one being spent
- [ ] Gated to where it pays; other paths pinned unchanged
- [ ] Proposal written; owner decision recorded

Caveats: the GC rebuild slowdown (about 25%) rests on the owner's session record, with no
tracked receipt; the deferred-unlink bound is an estimate; LayerFS numbers are one sample
each.

## Sources

- Policy: [measurement workflow §3, items 8–10](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/agent-measurement-policy.md);
  [R7 owner ruling on memory](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/307/PROMPT-R7-NEXT-AGENT-20261009.md).
- Cases: [#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758),
  [PR #774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774) (ancestor lists);
  layerfs-project#287,
  [PR #1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042) (page cache, deferred unlinks);
  [SQLite Store](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/store/sqlite.md) (GC mark memory);
  [Sandbox backends](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/control/sandboxes/backends.md) (allocator arenas);
  [0.1.6 waivers](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/release-notes/0.1.6/waivers.md) (one producer);
  layerfs-project#89 (chain restart).
- Related: [hidden-trade-offs.md](hidden-trade-offs.md) (spotting trade-offs, the procedure, hidden
  costs), [round-trips-and-databases.md](../improve/round-trips-and-databases.md) (pricing per backend).
