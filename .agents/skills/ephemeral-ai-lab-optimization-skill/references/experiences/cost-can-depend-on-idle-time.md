# Cost can depend on idle time

Use this when an operation waits for synchronization, quiescence or a kernel grace period.

**In short:**

- Synchronization cost can depend on arrival spacing, not only on the number
  of operations.
- A tightly repeated microbenchmark can miss the cost paid after idle time.
- Profile how a lock is acquired: reader or writer, not only whether it is
  contended.
- Measure at the cadence the product really sees.
- If a faster primitive is required, make refusal explicit; do not hide a
  fallback or retry.

LayerFS terms used below: a **Workspace** is a mounted writable filesystem view; a **Sandbox** is the isolated environment that launches commands for it; `workspace exec` is the public call that runs one command; the **namespaces backend** is the Linux Sandbox backend.

## What happened

Before PR #719, every namespaces `workspace exec` moved two processes
between control groups (cgroups).

First, the helper wrote its own process id into the Sandbox group's
`cgroup.procs`.
Then the command wrote `0` into its exec group's `cgroup.procs` just before
the Unix exec call.
Those writes migrate processes between groups.

A `cgroup.procs` write takes `cgroup_threadgroup_rwsem` as a writer.
After an idle spell with no recent migration, `rcu_sync_enter` can wait for
a full read-copy-update (RCU) grace period.
The cost was therefore timing-dependent.
A stream of closely spaced migrations could look cheaper than one migration
after a quiet gap.

This mattered because real agent calls can be spaced apart.
The operation was not paying only for work done at that instant.
It was paying for synchronization state shaped by idle time.

PR #719 changed process creation.
The helper and command are created directly inside their target groups with
`clone3(CLONE_INTO_CGROUP)`.
No workspace exec moves a process after creation.
Creating a process inside a group takes the migration lock as a reader.
That avoids the writer-side grace-period wait.

The owner ruling was exact: no fallback.
If the kernel or seccomp filter refuses the operation with `ENOSYS` or
`EPERM`, the error says so and says the namespaces backend requires it.
There is no retry and no alternate path.
Native Linux and x86_64 runtime timing were not run.

## What we tried

The earlier diagnostic in layerfs-project#182 (internal tracker) had already
timed the join step in traced runs.
It saw cost on docker and Apple Container in builds before and after that
work.

A kernel micro-timing check then inserted a short idle period before each
join.
That made the spacing dependence visible across docker, Apple Container and
Lima.
The important variable was not only backend choice.
It was the time since relevant migration activity.

The fix was measured in two ways.
One untraced public command per arm gave the verdict after a warm-up and an
idle gap.
A separate traced diagnostic ran several commands per arm after the same
kind of idle gap.

The traced comparison needs care.
The old build timed a migration write.
The new build times fork placement into the group.
They are the same logical phase, but not the identical kernel operation.

Not every anomaly belonged to this mechanism.
Some CLI walls were slow on the host side while the helper wait stayed
normal.
One traced Lima run stalled at helper exit.
It did not repeat in later execs, so it was not used as evidence for the
mechanism.

## What the numbers said

| Evidence | Numbers | Label and reading |
| --- | --- | --- |
| Prior traced diagnostic | `helper.cgroup_join` about 15–28 ms on docker and 5–25 ms on Apple Container | Measured diagnostic ranges from traced runs; sample count not stated. |
| Kernel micro-timing protocol | 0.3 s idle before each join | Audit of the diagnostic protocol, not a measured duration. |
| Kernel micro-timing result | docker 4–34 ms; Apple Container 6–25 ms; Lima 5–13 ms | Measured kernel micro-timing ranges; sample count not stated. |
| Untraced verdict protocol | One warm-up, then 1 s idle; one `workspace exec <ws> true` per arm | Audit of the measurement protocol. |
| Untraced docker verdict | 49.1 ms before; 28.1 ms after | Measured single samples, one per arm. |
| Untraced Lima verdict | 68.8 ms before; 18.6 ms after | Measured single samples, one per arm. |
| Untraced Apple Container verdict | 28.5 ms before; 24.8 ms after | Measured single samples, one per arm. |
| Traced diagnostic protocol | 10 execs per arm, each after 1 s idle | Audit of the diagnostic protocol. |
| Traced docker join median | 19.6 ms before; 0.3 ms after | Measured, 10 execs per arm, median. The two arms time the same logical phase but not the identical kernel operation. |
| Traced Lima join median | 5.5 ms before; 0.2 ms after | Measured, 10 execs per arm, median. The same operation-shape caveat applies. |
| Traced Apple Container join median | 6.7 ms before; 0.4 ms after | Measured, 10 execs per arm, median. The same operation-shape caveat applies. |
| Native Linux and x86_64 runtime timing | NOT_RUN | Audit of coverage. No timing claim exists for that runtime arm. |
| Host condition during tracing | One-minute host load about 4.4–6 | Measured host condition, recorded as context rather than used as a reason to rerun. |
| Lima helper-exit anomaly | One 926 ms stall; no repeat in 20 later execs | Measured single anomaly plus later diagnostic observations. It was not attributed to the fixed mechanism. |

## What we learned

General rule first: synchronization and quiescence costs are history-dependent.
A primitive may be cheap when activity is dense and expensive after a quiet
gap.
The gap means the primitive cannot reuse a recent grace-period result.

For that reason, a benchmark that loops operations back to back can answer
the wrong question.
Measure at the arrival spacing the product really has.
Also profile the lock acquisition mode.
Replacing a writer acquisition with a reader acquisition can matter even
when the logical phase and the lock name stay the same.

This lesson is not universal idle slowness.
It applies where the mechanism waits for synchronization, quiescence or a
grace period.
An unexplained slow call still needs its own evidence.

In the LayerFS case, cgroup migration can be sparse because commands arrive at
real call cadence.
The old writer-side migration could therefore pay the idle cost often.
Creating processes directly in their groups removed that migration from the
exec path.
The platform requirement was then made explicit instead of hidden behind a
fallback.

## Which reference this illustrates

- [Detecting slowness](../diagnose/detecting-slowness.md): the diagnostic
  isolated the phase before changing the mechanism.
- [Concurrency and contention](../improve/concurrency-and-contention.md):
  lock mode, waiting and serialization determine cost.

## Sources

- [PR #719](https://github.com/Ephemeral-AI-Lab/layerfs/pull/719)
- [Owner comment 6910570107 on PR #719](https://github.com/Ephemeral-AI-Lab/layerfs/pull/719#issuecomment-6910570107)
- Current architecture:
  [backends.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/control/sandboxes/backends.md)
- layerfs-project#182 (internal tracker)

Caveats: the verdict rows are single samples on a loaded host. The broader lesson is limited to synchronization and quiescence mechanisms, not a claim that idle time slows every operation.
