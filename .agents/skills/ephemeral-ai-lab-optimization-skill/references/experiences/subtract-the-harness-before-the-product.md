# Subtract the harness before the product

Use this when a memory measurement includes fixture construction, an oracle, a cache
or setup work, and you are tempted to treat the lifetime peak as product memory.

**In short:**

- A lifetime peak is not a product-memory number. Subtract what was already resident
  before the timer and name what remains.
- Even the remaining increment is mixed until ownership is proven.
- A sequence of harness redesigns is not one controlled arm. Do not assign the whole
  delta to one step, or to the product.
- Compare eligible ranges with the target. Never pair the worst old endpoint with the
  best new endpoint and call that the result.
- A result can be accepted while its target stays open. Say both parts plainly.

LayerFS terms: the **Store** is the one database holding committed history.

## What happened

[Issue #226](https://github.com/Ephemeral-AI-Lab/layerfs/issues/226) began with a
100,000-entry pipeline row whose peak RSS was just over one gigabyte. Almost all of
that memory was already resident before the measured timer started. The
measured-region increment was much smaller.

That increment still was not pure product memory. It included the Store connection
and page cache, batch buffers, profile buckets and tree construction. The honest
name was "measured-region RSS increment", not "product memory".

The row also accepted a large canonical byte payload. Compared with those bytes,
the measured-region increment was 9.03% at 10,000 entries and 7.46% at 100,000
entries. The second figure corrected an erroneous 7.42% in the original account.

Two nearby 100,000-entry increments reproduced within 0.57%. That made the small
increment credible, but it did not make it purely product-owned.

The harness was then redesigned in sequence. Prefix copies were removed. The fixture
was streamed. The tree, plan and batches were streamed. Lifetime peak diagnostics
fell sharply, but the sequence was not one controlled experiment.

The corrected eligible ranges told a narrower story. Both the old and new ranges
stayed above the target. The best post-change peak still missed it by a fixed byte
amount. Some of the remaining memory was still harness-owned: the artifact's index
and read buffers, plus the oracle rebuild's listings and files.

The owner accepted the result with the target left open.

## What we tried

**Reading the lifetime peak as product memory failed.** At 100,000 entries, almost
the whole peak predated the measured region. It described the harness fixture more
than the work being measured.

**Subtracting the pre-timer baseline helped.** It turned a frightening peak into a
small measured-region increment. But subtraction alone did not finish attribution,
because the increment still mixed several owners.

**Streaming the harness worked in stages.** Removing prefix copies came first. A
streamed fixture produced the large lifetime-peak drop. Streaming the tree, plan
and batches produced a further drop. These were real improvements, but not cleanly
paired product arms.

**Pairing extremes failed as analysis.** Comparing the highest old peak with the
lowest new peak produced a dramatic endpoint improvement, but it was not a valid
like-for-like result. The corrected ranges had to be judged as ranges.

**Attributing the residue mattered.** The remaining miss was not automatically
product memory. Some of it was still harness structure. That changed the conclusion
from "the product missed" to "the row missed, with ownership still mixed".

## What the numbers said

| Quantity | Values | Evidence |
| --- | --- | --- |
| Lifetime peak RSS at 100,000 entries | 1,050,738,688 B | measured sampled RSS, one sample |
| Pre-timer measured-region baseline | 1,013,219,328 B | measured sampled RSS, one sample |
| Measured-region increment at 100,000 entries | 37,519,360 B | measured sampled RSS, one sample |
| Pre-timer share of the peak | 96% | audit, arithmetic from measured values |
| Canonical bytes accepted at 10,000 entries | 301,171,810 B | audit of fixture accounting |
| Measured-region increment at 10,000 entries | 27,197,440 B | measured sampled RSS, one sample |
| Increment divided by canonical bytes at 10,000 entries | 9.03% | audit, derived arithmetic |
| Canonical bytes accepted at 100,000 entries | 502,914,928 B | audit of fixture accounting |
| Increment divided by canonical bytes at 100,000 entries | 7.46% | audit, derived arithmetic correcting the recorded 7.42% |
| Two nearby 100,000-entry increments | 37,306,368 B and 37,519,360 B | measured sampled RSS, one sample each |
| Difference between those two increments | 0.57% | audit, derived arithmetic |
| Streamed-fixture lifetime peak diagnostic | 882,180,096 → 156,811,264 B | measured diagnostic, one sample per arm |
| Streamed tree, plan and batches diagnostic | 146,735,104 → 108,314,624 B | measured diagnostic, one sample per arm |
| Corrected eligible pre-change range | 153,239,552–168,361,984 B; +84.3%…+102.5% over target | audit, corrected range arithmetic |
| Corrected eligible post-change range | 105,758,720–108,314,624 B; +27.2%…+30.3% over target | audit, corrected range arithmetic |
| Invalid endpoint pairing | +100.6% → +27.2% over target | audit, arithmetic from mismatched extremes; not an eligible result |
| Target peak | 83,148,800 B | audit of the target |
| Best post-change remaining miss | 22,609,920 B | audit, arithmetic from the best post-change peak and target |
| Residual harness-owned listings and files | 4,887,920 B and 5,494,304 B | audit of harness ownership |

Caveats: do not use this sequence as a product-memory comparison with v0.1.6. The
move from about 1.05 GB to about 106 MB spans several harness changes and source
identities. RSS was sampled, not exact live heap.

## What we learned

The general rule: memory has an owner and a time boundary. Before optimizing either
the harness or the product, subtract what was resident before the timer, then
attribute what remains. A peak can be real and still answer the wrong question.

The LayerFS case: the giant peak belonged mostly to the harness fixture. The product
and Store increment was much smaller, but still mixed. Streaming removed a great
deal of harness memory, yet the eligible post-change range remained above target.
The final honest result was improvement plus an open target, not a clean pass.

## Which reference this illustrates

- [Honest measurement](../prove/honest-measurement.md): timer scope, cache and
  setup ownership decide what a measurement means; memory is measured, not assumed.

## Sources

- [Issue #226](https://github.com/Ephemeral-AI-Lab/layerfs/issues/226),
  [closing comment 5771005485](https://github.com/Ephemeral-AI-Lab/layerfs/issues/226#issuecomment-5771005485).
- [Commit c224b04ce](https://github.com/Ephemeral-AI-Lab/layerfs/commit/c224b04ce1ce8e8bf6261669ec455866ee7bcbba),
  prefix-copy removal.
- [Commit 7feee8d90](https://github.com/Ephemeral-AI-Lab/layerfs/commit/7feee8d90aab2048072b3150b9f588d440bdeb29),
  streamed fixture.
- [Commit 6b97bfa3d](https://github.com/Ephemeral-AI-Lab/layerfs/commit/6b97bfa3dad9a05ae05d06cb5bb77db5f229b116),
  streamed tree, plan and batches.
