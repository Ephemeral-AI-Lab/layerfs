# Proving a speedup is still correct

Use this when a faster version is ready and you must show it still computes the same thing
and keeps every guarantee, before you trust, merge or quote its numbers.

**In short:**

- Speed bought by quietly dropping correctness is the third way an optimization lies,
  beside hidden trade-offs and constraint-specialized speed. A wrong answer has no speed.
- Write down what "the same" means before the code: results, stored bytes, replies,
  errors, ordering and failure outcomes. Then compare the new path to the control arm on
  exactly those, on every backend.
- Check a new algorithm against an independent one on many generated inputs, not only
  on the cases you thought of.
- Every new boundary (a pipelined message, a deferred write, a fast-path bound, a
  rollback) gets a test that crosses it: a fault at each message, an input one past each
  bound.
- Derived data is verified on use, counted when stale, and stale is an error in tests.
- Never loosen a test, move a pinned count or flip a protocol setting to admit a speedup.
  A refusal means nothing happened; an unknown outcome is reported, never guessed.

LayerFS terms used below: a **Workspace** is a mounted writable view for one agent call;
the **Store** is the one database holding committed history; a **Commit** publishes a
Workspace's changes into the Store; a **Save** writes the objects a Commit needs; the
**overlay** is a Workspace's private SQLite file of changes; the **control arm** is the
unchanged build measured beside the candidate.

## Decide what "the same" means first

- **Signal:** a speedup PR whose evidence is timings and "all tests pass".
- **Do:** before changing code, list the observables the change must keep, and how each
  will be compared:
  - **Results:** the answer, root or digest of what was produced.
  - **Stored effect:** bytes stored, rows inserted, objects reused, files written.
  - **Replies and errors:** the same success, the same error kind, the same order.
  - **Failure outcomes:** what is left behind when the operation fails halfway.
  - **Guarantees:** durability, permissions, identity, cache coherence, ordering.
  - **Behaviour past each limit:** what happens one step past every bound on the path.
- **Why it works:** a test suite checks what its authors thought of when the old code was
  written. An optimization changes order, batching and state, which the old tests may never
  have exercised. A list written first stops the change from defining its own success.
- **Don't:** let the observable list follow the diff. "Same results" after the fact means
  "the results I happened to check".

## Compare with the control arm, byte for byte

- **Signal:** a reorder, batch, cache, pipelined flight or new early return on a path that
  writes or answers.
- **Do:** run the control arm and the candidate on the same input and compare result
  identity and stored counts exactly, on every backend and every case of the measurement.
  Put the match in the result table, not in prose. If the change is meant to alter
  storage, report raw byte deltas instead and say so.
- **Why it works:** reordering construction is allowed; changing what is stored is not.
  Equal roots and equal stored counts catch a change that does extra, less or different
  work, even when every reply looks right.
- **Costs and limits:** identity checks cover what was produced, not when it became
  visible. A reorder can move a dependency without changing the final bytes, so pair this
  with tests of the order of publication.
- **Example:** LayerFS's round-trip work required the canonical root and the Save's stored
  bytes, inserted, reused and pack counts to equal the control in every cell on SQLite and
  PostgreSQL. Review of a later reorder still found two regressions: a Save could publish
  while a file it referenced was still deferred (`MissingDependency`), and an over-budget
  request took a pack before refusing. Both new regression assertions failed on the landed
  tree and passed with the fix ([PR #821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821)).
- **Don't:** compare against numbers from an older build or another machine. The control
  arm runs now, beside the candidate.

## Check against an independent implementation

- **Signal:** a new algorithm replaces a simple one: a one-pass matcher, a merged walk, a
  streaming reader, an index lookup in place of a scan.
- **Do:** keep or write a slow, obviously correct reference (the old algorithm, a
  whole-history walk, a direct reading of the spec) and check the fast one against it on
  hand-written cases plus many seeded, generated inputs. Include the shapes the fast path
  special-cases and the ones it was not designed for.
- **Why it works:** two implementations rarely share a bug. Generated inputs reach
  combinations nobody writes by hand, such as nested wildcards or criss-cross histories.
- **Costs and limits:** the reference must be independent: a copy of the new logic proves
  nothing. Seeded generation keeps failures reproducible. The reference runs only in tests.
- **Example:** a one-pass glob matcher that reuses two state rows cut a merge rule check of
  20 paths against 122,880 rules from 1,813 to 130 ms on SQLite (measured, one sample). It
  was checked against an independent reading of the syntax on written and 1,500 generated
  patterns × 90 paths, whole and parent matches (audit,
  [PR #1030](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1030),
  [`merge_lww_glob.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/core/crates/layerfs-content/tests/merge_lww_glob.rs)).
  A one-walk merge-base check was compared with the whole-history reference walk on 1,200
  pairs from three seeded random merge graphs (334 criss-crosses), and an existing oracle
  of 4,500 pairs kept passing (audit,
  [PR #1018](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1018)). A streaming read
  past a cache boundary was checked against 66 separate 4 MiB range reads, BLAKE3 and
  length ([PR #1053](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1053)).
- **Don't:** generate only inputs the fast path was built for. The point is the rest.

## Sweep faults at every new boundary

- **Signal:** a change splits one exchange into several, pipelines messages, defers a
  write, or adds a step that can fail after an earlier step succeeded.
- **Do:** inject a dropped connection and a killed server at every message of the new flight,
  one position per run. For each position assert the exact outcome: nothing published, or
  the published state named; the original error kept; no retry, resend or replay. Count the
  positions and check they equal the messages a clean run sends.
- **Why it works:** each new message is a new place to lose a reply. Speed work multiplies
  these places, and a fault between two of them is exactly where "the same result" is
  easiest to lose.
- **Costs and limits:** a sweep is linear in the messages per flight. It proves the
  positions it hits, so a sweep that counts fewer positions than the clean run is a gap.
- **Example:** LayerFS's batched Commit was swept at 202 Commit positions, 101 + 101 on
  a grouped directory read and 34 + 34 on the captured Save flight (audit, test counts).
  A failed construction read ends the Commit before publication with the original error
  ([rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md),
  [`commit_fault`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-store-service/tests/commit_fault/main.rs)).
- **Don't:** add a retry to make a sweep pass. A retry after an unknown outcome can apply
  the same change twice. See [round-trips-and-databases.md](../improve/round-trips-and-databases.md).

## Verify derived data on use; make stale an error in tests

- **Signal:** the optimization stores something derivable to skip work: a location hint,
  an ancestor list, a cached count, a memo.
- **Do:** check the derived value against the authoritative record or the bytes it names
  each time it is used. On a mismatch drop it, count it, and rebuild once from
  authoritative reads; a second failure stands. Add a strict mode that turns a stale
  value into an error, and run tests and benchmarks strict, asserting the stale counter
  is zero. Write a deterministic wrong-hint test.
- **Why it works:** the shortcut can then cost speed, never correctness. Strict mode stops
  a silent fallback from hiding a bug that keeps every number green.
- **Costs and limits:** verification has a cost; include it in the measured phase. A hint
  that is only ever verified for the cases tests reach is still a hint, so cover the
  failure paths too.
- **Example:** LayerFS's PostgreSQL Store keeps each delta chain's ancestor locations. A
  member whose id or pack descriptor disagrees is stale: dropped, counted in
  `chain_hint_stale`, and the walk locates on. Tests and benches ran strict
  (`chain_hint_stale == 0`), including 8 concurrent writers
  ([#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758),
  [PR #774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774),
  [physical storage](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/core/physical-storage/README.md),
  [`chain_hints.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/core/crates/layerfs-storage/tests/read/chain_hints.rs)).
- **Don't:** trust a hint because the benchmark never saw it go stale.

## Test past every fast-path bound, and every rollback

- **Signal:** a fast path that holds only up to a bound (a deferred-work limit, a batch
  size, a provider limit) or keeps state that a failed transaction must undo.
- **Do:** test at the bound, one past it, and mixed across it. Past the bound, assert the
  exact old behaviour, not just "no error". Set fast-path state in the one place every write
  passes through, and test that a rollback restores it.
- **Why it works:** a fast path is usually correct inside its happy region. Its bugs live at
  the seam where it hands over, and in state that outlives a failed attempt.
- **Example:** LayerFS keeps up to 4,096 deleted-but-referenced files per Workspace in
  memory; past that, the exact old SQL path runs. Its tests cover the cap, the fallback,
  rollback and reclamation, including a rollback after a mutation fails reply validation. An
  "overlay never written" flag that skips reads was first set by hand at 11 call sites; the
  merged version sets it in the one write hook and restores it on rollback, with a parity
  test against the old reads
  ([PR #1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042),
  [`orphans.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-overlay/tests/custody/orphans.rs),
  [`empty_overlay.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-overlay/tests/custody/empty_overlay.rs)).
  Another change could send 4,097 pages to a provider with a 4,096-page limit; a reproducer
  requesting 4,097 leaves failed `ObjectLimitExceeded` before the fix
  ([PR #1053](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1053)).
- **Don't:** test only below the bound because the benchmark lives there. See
  [hidden-constraints.md](hidden-constraints.md) for bounds that refuse instead of falling back.

## Treat protocol and settings changes as behaviour changes

- **Signal:** a speedup that negotiates a new protocol flag, turns on a kernel cache, or
  changes a consistency, durability or timeout setting.
- **Do:** treat it as a change to what other programs see, not as a knob. List the
  programs that read the affected output, test them, and keep the guard test that pins the
  negotiated settings. Make it opt-in when only some users gain, and document what is
  still not covered.
- **Why it works:** your tests run your code. A protocol change also runs everyone else's
  readers, libraries and kernels, which assume the old contract.
- **Example:** a bundled speedup turned on FUSE READDIRPLUS (attributes returned with each
  directory listing) and loosened the test that pins the negotiated flags. Some entries were
  sent with inode number 0, which older Go and glibc (before 2.37) directory readers skip,
  so files would vanish from listings
  ([PR #1014](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1014); layerfs-project#291,
  internal tracker). Opt-in kernel writeback caching was reviewed by reading source: a file
  written, renamed over another and still open during a Commit could be captured empty or
  partial. The fix refuses that Commit `Busy`; files created or truncated during a Commit
  and kept open remain uncovered, so writeback stays off by default
  ([PR #852](https://github.com/Ephemeral-AI-Lab/layerfs/pull/852),
  [FUSE kernel route](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/kernel-routes/fuse.md#writeback-mounts)).
- **Don't:** carry a setting change inside a perf commit. It needs its own reason and the
  owner's approval ([landing-an-optimization.md](landing-an-optimization.md)).

## Refusals and outcomes mean exactly what they say

- **Signal:** a new early refusal, budget check or cancellation on a path that already did
  some work; code that treats a lost reply as failure.
- **Do:** a refusal must leave nothing changed, so check limits before taking resources.
  When work did happen, report exactly what is left. When the outcome is unknown, say so
  and resolve it by reading state, never by resending. Test each case.
- **Why it works:** callers act on the outcome. "Refused" that actually published, or
  "failed" that left half a change, sends them to redo or abandon work wrongly. A lost
  reply does not remove a published mutation
  ([AGENTS.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/AGENTS.md#layerfs-mental-model)).
- **Example:** the reorder in [PR #821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821)
  let an over-budget Save take a pack before it refused; the fix checks the budget first. A
  refused unmount was saved as a record and answered every later unmount from it, leaving
  the Workspace stuck ([PR #852](https://github.com/Ephemeral-AI-Lab/layerfs/pull/852)).
  A Commit stopped by a 25 s command limit was reported with its exact custody: 53 packs and
  9,949 locations registered, the Branch at its old head (audit,
  [rules to preserve](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md)).
- **Don't:** add a fallback that runs "just in case" after an unknown outcome.

## Pin shape and result in the same test

- **Signal:** a count test that checks only statement counts, or a correctness test that
  checks only answers.
- **Do:** in one test, at two or more sizes, assert the counts (statements, round trips,
  bytes) and that each answer equals the reference. Assert growth too: doubling the input
  may add at most a stated amount.
- **Why it works:** a count pin alone passes when the code skips needed work; an answer
  check alone passes when the code becomes quadratic again. Together they hold both.
- **Example:** the merge-base test checks statements at 8, 16 and 32 candidates (333 →
  123, 1,165 → 235, 4,365 → 459 for independent candidates; measured counts), fails if
  doubling 16 → 32 adds more than twice what 8 → 16 added, and checks every answer against
  the whole-history walk ([PR #1018](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1018),
  [`merge_base_candidates.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-store-service/tests/history/merge_base_candidates.rs)).

## Never loosen a test to admit a speedup

- **Signal:** a diff that widens an assertion, edits an expected value or golden file,
  marks a test ignored, or changes a pinned count without saying why.
- **Do:** never weaken a surviving assertion. Move a pinned count only in the commit that
  moves it, with the measured cause, and confirm the same results at the new count. In a
  refactor, delete a test that cannot be adapted cheaply, list it, and cover the contract it
  guarded on the new code. Run the full covering suite once at the final commit; a scoped
  run misses pins elsewhere.
- **Why it works:** a loosened test turns a correctness loss into a green run. The final
  full pass catches what scoped runs could not reach.
- **Example:** one LayerFS change lowered writer round trips but left two pinned counts
  stale; the second surfaced only in the full Linux pass before merge. The fix named the
  mechanism and confirmed the same saved objects and roots at the new counts
  ([PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822)).

## Isolate test resources before trusting a failure

- **Signal:** many test binaries run at once against one shared database, server, port or
  directory; failures name locks, `Busy` or ids the test never created; a test fails in
  the parallel run and passes alone; failures appear in tests the change cannot reach.
- **Do:** give each test binary its own resources, or run binaries that share them one at
  a time. When a shared run fails, rerun each failing binary alone before calling the
  failure real or a flake, and record which it was. Fix setup defects (a wrong address
  form, a missing source path) before reading any result.
- **Why it works:** shared resources make one test's state another test's failure. A
  correctness check that fails for the wrong reason is as useless as one that passes for
  the wrong reason, and it tempts people to loosen the test.
- **Costs and limits:** serial runs take longer, and private resources cost setup time.
  Some shared scopes are wider than they look: PostgreSQL advisory locks are scoped to the
  database, so a private schema per test does not separate them.
- **Example:** in one LayerFS full pass, 354 test binaries ran five at a time against one
  PostgreSQL database and six failed. Alone, five passed: four had collided on advisory
  locks and fixed ids shared across test rigs, and one's cause stayed open under heavy
  host load. The sixth was real, a stale pin that also failed at the base commit
  ([one database, one test binary](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/testing/one-database-one-test-binary.md)).
- **Don't:** treat a parallel-run failure as a product regression, or as a flake to ignore,
  until the binary has run alone.

## Keep correctness checks in the measured run

A fast result that is wrong is not a result. Run cheap validation right after each timed
operation and let it invalidate the sample. Keep added verification (digests, oracles,
reopen, fault injection) outside the timer, and show its count is zero inside it, so the
check neither hides nor inflates the cost. Hashing the product itself does is product
work: never disable it to go faster
([benchmark rules](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md)).
See [honest-measurement.md](honest-measurement.md).

## Red flags in review

- Timings and counts with no identity match against the control arm.
- A new algorithm with no reference or generated inputs; tests only in the shapes it favours.
- A new pipelined message, deferred write or early refusal with no fault or rollback test.
- A hint, memo or cache with no verification, stale counter or strict mode.
- A bound with no test one past it; past-the-bound behaviour described but not asserted.
- A protocol flag, kernel cache or durability setting changed in the same diff.
- Removed `assert` lines, edited goldens, `#[ignore]`, or a pin moved with no cause.
- A fix for which no test failed before it
  ([code review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/policy/code-review.md)).

## Checklist

- [ ] Test resources isolated; every parallel-run failure rerun alone before judging it
- [ ] Observables listed before code: results, stored effect, replies, errors, failure outcomes, guarantees
- [ ] Result identity and stored counts equal the control arm in every case, on every backend
- [ ] New algorithm checked against an independent reference on seeded, generated inputs
- [ ] Drop and kill faults at every message of each new flight; position count matches a clean run
- [ ] Derived data verified on use, stale counted, strict mode in tests with the counter at zero
- [ ] Every fast-path bound tested at, past and across it; rollback restores fast-path state
- [ ] Protocol and settings changes split out, guard tests intact, other programs' readers tested
- [ ] Refusals change nothing; uncertain outcomes reported, never resent
- [ ] Count tests pin shape and answers together at two or more sizes
- [ ] No weakened assertion; pins moved only with their cause; full suite run once at the end
- [ ] Each regression test failed before its fix and passes after

## Sources

- Rules and policy:
  [AGENTS.md](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/AGENTS.md),
  [code review policy](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/policy/code-review.md),
  [benchmark rules](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/benchmark_rules.md),
  [rules to preserve when optimizing the Store path](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/rules-to-preserve.md),
  [one database, one test binary](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/testing/one-database-one-test-binary.md)
- Identity and outcomes: [PR #821](https://github.com/Ephemeral-AI-Lab/layerfs/pull/821),
  [#810](https://github.com/Ephemeral-AI-Lab/layerfs/issues/810),
  [#816](https://github.com/Ephemeral-AI-Lab/layerfs/issues/816),
  [PR #822](https://github.com/Ephemeral-AI-Lab/layerfs/pull/822)
- Independent references: [PR #1030](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1030)
  (layerfs-project#273, internal tracker), [PR #1018](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1018),
  [PR #1053](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1053)
- Derived data: [#758](https://github.com/Ephemeral-AI-Lab/layerfs/issues/758),
  [PR #774](https://github.com/Ephemeral-AI-Lab/layerfs/pull/774),
  [physical storage](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/core/physical-storage/README.md)
- Bounds, rollback and protocol: [PR #1042](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1042),
  [PR #1014](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1014) (layerfs-project#291,
  internal tracker), [PR #852](https://github.com/Ephemeral-AI-Lab/layerfs/pull/852),
  [FUSE kernel route](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/architecture/engine/kernel-routes/fuse.md)
