# Proving a speedup is still correct

Use this before trusting, merging, or quoting any faster path. **A wrong answer has no speed.** Speed bought by quietly weakening outputs, ordering, or guarantees is the third form of optimization lie.

## 1. Define "the same" before editing code

Never accept "timings improved and existing tests pass" — existing tests rarely exercise new batching, reordering, or state transitions. Write down the required observables **before** coding:
- **Results:** answer, canonical root, or content digest.
- **Stored effect:** bytes stored, rows inserted, objects reused, files written.
- **Replies & errors:** same success, error kind, and order.
- **Failure outcomes:** exact state left behind on mid-flight failure.
- **Guarantees:** durability, permissions, identity, cache coherence, ordering.
- **Past-limit behaviour:** exact behaviour one step past every bound.

## 2. Compare byte-for-byte with the live control arm

Run the unchanged control arm and candidate side-by-side on identical inputs, across every backend and measurement case, and put identity/stored-count matches in the result table (not prose). If storage is intentionally changed, report raw byte deltas explicitly.

- **Pair with ordering tests:** identical final bytes do not prove publication order stayed valid. A LayerFS reorder kept final bytes equal yet published a Save while a referenced file was still deferred (`MissingDependency`) and allocated a pack before an over-budget refusal (`PR #821`).

## 3. Differential-test new algorithms against an independent reference

When replacing a simple algorithm (one-pass matcher, merged walk, streaming reader, indexed lookup), check it against a slow, independent reference (old algorithm, whole-history walk, direct spec) on hand-written cases **plus seeded generated inputs** — explicitly including shapes the fast path was *not* designed for.
- *Examples:* One-pass NFA glob matcher diff-tested on 1,500 generated patterns × 90 paths (`PR #1030`); multi-source merge-base diff-tested on 1,200 pairs across seeded random merge graphs with 334 criss-crosses + 4,500-pair oracle (`PR #1018`); streaming read past cache boundary verified against 66 × 4 MiB range reads (`PR #1053`).

## 4. Fault-sweep every new boundary (one attempt, no retry)

Whenever a change splits an exchange, pipelines messages, defers writes, or adds mid-flight failure points:
- Inject dropped connections and killed servers at **every server message** of every new flight, one position per run.
- Assert exact custody at each position: nothing published (or published state named), original error preserved, zero retries/resends/replays.
- Verify the swept position count equals the clean-run message count (fewer positions = a test gap). LayerFS swept 202 Commit positions ([`commit_fault`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/engine/crates/layerfs-store-service/tests/commit_fault/main.rs)). Never add retries to make a sweep pass.

## 5. Verify derived data on use; make stale an error in tests

For any stored hint, ancestor list, cached count, or memo:
1. Verify on use against authoritative records/bytes.
2. On mismatch: drop it, increment a stale counter, rebuild once from authoritative reads; fail on a second mismatch.
3. Add a **strict mode** turning staleness into an error, run tests and benchmarks strict (`stale == 0`, including concurrent writers), and add a deterministic wrong-hint test (e.g., PostgreSQL `chain_hint_stale`, `PR #774`). Include verification cost inside the timed phase.

## 6. Test at, past, and across every fast-path bound + rollback

Fast-path bugs live at hand-over seams and in state surviving failed transactions:
- Test at the bound, `bound + 1`, and mixed across it — asserting the **exact old behaviour**, not merely "no error" (e.g., 4,096 deferred unlinks + fallback + rollback after reply-validation failure, `PR #1042`; 4,097-leaf reproducer catching a 4,096-page provider limit, `PR #1053`).
- Set fast-path state in the **single hook** every write passes through (not scattered call sites) and assert rollback restores it (empty-overlay flag moved from 11 manual sites to 1 write hook, `PR #1042`).

## 7. Treat protocol, metadata, and settings changes as behaviour changes

- Negotiated protocol flags, kernel caches, durability settings, and semantic metadata (like `mtime`, which drives bytecode validation and incremental builds — see [experiences.md](experiences.md)) affect external readers, kernels, and libraries.
- Split setting and protocol changes out of perf commits — each needs its own standalone ablation and owner approval; keep guard tests intact, test external readers, make narrow wins opt-in, and document uncovered cases.
- *Examples:* Bundled FUSE `READDIRPLUS` loosened flag tests and emitted inode 0, causing older Go/glibc readers to drop files (`PR #1014`). Opt-in kernel writeback caching stays off by default because open created/truncated files during Commit remain uncovered (`PR #852`).

## 8. Refusals, uncertain outcomes, and test integrity

- **Refusals and outcomes mean exactly what they say:** check limits before taking resources (`PR #821`) so refusals leave nothing changed, and never cache a refused operation as a permanent answer (`PR #852`). When partial work did happen, report exactly what is left (e.g., packs/locations registered, old head intact). When the outcome is unknown, report it and resolve by reading state — never resend and never add a speculative "just in case" fallback. Test refusal, known partial effect, and unknown outcome separately.
- **Pin shape and answer in the same test:** at ≥ 2 sizes, assert both bounded count growth (e.g., 16→32 adds ≤ 2× what 8→16 added) and reference-matching answers (`PR #1018`).
- **Never loosen a test to admit a speedup:** never widen assertions, edit goldens, ignore tests, or move pinned counts without a measured cause in the commit that moves them. In a refactor, delete a test that cannot be adapted cheaply, list it, and cover the contract it guarded on the replacement code. Run the full covering suite once at the final commit (scoped runs miss stale pins elsewhere, `PR #822`). Confirm every regression test fails before its fix and passes after.
- **Isolate test resources before judging failures:** give each test binary private DBs/ports/dirs (note: PostgreSQL advisory locks are database-wide, not schema-scoped). Rerun any parallel-suite failure alone before calling it a regression or a flake (of 6 failures in a 354-binary parallel run, 5 passed alone: 4 were shared-DB advisory-lock/fixed-id collisions and 1 stayed unclassified under heavy host load; the 6th was a real stale pin that also failed at the base commit).
- **Keep validation in measured runs:** run cheap validation right after each timed op to invalidate bad samples; keep extra verification (oracles, digests, fault injection) outside the timer and verify its count inside the timer is zero. Never disable product hashing for speed.

## Review red flags

- Timings/counts with no byte-identical control match.
- New algorithm with no independent reference or generated inputs.
- New pipelined flight, deferred write, or early refusal with no fault/rollback test.
- Hint/memo/cache lacking verification, stale counter, or strict mode.
- Fast-path bound without a `bound + 1` parity test.
- Protocol flag, kernel cache, or durability change riding inside a perf diff.
- Weakened assertions, edited goldens, `#[ignore]`, unattributed pin moves, or fixes with no prior failing test.
