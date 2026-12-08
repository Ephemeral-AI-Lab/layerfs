# Coldness has a cache domain

Use this when a result claims a cold-cache measurement.

**In short:**

- Coldness is a property of the exact bytes an operation consumes.
- Evicting the original input does not prove that data created inside the
  command is cold.
- A write followed by a read in the same command can create its own warm
  cache domain.
- A missing cache warning is not proof of cache eligibility.
- Keep correctness receipts, but mark timings ineligible when the required
  domain was not proven.

LayerFS terms used below: a **Workspace** is a mounted writable filesystem view; an **Exec** is a command run against that view; a **Commit** publishes a Workspace's changes into the **Store**, the database that holds committed history; in this experiment, **private backing** is Workspace-private segment storage for written file bytes.

## What happened

The r044 experiment covered nine Workspace write cells.
Each cell had one attempt.
The setup was careful about the original input boundary.

Each cell used an independent writable copy of a sealed Store and history.
Host invalidation was performed for the original source side.
A final residency check found no resident source pages immediately before
launch.
The Linux private backing used `O_DIRECT`.
The writable FUSE projection used `FOPEN_DIRECT_IO` and rejected
`FUSE_WRITE_CACHE`.
A host device-read floor gave independent evidence that source bytes had come
from the device.

The first evaluation treated all nine cells as passing cold measurements.
A later audit found the gap.
The proof covered the host-source input side.
It did not cover the cache domain created inside the same command when an
Exec wrote private-backing bytes that the later Commit read.

That distinction mattered.
The original source could be cold while the bytes produced by the command
itself were warm.
The complete command consumed both kinds of bytes.
Proving only the first kind did not prove the whole command cold.

The evaluator error was small and easy to miss.
It used `cache_eligible = not cache_reasons`.
In other words, the absence of a recorded cache reason became positive proof
of cache eligibility.
That promotion was wrong.

## What we tried

The original controls were not useless.
They did prove important facts about the input side.

- Independent writable copies prevented one cell from mutating another
  cell's sealed input.
- Host invalidation and residency checks addressed the original Store and
  history pages.
- Direct-I/O settings addressed the private backing and writable projection.
- The device-read floor corroborated host-source coldness.
- Separate verifiers checked bytes, history shape and cleanup outside the
  measured command.

The failure was the interpretation placed on those controls.
They were treated as a complete-cache proof.
They were only a host-source proof.

The correction did not alter the frozen receipts.
It did not resample the cells.
It did not turn the old walls into passes.
It changed the admission decision: functional correctness remained valid,
while complete-command numeric results were ineligible.

No later audit could repair the original numeric eligibility.
The missing cache domain had not been enforced or measured in those runs.
Correctness proof and performance eligibility were separate questions.

## What the numbers said

| Evidence | Numbers | Label and reading |
| --- | --- | --- |
| Functional verdict after correction | 9/9 PASS | Audit of existing receipts; no resampling. Correctness proofs remained valid. |
| Complete-command numeric verdict after correction | 9/9 INELIGIBLE | Audit of existing receipts; no resampling. The original numeric PASS was rejected. |
| External complete-command walls | 0.974–10.213 s | Measured, one sample per cell. They remain observations, not eligible cold-speed admissions. |
| Complete-command limits | 15/25 s | Audit of the unchanged frozen limits; these are bounds, not measured speed. |
| Separate verifier walls | 0.093–0.117 s under a 9 s verifier bound | Measured verifier timings, one per cell, outside the measured command. They remain valid under their separate bound. |
| Source residency | 39 Store pages and 6 history pages resident before de-warming; 0/0 immediately before launch | Audit of cache residency. This evidences the original source boundary. |
| Final-check-to-launch gaps | 81,708–117,459 ns, below a 1 s bound | Audit of timing between the final residency check and launch. |
| Host driver device reads | 712,704 bytes in every cell, above the frozen 641,433-byte floor | Audit counter from the host driver's whole-run delta, excluding Docker children. It corroborates host-source coldness only. |

## What we learned

General rule first: coldness has a data-flow domain.
Name every byte the timed operation can consume.
Then show how each byte reached the consumer.
A proof at the original input boundary does not automatically cover bytes
created inside the timed operation.

A correct cache audit is positive, not negative.
"No known cache reason" is only an absence of evidence.
Eligibility needs a domain model, enforcement at that domain's boundary and
a check close enough to use.

In the LayerFS case, an Exec can write data that a Commit later reads.
Even when both are parts of one user command, they form a producer-consumer
cache relationship.
The write can warm exactly what the read consumes.
That warmth cannot be credited as cold work.

The functional receipts still mattered.
They proved bytes, parentage, callbacks, verification and cleanup.
They simply could not prove a numeric cold-cache claim that the experiment
never controlled.

## Which reference this illustrates

- [Honest measurement](../prove/honest-measurement.md): an unproven cache
  state cannot qualify a result.
- [Auditing a speedup](../prove/auditing-a-speedup.md): an audit can reject
  eligibility without rewriting or discarding the underlying receipts.

## Sources

- [r044 cache-qualification correction](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-workspace-write-r044-cache-audit.md)
- [Original r044 report](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/experiments/20260930-workspace-write-cold-r044.md)
- [Workspace-write cold contract](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/WORKSPACE-WRITE-COLD-CONTRACT-V1-20260930.md)
- [Workspace-write registry](https://github.com/Ephemeral-AI-Lab/layerfs/blob/af2ad92bce866b4e3e11365f016b12806828a53b/core/docs/issues/286/WORKSPACE-WRITE-REGISTRY-V1-20260930.md)
- [Issue #286 comment 5901468648](https://github.com/Ephemeral-AI-Lab/layerfs/issues/286#issuecomment-5901468648)
  and
  [comment 5901691380](https://github.com/Ephemeral-AI-Lab/layerfs/issues/286#issuecomment-5901691380)
- [Commit 4c20cdfab79960812b2e8bfa74f292260d11a78b](https://github.com/Ephemeral-AI-Lab/layerfs/commit/4c20cdfab79960812b2e8bfa74f292260d11a78b)

Caveats: the external command walls are real one-sample observations, but they are not eligible cold-speed measurements. The corrected verdict concerns numeric admission, not functional correctness.
