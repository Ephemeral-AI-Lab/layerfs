# Logical layouts fail under write concurrency

Use this when a storage layout looks smaller or simpler on a static row-width
calculation, but has not yet been tested under concurrent writes, vacuum
behaviour or crash rules.

**In short:**

- A logical layout is not a physical layout. Row width on paper does not price
  index maintenance, heap tuple movement, vacuum work or write amplification.
- Test storage candidates under concurrent writers before treating them as
  contenders.
- A smaller table that depends on constant vacuuming is not the same kind of
  smaller table as one that stays small by construction.
- Crash behaviour is part of the layout. A structure that loses data on crash is
  not a cheaper structure.
- The accepted answer can be modest: narrower rows, a non-unique prefix index,
  a heap recheck and uniqueness enforced inside the existing serial section.

Terms used here: a **Workspace** is a mounted mutable filesystem view over committed state; the **Store** is the database that holds committed history; a **Commit** publishes Workspace changes into the Store; the **publication lane** is the short serial part of a Commit that writes to the Store; a **pack** is a stored payload unit in the Store.

## What happened

LayerFS was reducing the PostgreSQL footprint of stored object metadata.
The important table was `object_location`.
Several attractive layouts were narrow when measured as logical row width.

The design accepted in [PR #595](https://github.com/Ephemeral-AI-Lab/layerfs/pull/595)
and [PR #596](https://github.com/Ephemeral-AI-Lab/layerfs/pull/596) was less exotic.
It kept narrow, reordered PostgreSQL rows.
Its B-tree index covered only the first 8 bytes of the object id as an `int8`
prefix.
The full 32-byte id was rechecked in the heap.
Uniqueness was enforced by `INSERT … WHERE NOT EXISTS` inside the publication
statement, while that statement already held the per-Store publication lane.
Append-only blocks were part of schema v2.

This design was not a claim that PostgreSQL or SQLite was universally smaller or
faster.
It was a scoped schema change with a measured storage result.

## What we tried

The accepted path was built after several logical layouts failed when their
physical behaviour was examined.

The private diagnostic rejects included:

- In-place hash buckets. They collapsed under a four-writer `pgbench` diagnostic
  and made the table grow extremely fast.
- A two-tier layout. It was small at first, but depended on vacuum behaviour and
  grew past the existing layout on the M01 diagnostic.
- Surrogate ordinals. They added storage rather than saving it.
- Truncated hash keys. They carried collision risk.
- `UNLOGGED` tables. Their crash truncation semantics were unacceptable.
- BRIN indexing. It did not help because the heap tuples themselves were the
  cost.

Those were private-tracker diagnostic prototypes.
They were not product benchmark results.

The public PR work also rejected other ways to make rows look narrower:

- PLAIN pack chunk rows of 8,100 B increased pack storage rather than reducing
  it.
- Dropping composite `UNIQUE` constraints was not acceptable.
- Narrowing `file_digest` was not acceptable.

## What the numbers said

| Quantity | Before or existing | Candidate or after | Change or result | Evidence label |
| --- | ---: | ---: | ---: | --- |
| D10 PostgreSQL storage | 58.4 MB | 54.4 MB | −4.0 MB | measured diagnostic stacked on layerfs-project#91 (internal tracker); one sample |
| D10 `object_location` storage | 9.63 MB | 5.79 MB | −3.84 MB | measured diagnostic stacked on layerfs-project#91 (internal tracker); one sample |
| D10 PostgreSQL÷SQLite ratio | about 1.33× | about 1.09× | narrower gap | measured diagnostic ratio stacked on layerfs-project#91 (internal tracker); one sample |
| Public history-row validation ratio | — | 1.07–1.10× | validated range | measured benchmark validation range; see PR evidence |
| In-place hash throughput, four writers | 724 tx/s | 80 tx/s | sharp regression | measured private diagnostic prototype; one recorded diagnostic run |
| In-place hash table size | 3.7 MB | 1,179 MB | growth within 15 s | measured private diagnostic prototype; one recorded diagnostic run |
| In-place hash WAL volume | existing level | 2.7× existing | more WAL | measured private diagnostic prototype; one recorded diagnostic run |
| Two-tier layout size | — | 4.28 MB initially | vacuum-dependent; grew past existing on M01 | measured private diagnostic prototype; one recorded diagnostic run |
| Surrogate ordinal cost | — | +1.1 MB | added storage | measured private diagnostic prototype; one recorded diagnostic run |
| PLAIN pack chunk row width | — | 8,100 B | rejected shape | audit of proposed row format |
| D10 pack storage for PLAIN chunks | 43.2 MB | 44.0 MB | +0.8 MB | measured diagnostic; one sample |

The strongest lesson is in the failed rows.
A layout can be narrow as a logical description and still lose badly once rows
are inserted, updated, indexed, vacuumed or recovered.

## What we learned

Physical storage layouts must be tested as physical systems.
Static width is only the first audit.
Concurrent writes show lock and index behaviour.
Vacuum behaviour shows whether the compact state is stable or borrowed.
Crash rules show whether the bytes are durable enough to be a Store format at
all.

In the LayerFS case, the accepted design did not try to make the prefix index
unique by itself.
It used the first 8 bytes only as a selective prefix.
The heap rechecked the full 32-byte id.
The publication lane and `INSERT … WHERE NOT EXISTS` supplied the uniqueness
rule.
That combination was less dramatic than the rejected layouts, but it respected
the physical behaviour that mattered.

## Which reference this illustrates

- [Round trips and databases](../improve/round-trips-and-databases.md): database
  cost is physical statement, transaction and storage behaviour, not just the
  logical shape of rows.
- [Concurrency and contention](../improve/concurrency-and-contention.md):
  concurrent writers expose costs that a single static sizing pass cannot see.
- [Hidden trade-offs](../trade-off/hidden-trade-offs.md): smaller logical rows
  can hide WAL, vacuum, crash-risk or uniqueness costs.

## Sources

- [PR #595](https://github.com/Ephemeral-AI-Lab/layerfs/pull/595) and
  [PR #596](https://github.com/Ephemeral-AI-Lab/layerfs/pull/596), the accepted
  schema work and its public evidence.
- [Commit 79c911214bea1becda73d9c2e048c1110c83ae64](https://github.com/Ephemeral-AI-Lab/layerfs/commit/79c911214bea1becda73d9c2e048c1110c83ae64).
- [Commit b973426ee013a158040277cdcc446a938f0a339d](https://github.com/Ephemeral-AI-Lab/layerfs/commit/b973426ee013a158040277cdcc446a938f0a339d).
- [layerfs-benchmark PR #11](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/pull/11),
  the public validation of the 1.07–1.10× history-row ratio.
- layerfs-project#84 (internal tracker) and layerfs-project#90 (internal tracker),
  the private diagnostic prototype records; layerfs-project#91 (internal tracker)
  was the base the D10 diagnostic was stacked on.

Caveats: this was schema v2. PostgreSQL v1 was refused with no conversion, and
SQLite v1 required offline migration. The prefix index is not unique by itself;
the heap recheck and publication lane are essential. One C14 PostgreSQL Exec
regression flag had ratio 1.19 despite zero statements; it was kept and not
resampled. These results make no broad speed claim and do not universalize the
storage ratio beyond the validated rows.
