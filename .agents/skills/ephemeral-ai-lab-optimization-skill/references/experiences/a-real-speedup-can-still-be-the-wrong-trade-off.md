# A real speedup can still be the wrong trade-off

Use this when a hot path is measurably faster, but the change also alters a
persistent format, object identity, hash or compatibility rule.

**In short:**

- A measured speedup is evidence, not an automatic right to merge.
- Persistent-format compatibility and identity are part of the price.
- A format that old and new code cannot both read is not a private implementation
  detail.
- Meet the preregistered prediction or explain the miss; do not replace the
  target after the fact.
- Test helpers must be audited too. A broken checker can silently stop testing
  the property it names.

Terms used here: a **Workspace** is a mounted mutable filesystem view over committed state; the **Store** is the database that holds committed history; a **Commit** publishes Workspace changes into the Store; a **pack** is a stored payload unit whose bytes and identity are part of the persistent format.

## What happened

[Issue #209](https://github.com/Ephemeral-AI-Lab/layerfs/issues/209) and
[PR #206](https://github.com/Ephemeral-AI-Lab/layerfs/pull/206) examined a
candidate write-path layout.
The four-arm design probe replayed candidate write paths over a copy of the
Store and used `SQLITE_DBSTATUS_CACHE_WRITE` to count dirty pages per COMMIT.

The probe found a real reduction.
The baseline wrote 34.158 dirty pages per COMMIT.
One candidate shape reached 3.353, about 10.2× fewer.

The important nuance was that not every logically similar shape reached that
number.
The same-size/front-directory shape still wrote 29.067 dirty pages.
Its new 16-byte directory entry shifted every body byte.
The reserved-directory/append-only-tail shape was the one that reached 3.353.

A production matched pair also showed a real hot-path win.
But the pair was diagnostic and admission-ineligible.
The operation time and commit time improved, while the preregistered targets
were still missed.

## What we tried

The probe compared several write-path shapes rather than treating the first
dirty-page reduction as representative.
That part worked: it exposed the large difference between shifting body bytes
and using a reserved directory with an append-only tail.

The production candidate then carried the better shape.
It reduced operation time by 1.300 s and commit time by 1.550 s in one matched
window.
Per append, the measured cost fell from 64.16 µs to 30.30 µs.

The failures mattered as much as the win:

- `commit_ns` was 1.388 s against a prediction of no more than 1.0 s.
- The operation improved by 1.300 s against a predicted improvement of 2.5 to
  3.2 s.
- Most engine buckets moved by no more than ±0.11 s, while the filesystem bucket
  moved by +0.274 s without attribution.
- Four tamper-check helpers corrupted padding and then silently stopped testing
  the intended property until they were corrected.

The format cost was also real.
The Store hash changed.
`FORMAT_PROFILE` moved from 1 to 2, and `SCHEMA_VERSION` from 7 to 8.
The two formats could not read each other.
The reserved directory consumed 4,096 B of each ordinary pack's 262,144 B, or
1.6%.
Each pack could also carry up to one reservation step of padding: 32 KiB for an
ordinary pack and `pack_limit/8` for a singleton pack.

## What the numbers said

| Quantity | Before or control | Candidate or result | Change | Evidence label |
| --- | ---: | ---: | ---: | --- |
| Probe dirty pages per COMMIT | 34.158 | 3.353 | about 10.2× fewer | measured design-probe replay; one sample per arm |
| Same-size/front-directory probe | — | 29.067 dirty pages per COMMIT | did not reach the low-dirty-page shape | measured design-probe replay; one sample |
| Reserved-directory/append-only-tail probe | — | 3.353 dirty pages per COMMIT | low-dirty-page shape | measured design-probe replay; one sample |
| Production operation time | 26.021 s | 24.720 s | −1.300 s, or −5.0% | measured matched pair; one sample per arm in one window; diagnostic and admission-ineligible |
| Production `commit_ns` | 2.938 s | 1.388 s | −1.550 s, or −52.8% | measured matched pair; one sample per arm in one window; diagnostic and admission-ineligible |
| Cost per append | 64.16 µs | 30.30 µs | −33.86 µs | measured matched pair; one sample per arm in one window; diagnostic and admission-ineligible |
| Engine bucket movement | — | within ±0.11 s for most buckets | residual not explained there | measured attribution audit; one sample per arm |
| Filesystem bucket | — | +0.274 s | unattributed | measured attribution audit; one sample per arm |
| `commit_ns` preregistration | prediction ≤1.0 s | actual 1.388 s | missed prediction | audit of preregistration against measured result |
| Operation-time preregistration | predicted −2.5 to −3.2 s | actual −1.300 s | missed prediction | audit of preregistration against measured result |
| Format profile | 1 | 2 | incompatible format transition | audit of format records |
| Schema version | 7 | 8 | incompatible format transition | audit of format records |
| Ordinary pack capacity | 262,144 B | 4,096 B reserved | 1.6% reserved | audit of format layout |
| `packs_created` | 255 | 256 | one more pack | measured production pair; one sample per arm |
| Appends | 45,794 | 45,793 | one fewer append | measured production pair; one sample per arm |
| Control binary timings in different windows | 16.739 s, 17.550 s, 26.021 s | — | each window had 45,794 appends and 48,446 commits; timing depended on window | measured control observations; one sample per window |
| Preserved scratch diff | — | 21 files, +258/−82 lines | no product lines in evidence commit | audit of preserved evidence |

## What we learned

A speedup does not become the right trade-off merely because it is real.
Persistent formats outlive the benchmark.
They decide what old Stores mean, what new code may read, how identity is
computed and what every future reader must understand.

The general rule is to price format change before celebrating the hot path.
Ask what identity changed, what compatibility broke, what migration is needed,
what capacity is reserved and what correctness evidence still applies.

In the LayerFS case, the candidate really was faster on the measured hot path.
It also changed Store identity and format compatibility, spent pack capacity on
reservations and padding, missed its preregistered predictions and had broken
tamper-check helpers for part of the work.
The experiment was owner-authorized even though the hash moved.
The record says the format, hash, profile and schema implications were
owner-decision territory, and the owner later directed revert and close.
The public record does not state the owner's exact subjective reason, so do not
invent one.

## Which reference this illustrates

- [Choosing a trade-off](../trade-off/choosing-a-trade-off.md): a win on one
  axis must still be weighed against what the change spends.
- [Correctness of a speedup](../prove/correctness-of-a-speedup.md): broken or
  silently ineffective checks are part of the evidence, not a footnote.
- [Honest measurement](../prove/honest-measurement.md): preregistered misses,
  ineligible admissions and unexplained residuals stay in the report.

## Sources

- [Issue #209](https://github.com/Ephemeral-AI-Lab/layerfs/issues/209).
- [Closing comment on issue #209](https://github.com/Ephemeral-AI-Lab/layerfs/issues/209#issuecomment-5753235552).
- [PR #206](https://github.com/Ephemeral-AI-Lab/layerfs/pull/206).
- [Commit f876242b26fdb151a256e02091c79aab5da06b07](https://github.com/Ephemeral-AI-Lab/layerfs/commit/f876242b26fdb151a256e02091c79aab5da06b07).

Caveats: the production pair was diagnostic and admission-ineligible. The
scratch diff was preserved as `scratch/format.diff` evidence only, with no
product lines in the evidence commit. The speedup was real in its window, but
this file makes no claim that it generalizes beyond that evidence.
