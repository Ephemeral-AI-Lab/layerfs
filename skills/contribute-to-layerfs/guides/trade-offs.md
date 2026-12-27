# Trade-offs

A `{perf}` change often makes one thing better by making another worse. That
is allowed when the price is small, known and limited. All numbers here are
examples.

```text
                    speed
                     /\
                    /  \
                   /    \
                  / disk \
                 /        \
                +----------+
              CPU          RAM

   Pull one corner and another one usually pays.
```

**Contents:** [Look for a free gain first](#look-for-a-free-gain-first) · [Common trades](#common-trades) · [Three examples](#three-examples) · [Is it a fair trade](#is-it-a-fair-trade) · [Pay the smallest price](#pay-the-smallest-price) · [Write it down](#write-it-down)

## Look for a free gain first

Work that is not done costs nothing: a repeated read, a statement for each
file, a comparison nobody needs. Remove that before you spend RAM or CPU. A
free gain needs no trade and is accepted fastest.

## Common trades

| Gains | Pays with | Fair when | The trap |
| --- | --- | --- | --- |
| speed | RAM | the buffer has a fixed limit and is freed when idle | the limit counts for each Workspace: four pay four times |
| speed | CPU | almost never, see below | cores are shared: with 4 Workspaces at once the gain is gone |
| RAM | speed, CPU | large inputs get a fixed limit, small ones stay as fast | every small file now pays too |
| disk | CPU, speed | the data is kept long and read rarely | reading gets slower as well |
| one case | another case | the slower case is rare, and only a little slower | the "rare" case is what most people do |

**CPU for a faster Commit is the owner's decision,** however small it is. The
Store is often remote and the cores are shared with builds and agents, so
remove waiting and repeated work instead.

**Never part of a trade:** correct results, kept data, the concurrency model,
and the fixed limit on a buffer
([costs](../../maintain-layerfs/costs.md#never-traded-for-speed)).

## Three examples

Each row has its own scale, and a shorter bar is better. Who can accept it
comes from the [limits](../../maintain-layerfs/costs.md#limits).

```text
RAM for speed: read the next files ahead from a remote Store

           BEFORE                      AFTER
time       |################ 200 ms    |#######          90 ms     -55%  goal
CPU        |################ 100 ms    |################ 102 ms    +2%
peak RAM   |##############   62 MB     |################ 70 MB     +8 MB paid
idle RAM   |################ 20 MB     |################ 20 MB     same
disk       |                 0 KB      |                 0 KB      same
```

**A maintainer can accept it:** a large gain, for a small and fixed price.

```text
CPU for disk: pack the data harder

           BEFORE                      AFTER
time       |###############  1,000 ms  |################ 1,060 ms  +6%  paid
CPU        |###############  500 ms    |################ 540 ms    +8%  paid
peak RAM   |################ 62 MB     |################ 62 MB     same
idle RAM   |################ 20 MB     |################ 20 MB     same
disk       |################ 100 MB    |##########       60 MB     -40%  goal
```

**The owner decides:** the gain is real, but time and CPU are over a
maintainer's limits.

```text
CPU for speed: do the same work on four cores

           BEFORE                      AFTER
time       |################ 400 ms    |#############    320 ms    -20%  goal
CPU        |###########      400 ms    |################ 560 ms    +40% paid
peak RAM   |###########      62 MB     |################ 90 MB     +28 MB paid
4 at once  |############     1,600 ms  |################ 2,100 ms  +31% slower
```

**Refused:** the CPU price is larger than the gain, and with four Workspaces
at once it is slower than before.

## Is it a fair trade

Go through the reviewer's
[questions](../../maintain-layerfs/costs.md#judging-a-trade) before you open the
pull request, and change what gets a "no". Two of them surprise people most:

- **Is the price fixed?** 8 MB is a price. "Grows with the files" is not.
- **Does it hold with 4 Workspaces at once?** Multiply the RAM, and share the
  cores.

## Pay the smallest price

When a size buys the gain, such as a buffer or a group, try three or four
sizes and take the smallest one that gives most of it:

```text
buffer     time
  none     200 ms  |####################
  2 MB     120 ms  |############
  8 MB      90 ms  |#########              <- take this one
 32 MB      86 ms  |#########              4 times the RAM for 4 ms
```

One run of each size, by hand, is enough to choose. The
[mini benchmark](mini-bench.md) then measures only the chosen one.

## Write it down

In **The trade** of the pull request
([template](../templates/pr-block/perf.md)): what it gains, what it pays, the
limit, and the sizes you tried. If nothing got worse, say "nothing measured
got worse". A small honest price is fine, and a hidden one is not.
