# Optimization experiences from LayerFS

This collection records real LayerFS optimization incidents: ideas that failed, measurements that overturned a belief, trade-offs the owner accepted or refused, and proofs that had to be narrowed. Each file teaches one transferable lesson, then shows the LayerFS evidence for it. The stories are not release notes and not a product history; they are examples to consult when diagnosing, improving, pricing or proving performance work.

## Index

| Experience | One-line lesson | Stage | Scale | Skill reference it illustrates |
| --- | --- | --- | --- | --- |
| [Shared counters can invent scaling](shared-counters-can-invent-scaling.md) | Attribute concurrent work to its owner before fitting a scaling curve. | diagnose | micro | [concurrency-and-contention](../improve/concurrency-and-contention.md) |
| [Subtract the harness before the product](subtract-the-harness-before-the-product.md) | Fixture, oracle and harness memory are not product memory. | prove | both | [honest-measurement](../prove/honest-measurement.md) |
| [A cache can hit the wrong layer](a-cache-can-hit-the-wrong-layer.md) | Cache the lookup that dominates the critical path, not merely the bytes easiest to reuse. | improve | micro | [costly-access-patterns](../improve/costly-access-patterns.md) |
| [Test the constant before blaming it](test-the-constant-before-blaming-it.md) | Use a negative control before treating a plausible constant as the cause. | diagnose | micro | [carried-assumptions](../diagnose/carried-assumptions.md) |
| [Fewer transactions can cost more](fewer-transactions-can-cost-more.md) | Batching fewer commits into larger ones trades cadence for memory, lock hold and rollback exposure. | trade-off | micro | [hidden-trade-offs](../trade-off/hidden-trade-offs.md) |
| [Logical layouts fail under write concurrency](logical-layouts-fail-under-write-concurrency.md) | A compact logical layout can collapse physically under concurrent updates and database maintenance. | improve | macro | [round-trips-and-databases](../improve/round-trips-and-databases.md) |
| [Logical bytes are not allocated bytes](logical-bytes-are-not-allocated-bytes.md) | Compression and serialization savings are not real storage savings until allocated blocks move. | prove | macro | [auditing-a-speedup](../prove/auditing-a-speedup.md) |
| [Mtimes are cache semantics](mtimes-are-cache-semantics.md) | Modification times are semantic inputs to downstream validation and build ordering. | improve | micro | [correctness-of-a-speedup](../prove/correctness-of-a-speedup.md) |
| [Coldness has a cache domain](coldness-has-a-cache-domain.md) | A cold proof must cover the exact producer-to-consumer cache domain inside the timed operation. | prove | both | [honest-measurement](../prove/honest-measurement.md) |
| [Authoritative data is not a cache](authoritative-data-is-not-a-cache.md) | Eviction is safe only for recomputable data; authoritative metadata needs spill, ownership and an explicit bound. | prove | macro | [correctness-of-a-speedup](../prove/correctness-of-a-speedup.md) |
| [Cost can depend on idle time](cost-can-depend-on-idle-time.md) | Synchronization cost depends on arrival spacing, so measure at the production cadence. | diagnose | micro | [detecting-slowness](../diagnose/detecting-slowness.md) |
| [A real speedup can still be the wrong trade-off](a-real-speedup-can-still-be-the-wrong-trade-off.md) | Format compatibility, identity, migration and verification costs can outweigh a measured hot-path win. | trade-off | macro | [choosing-a-trade-off](../trade-off/choosing-a-trade-off.md) |
| [A bigger window spends the peer's memory](a-bigger-window-spends-the-peers-memory.md) | A protocol window or buffer size allocates resources on both endpoints, including a kernel client. | trade-off | macro | [hidden-trade-offs](../trade-off/hidden-trade-offs.md) |

## By failure mode

### Hidden trade-offs

- [Fewer transactions can cost more](fewer-transactions-can-cost-more.md): fewer commits coincided with larger transactions, longer lock hold and much higher sampled memory.
- [Logical bytes are not allocated bytes](logical-bytes-are-not-allocated-bytes.md): logical compression savings hid allocation granularity.
- [A real speedup can still be the wrong trade-off](a-real-speedup-can-still-be-the-wrong-trade-off.md): a large Commit-bucket win carried format, padding and verification costs.
- [A bigger window spends the peer's memory](a-bigger-window-spends-the-peers-memory.md): fewer RPCs came with client-kernel buffer cost.
- [A cache can hit the wrong layer](a-cache-can-hit-the-wrong-layer.md): memory bought a cache whose hits did not remove the dominant lookup work.

### Constraint-specialized speed

- [Coldness has a cache domain](coldness-has-a-cache-domain.md): input coldness did not prove the write-to-read cache domain cold.
- [Cost can depend on idle time](cost-can-depend-on-idle-time.md): a back-to-back probe misses the idle synchronization regime real sparse calls enter.
- [Test the constant before blaming it](test-the-constant-before-blaming-it.md): changing the suspected constant showed that the fitted explanation was wrong.
- [Shared counters can invent scaling](shared-counters-can-invent-scaling.md): the apparent exponent existed only inside a contended measurement construction.
- [Subtract the harness before the product](subtract-the-harness-before-the-product.md): the resource ceiling was mostly fixture residency, not product growth.

### Correctness quietly dropped

- [Mtimes are cache semantics](mtimes-are-cache-semantics.md): faithful old timestamps made a downstream build reuse stale output.
- [Authoritative data is not a cache](authoritative-data-is-not-a-cache.md): an eviction prototype made copies pass while silently losing user metadata.
- [A real speedup can still be the wrong trade-off](a-real-speedup-can-still-be-the-wrong-trade-off.md): preallocated padding initially made corruption tests corrupt bytes that no longer mattered.

Read these beside the stage references, not instead of them. The references give the rule; these files show how the rule survived contact with a real measurement.
