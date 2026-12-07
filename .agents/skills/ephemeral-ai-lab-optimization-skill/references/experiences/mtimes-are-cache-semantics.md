# Mtimes are cache semantics

Use this when a cache, validator or build consumes file modification times.

**In short:**

- Treat modification time as part of the data contract, not cosmetic metadata.
- Ask which boundary the time is meant to serve: faithful history, cache
  validation or build ordering.
- Dropping a needed time can make every cached object look stale.
- Keeping an old time across the wrong boundary can make stale output look
  fresh.
- Preserve immutable source records. At a build-facing boundary, choose times
  against the correct comparison snapshot.

LayerFS terms used below: a **Commit** is an immutable recorded filesystem state; a **Branch** is a named line of Commits; **main** is the project's linear publication history; a **merge** combines one Branch into another; **publish** records a Branch Commit as main's next head; a **publication** is one recorded entry in that history; a **Layer** is the immutable tree and metadata recorded for one publication on main; the **Store** is the committed-history database; **Project Init** imports a folder into a Store as a project; an **export** writes a committed tree to an ordinary folder.

## What happened

Two incidents pulled in opposite directions.

In PR #610, the namespace-image unpacking path began preserving file mtimes.
Python bytecode files could then validate against their source files instead
of being recompiled.

This did not make mtime the whole validation key.
Python bytecode validation also involves facts such as source size, bytecode
format and check mode.
The narrower point is that mtime was one semantic input.
Losing it defeated validation that would otherwise have succeeded.

The same incident also had a Project Init diagnostic sequence on one docker
machine.
Those rows were a cumulative progression after successive changes.
They were not isolated measurements of each change's causal effect.

Issues #903 and #905 showed the opposite failure.
A merge carried a changed file's old source mtime into the destination.
The merge Commit itself was later than a simulated build boundary.
The changed input still looked older than the boundary.
A build that compares input and output times could therefore treat stale
output as fresh.

A mounted Cargo reproduction made that failure visible.
The executable had been written after the incoming source file's mtime.
After the merge, a fresh mount of the destination still reported the older
source mtime.
The executable was not rebuilt.
It printed `old`.

## What we tried

The first fix was straightforward: preserve mtimes when unpacking files.
It helped bytecode validation.
The probe reported matches rather than stale bytecode files.
But this success could not be generalized into "always preserve every time".

The Project Init work moved through several implementation steps.
The diagnostic rows improved as the codec, binary frames, overlapped parts
and the Init queue were added.
The final row also reported upload and final Init time.
Because each row included the earlier changes, the sequence showed progress,
not separate causes.

The failed approach in the later incident was to treat historical fidelity as
sufficient at every boundary.
A source mtime is faithful to where the bytes came from.
It is not necessarily faithful to when the destination gained those bytes.

PR #912 changed merge semantics.
New and content-changed files were stamped relative to the destination with
the merge clock.
Unchanged files retained the destination's mtimes.

PR #921 made the publication boundary just as explicit.
The new Layer prepares mtimes against the previous main Layer.
It still records the original source Commit.
Export is faithful to the stored snapshot by default.
The opt-in `--build-against` comparison stamps files whose bytes or symlink
targets differ from the Commit or Layer that fed a warm build.
It does not mutate either immutable snapshot.

## What the numbers said

| Evidence | Numbers | Label and reading |
| --- | --- | --- |
| Python import diagnostic | 63.8 ms before; 26.6 ms after | Measured diagnostic; sample count not stated. It applies to `import random, json, hashlib, os, sys` in that setup. |
| Bytecode probe | 0 stale; 21 matches | Audit of probe output; sample count not stated. It is evidence about validation state, not a speed measurement. |
| Project Init progression | 27.8 s before; 9.9 s after the codec; 5.6 s after binary frames and overlapped parts; 4.8 s after the Init queue; within that final 4.8 s, 2.9 s for final split upload and 1.8 s for final Init | Measured diagnostics on one docker machine; sample counts not stated. The 500 MiB random-file size is an audit of the diagnostic input. Progression rows are cumulative, not isolated causal measurements. |
| Merge reproduction | Changed-file mtime 1796259342491 ms on both B and merged A; simulated build boundary 1796259342505 ms; merge Commit 1796259342510 ms | Correctness reproduction audit; not a performance measurement. |
| Mounted Cargo reproduction | Executable written at 1796259588742 ms; incoming source mtime 1796259588585 ms; fresh destination mount still reported 1796259588585 ms | Correctness reproduction audit; not a performance measurement. The executable printed `old`. |

## What we learned

General rule first: metadata consumed by a validator is semantic data.
At each boundary, decide which contract the metadata serves.
One contract may require exact historical fidelity.
Another may require ordering against the output or cache already present.
Carrying the first contract blindly into the second creates false cache hits.

The opposite error is just as real.
If a consumer needs the original time to validate a cache, discarding it can
invalidate every entry.
The correct design is not "preserve" or "refresh" everywhere.
It is a boundary-specific choice.

In the LayerFS case, immutable Commits and Layers remain historical records.
When a merge writes a new Commit, it stamps changed content at the merge
boundary.
A publish prepares a new immutable Layer against previous main while recording
the source Commit.
Export then keeps the faithful default separate from the build-oriented
`--build-against` choice.
That separation avoids both failures.

## Which reference this illustrates

- [Carried assumptions](../diagnose/carried-assumptions.md): an assumption
  valid at one boundary was carried into another.
- [Correctness of a speedup](../prove/correctness-of-a-speedup.md): a faster
  cache hit is wrong when the hit is false.

## Sources

- [PR #610](https://github.com/Ephemeral-AI-Lab/layerfs/pull/610)
- Implementation commits
  [455111f924194c693b492692273a03d1757c067f](https://github.com/Ephemeral-AI-Lab/layerfs/commit/455111f924194c693b492692273a03d1757c067f),
  [6ae6810b4181d4d57a465f535c8e394d4c442369](https://github.com/Ephemeral-AI-Lab/layerfs/commit/6ae6810b4181d4d57a465f535c8e394d4c442369)
  and
  [4c0f0fa4947d72c74fbb7fa6604f6bce5d3c650b](https://github.com/Ephemeral-AI-Lab/layerfs/commit/4c0f0fa4947d72c74fbb7fa6604f6bce5d3c650b)
- [Issue #903](https://github.com/Ephemeral-AI-Lab/layerfs/issues/903) and
  [issue #905](https://github.com/Ephemeral-AI-Lab/layerfs/issues/905)
- [PR #912](https://github.com/Ephemeral-AI-Lab/layerfs/pull/912) and
  [PR #921](https://github.com/Ephemeral-AI-Lab/layerfs/pull/921)
- Current architecture:
  [branch.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/api/sdk/branch.md)
  and
  [project.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/api/sdk/project.md)

Caveats: the Python and Project Init figures are diagnostics with unstated sample counts. The merge and build timestamps concern correctness semantics, not speed.
