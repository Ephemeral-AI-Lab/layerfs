# Costs

What a change may cost, and who can accept it.

> **Status:** proposed. Until the owner approves these limits, ask the owner
> before you turn a change away only because of one. Once approved, they move to
> the [review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/docs/policy/code-review.md#performance-review),
> and this page links there.

## Never traded for speed

- correct results and kept data;
- the concurrency model;
- a fixed limit on every buffer, cache and queue.

A change to a stored format is always the owner's decision, in its own pull
request.

## Limits

Compared with `main`, on the same machine, for every case:

| Cost | A maintainer can accept | The owner decides |
| --- | --- | --- |
| time, when it is not the goal, and in every other case | up to 5% or 5 ms slower, whichever is more | up to 10% slower |
| CPU | up to 3% more | up to 10% more |
| peak memory | up to 16 MB more | up to 32 MB more |
| idle memory | no increase | no increase |
| disk | up to 1% more | up to 5% more |

- **The owner's column needs a gain:** the goal is at least 10% better.
- **Past the owner's column,** [reply](decide.md#reply) and ask for a
  smaller price. The owner can record an exception on the pull request, for
  that pull request only.
- **Smaller than the noise is nothing.** Compare with the author's run of
  `main` against itself before you call a difference a gain or a cost.
- **Multiply by how many there are.** 16 MB for each Workspace is 64 MB
  with four.
- **A count that rises is explained,** even when the time did not change:
  local runs hide round trips. A new round trip for each file is not accepted: reply.
- **Test and benchmark time have limits of their own:**
  [tests](../contribute-to-layerfs/guides/tests.md#limits) and
  [mini benchmarks](../contribute-to-layerfs/guides/mini-bench.md#keep-it-small).
  Over them, a maintainer accepts a good reason or asks for less.

## Judging a trade

The limits say who may accept a price. Whether it is worth paying is a
question of its own:

```text
 Is anything worse than on main?
   | yes                      no --> free gain: go on
   v
 Is the price fixed and written down?
   | yes                      no --> back to the author
   v
 Does the gain hold with 4 Workspaces at once?
   | yes                      no --> reply: it has to
   v
 Was a smaller price tried?
   | yes                      no --> ask for it
   v
 Is it more CPU for a faster Commit?
   | no                      yes --> the owner decides
   v
 Within a maintainer's limits?
   | yes                      no --> the owner decides, or reply
   v
 Accept, and name the price in the review record
```

- **Lopsided trades are not accepted,** even inside a limit: a small gain on one
  number never pays for a large loss on another.
- **Look at the sum, not only this change.** Ten changes of 8 MB each are
  80 MB. The [weekly run](../contribute-to-layerfs/maintain/weekly.md)
  compares with the last release for that reason.
- The author's side, with examples:
  [trade-offs](../contribute-to-layerfs/guides/trade-offs.md).
