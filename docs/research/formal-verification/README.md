# Layered Zero-Mathlib Formal Verification for LayerFS

> **Status:** Draft design proposal for [#2044](https://github.com/Ephemeral-AI-Lab/layerfs/issues/2044); informative research and specification, not yet an implemented product contract.

---

## 1. Executive Summary

LayerFS already has an unusually clean four-layer Rust architecture (`core/crates/*`, `engine/crates/*`, `control/crates/*`, `api/crates/*`) and prior distributed-protocol model-checking work (`#811` PostgreSQL metadata protocol TLA+ check; `MountHolders` TLA+ noted in `#1963`). What is missing today is **code-level, continuous formal verification** that checks the actual Rust implementation—without rewriting production code, without adding `Cargo.toml` dependencies, and without pulling multi-gigabyte Mathlib caches into local workflows.

This document specifies a **four-layer, zero-intrusion verification architecture** built on [eunomia-bpf/flowlean](https://github.com/eunomia-bpf/flowlean) (`v0.2.0+`) and zero-Mathlib Lean 4:

- **L1 (Control-Flow & Unwind Boundaries)**: direct Charon ULLBC extraction -> symbolic Lean 4 kernel proofs (`decide +kernel`) guarding verify-before-cache, reserve-seal-register, authority/intent admission, GC fence-before-removal, and unwind-safe cleanup (`0 prod LOC` edits).
- **L2 (Bounded Loops & Chain Accounting)**: potential/step-bound proofs via `FlowLean.Account` for bounded trials, paged GC marking, overlay reclaim turns, and delta-chain depth accounting (`#1535`).
- **L3 (Pure Core Value & Layout Proofs)**: Aeneas + zero-Mathlib `FlowLean.RustScalar` proofs scoped strictly to pure `core/crates/*` decoding, path normalization, pack layout, and history ID invariants.
- **L4 (Crash/Concurrency Protocols + Trace Validation)**: compact Lean 4 LTS proofs anchored to real SQLite/PostgreSQL + POSIX crash tests via mandatory test-only JSONL trace replay from real fault/concurrency tests (`flowlean trace-check`), closing the refinement gap seen in standalone TLA+ specs (`#811`, `#1963`).

---

## 2. Motivation, Prior Art in LayerFS, and Non-Goals

### 2.1 Existing Verification Work in LayerFS

This design builds directly on existing LayerFS verification history rather than replacing it:

- **`#811` (Closed — PostgreSQL metadata protocol model check)**: established TLA+ model checking and multi-host chaos testing for `store_lane` `FOR UPDATE`, advisory barriers, optimistic Branch heads, and GC intents.
- **`#1963` (Open — `gc/admission/intents.rs` comment drift)**: while building the `MountHolders` TLA+ model (`Ephemeral-AI-Lab/layerfs-project#406`), contributors discovered a discrepancy between `gc/admission/intents.rs` and `control/crates/layerfs-store/src/admin/route/place_view.rs`. This illustrates the core **model-implementation drift** risk of hand-maintained protocol specs when not automatically checked against code paths or execution traces.
- **`#1535` (Open — `correctness proof` label)**: identified a pure core accounting gap in `core/crates/layerfs-storage/src/encoding/pool/memo.rs` and locator caches where an under-counted delta chain could exceed the depth cap and make a page unreadable. Protocol-level TLA+ cannot verify Rust-level memo/chain arithmetic; code-level formal verification is required.

### 2.2 Explicit Non-Goals

To prevent verification bloat and preserve LayerFS's build-speed and simplicity policies:

1. **No production Rust rewrite**: zero `verus!`-style macros, zero custom Rust compiler forks, and zero changes to `Cargo.toml`, `Cargo.lock`, or `[profile.*]` (`debug = false`).
2. **No Mathlib dependency**: all Lean 4 proofs compile offline against Lean 4 stdlib only.
3. **No generated artifacts in Git**: `.ullbc` dumps, `.lean` extractions, and raw `.jsonl` trace runs are never committed (respecting `docs/policy/documentation-policy.md`).
4. **No full-engine verification of SQLite, PostgreSQL, FUSE, or NFS**: external storage engines remain modeled at the protocol/transaction boundary (L4), never translated into Lean.
5. **No proofs for low-risk surface logic**: CLI argument parsing, output formatting, and diagnostic wording remain tested by standard unit tests. Formal proofs target only **irreversible failure classes**: data loss, silent corruption, path traversal / authority bypass, and deadlock / livelock.

---

## 3. Verification Principle and Trust Model (TCB)

### 3.1 Closing Both Halves of the Correctness Chain

```text
+-----------------------------------------------------------------------------+
|  Production Rust Workspace (core/ + engine/) — 0 prod LOC / 0 Cargo edits   |
+--------------------------------------+--------------------------------------+
                                       │
          ┌────────────────────────────┴────────────────────────────┐
          ▼                                                         ▼
  Direct Code Extraction (Zero Drift)                 Protocol + Trace Anchoring
  ───────────────────────────────────                 ──────────────────────────
  L1: Charon ULLBC -> FlowLean Graph IR               L4: Compact Lean 4 LTS
      -> Symbolic CFG rules (flowlean.toml)               (50-150 LOC/protocol)
      -> Lean 4 kernel (`decide +kernel`)                 Proves unbounded safety
  L2: FlowLean.Account loop/depth bounds                  across arbitrary crashes
  L3: Charon LLBC / Aeneas (pure core/*)                         ▲
      -> FlowLean.RustScalar value proofs                        │
                                                      Test-only JSONL event log
                                                      (trial-fault / ext4 / PG)
                                                      replayed by `trace-check`
```

- **Why L1–L3 have zero refinement gap**: Charon extracts the actual Rust MIR/LLBC directly from the crate being checked. Any refactor that deletes a check, reorders publish steps, or introduces an unwind leak immediately invalidates the kernel proof and prints the shortest symbolic counterexample path:
  ```text
  error: flowlean_decide: MustReachBeforeEvent failed — counterexample path from
  `save::publish::reservation` to exit in {Return, UnwindResume} without cleanup:
  Counterexample: bb0[reserve] -> bb3[Switch] -> bb7[UnwindResume]
  ```
- **Why L4 uses test-only JSONL trace replay**: Cross-process GC, SQLite/PostgreSQL transactions, and POSIX crash recovery execute outside Rust MIR. A small Lean 4 LTS proves the **protocol design** safe over all infinite interleavings and crash points; replaying JSONL traces emitted by existing fault-injection tests verifies that the **real Rust + DB execution** stays inside the proven state machine at every observed step.

### 3.2 Trusted Computing Base (TCB)

Only the Lean 4 typechecker, the minimal `FlowLean` kernel modules (`Graph`, `Properties`, `Account`, `RustScalar`, `Protocol`), and Charon's MIR extraction are trusted:
- Rule pack expansion (`flowlean/rules.py`) and MetaM graph search (`flowlean_decide`) are **untrusted certificate generators**; every generated proof is verified inside the Lean 4 kernel (`decide +kernel`).
- `#flowlean_audit` inspects transitive axiom dependencies across all theorems and aborts the build on `sorryAx`, `Lean.ofReduceBool` (`native_decide`), or any custom axiom.

---

### 3.3 Mandatory Auto-Binding (Zero Detached Models)

A formal proof that stays green when the production Rust implementation is broken creates false confidence and drifts silently (as seen in `#1963` and in the `#2050` review catch where `commit_fence.toml` initially omitted `gen == epoch` present in `FusedCommit.lean`).

Therefore, **automatic code binding is a mandatory, fail-closed CI invariant across every layer—never an opt-in check**. No detached hand-written shadow model may graduate from Draft or pass CI:

| Layer | Mandatory Auto-Binding Mechanism | Fail-Closed CI Gate |
| :--- | :--- | :--- |
| **L1 (CFG / Unwind)** | Live Charon ULLBC extraction from the current Cargo workspace on every run (`flowlean check`) | Fails immediately if a target symbol is renamed/removed, a guard is bypassed, or `flowlean bind-check` detects uncovered target functions or unguarded `unsafe` |
| **L2/L3 (Pure Core Values & Accounting)** | Live Charon -> Aeneas extraction of declared `value_roots` into ephemeral `.lake/generated/ValuesExtracted.lean` (never committed) | Kernel audit gate (`#flowlean_audit_bound`) inspects every theorem's transitive Lean constant dependencies and **rejects any theorem that does not directly reference an Aeneas-extracted Rust symbol** (mechanically ruling out hand-written shadow definitions) |
| **L4a (Protocol Spec Single Source)** | Single-source protocol specification (`flowlean protocol-gen`): one `protocols/*.toml` definition generates both the ephemeral Lean LTS (`State`, `Act`, `init`, `step`, `Inv` under `.lake/generated/`) and the `trace-check` evaluator | Eliminates hand-copied Lean-vs-TOML guard drift by construction—both Lean proofs and runtime trace checks execute the exact same transition relation |
| **L4b (Live Rust Trace Binding)** | Each `[[protocol]]` entry declares a real `trace_cmd` running LayerFS's fault/concurrency Rust tests (emitting ephemeral JSONL under a temp directory, `0 prod LOC`) plus `required_events` coverage | CI runs `trace_cmd` and validates the live execution trace via `flowlean trace-check`; empty or missing-event traces fail. Synthetic traces are strictly restricted to `negative_tests` (proving the spec catches injected faults), never accepted as a substitute for live execution traces |

---

## 4. Comparison with Alternative Approaches and Production Precedent

### 4.1 Real-World Precedent (`bpftime`, `verihook`, `rupti`, `leancc`)

This layered, zero-Mathlib architecture is already validated in CI across multiple production systems Rust repositories sharing [eunomia-bpf/flowlean](https://github.com/eunomia-bpf/flowlean):

| Repository | Systems Domain | Integration Mode | Measured Production Evidence |
| :--- | :--- | :--- | :--- |
| **[eunomia-bpf/bpftime](https://github.com/eunomia-bpf/bpftime)** | Userspace eBPF runtime (SHM, FFI, attach, JIT) | Shared `flowlean` Lake kernel + `SymbolicOrder.lean` + declarative `flowlean.toml` ([#2095](https://github.com/eunomia-bpf/bpftime/pull/2095)) | `0 prod LOC` changed; `5,766` decls & `23/23` extracted fns audited; `20` symbolic rules verified in **`1.4s`** (`27/27` CI green) |
| **[eunomia-bpf/verihook](https://github.com/eunomia-bpf/verihook)** | Inline binary hooking (quiescence, park, patching) | Declarative `verification/flowlean.toml` + `flowlean` CI ([#87](https://github.com/eunomia-bpf/verihook/pull/87), merged) | `0 prod LOC` changed; `10` rules (incl. 2-state `GuardedEvent` slot guard & `/proc` exclusion) in **`1.5s`** Lean / **`1m3s`** total CI |
| **[eunomia-bpf/rupti](https://github.com/eunomia-bpf/rupti)** | GPU/CUPTI profiler (lock-free ring, C ABI, atomics) | Declarative `verification/flowlean.toml` + `flowlean` CI ([#93](https://github.com/eunomia-bpf/rupti/pull/93), merged) | `0 prod LOC` changed; `16` FFI/lock/ring/atomic ordering rules across `11` fns in **`1.0s`** Lean / **`1m9s`** total CI |
| **[eunomia-bpf/leancc](https://github.com/eunomia-bpf/leancc)** | C / C++ / LLVM IR / kernel verification | Separate heavy frontend (CompCert/Clang/ISA) decoupled via Graph IR & axiom-audit model | Keeps Rust crates completely free of CompCert/Clang/LLVM dependencies |

### 4.2 Alternatives Considered

| Approach | Prod Intrusion | Toolchain / Cargo Impact | Proof Coverage | Refactor Resilience | Fit for LayerFS |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Verus** | High (`verus!` rewrite of prod Rust) | Custom Rust fork; breaks `cargo 1.85` build shape | Full functional SMT | Medium (specs interleaved in `src/`) | Poor fit for a fast-moving 4-layer workspace |
| **Native Aeneas + Mathlib** | Zero | Multi-GB Mathlib download & slow builds | Pure functional Rust only; no `unsafe`/FFI/order/DB | High for pure fns | Too heavy without stripping Mathlib; misses CFG & protocol layers |
| **Kani / CBMC** | Zero | Extra harness crates | Bounded unfolding (explodes on GC/pack/hash loops) | High | Useful for isolated fuzz/unit harnesses; no unbounded proofs |
| **Standalone TLA+ / Quint** | Zero | Separate spec tooling (used in `#811`) | Strong distributed/crash protocols | High, **but drifts from code** without trace validation | Complementary for L4 design; misses L1–L3 Rust bugs (e.g. `#1535`) |
| **Clippy / AST linters** | Zero | Minimal | Syntactic only; cannot prove path dominance or unwind cleanup | High | Complementary lint layer, not a path verifier |
| **FlowLean + Zero-Mathlib Lean 4 (Proposed)** | **Zero (`0 prod LOC`, `0 Cargo.toml`)** | **Zero Mathlib; pre-baked `ghcr.io/eunomia-bpf/flowlean`; 10–30s scoped runs** | **Unbounded Lean 4 kernel proofs (L1–L3) + LTS + JSONL trace replay (L4)** | **High (symbolic rules; 0 edits on routine refactors)** | **Directly matches LayerFS's `core/` vs `engine/` split and 120s local test budget** |

---

## 5. Crate-to-Invariant Verification Matrix

Every rule below maps to existing crates and modules on `main`:

### 5.1 L1 — Declarative Symbolic Control-Flow Contracts (`flowlean.toml`)

| Scope (`--scope`) | Target Crate & Modules | Safety Invariants Enforced | FlowLean Primitives |
| :--- | :--- | :--- | :--- |
| `history` | `core/crates/layerfs-history`<br>`admission/{authority,holder,intent}` | History mutations check `authority` / `intent` before committing; `holder` released across `Return` and `UnwindResume` | `requires`, `raii_release` |
| `storage` | `core/crates/layerfs-storage`<br>`read/source/{fetch,locator_cache}`, `pack/cache`, `save/publish/{reservation,seal,register,unsettled}` | **Verify-before-cache**: `layerfs_content::verify::*` dominates cache insert.<br>**Reserve -> Seal -> Register**: strict publish sequence; reservations cleaned on error and unwind. | `requires`, `guarded`, `raii_release` |
| `persistence` | `engine/crates/layerfs-persistence`<br>`gc/{fence,admission/{advisory,authority,intents,removal,sweep},compact}`, `history/graph/fused` | **Fence-before-removal**: S8 advisory lock / authority / fence dominates physical pack deletion & compaction; no removal path bypasses `intents`.<br>Fused commit validates metadata before write. | `requires`, `excludes`, `guarded` |
| `overlay` | `engine/crates/layerfs-overlay`<br>`generation/{capture,install,tickets}`, `custody/*`, `reclaim/{sweep,turn}` | `install` requires valid ticket/capture; `reclaim/sweep` never touches paths still under active `custody`. | `requires`, `excludes`, `guarded` |

Illustrative `tools/verification/flowlean.toml` excerpt (zero MIR block indices):

```toml
[flowlean]
cargo_args = ["--locked", "-p", "layerfs-storage", "--lib"]

[[rule]]
name = "storage_verify_before_pack_cache_insert"
scope = "storage"
kind = "requires"
fn = "layerfs_storage::read::source::fetch::fetch_verified"
before = "layerfs_content::verify::decode::verify_object"
target = "layerfs_storage::pack::cache::PackCache::insert"

[[rule]]
name = "storage_publish_reservation_unwind_safe"
scope = "storage"
kind = "raii_release"
fn = "layerfs_storage::save::publish::publish_batch"
acquire = "layerfs_storage::save::publish::reservation::reserve"
release = "Drop(layerfs_storage::save::publish::reservation::ReservationGuard::DropGlue)"
critical = "layerfs_storage::save::publish::register::register_sealed"
exits = ["Return", "UnwindResume"]
```

*(Exact symbol names are validated against Charon's real ULLBC extraction during Phase 1 implementation.)*

### 5.2 L2 — Bounded Loops & Delta-Chain Accounting (`FlowLean.Account`)

- `core/crates/layerfs-storage/src/save/prepare/{wave,trials}.rs` & `read/source/ring.rs`: bounded retry/trial progression.
- `core/crates/layerfs-storage/src/encoding/pool/memo.rs` (`#1535`): delta-chain depth counter upper-bound invariants preventing silent depth-cap overflow.
- `engine/crates/layerfs-persistence/src/gc/mark/paged.rs` & `engine/crates/layerfs-overlay/src/reclaim/turn.rs`: finite per-turn/per-page budget termination.

### 5.3 L3 — Pure Core Value, Decoding, and Layout Proofs (`core/crates/*` only)

Because `layerfs-content` (only `blake3` + `layerfs-telemetry`), `layerfs-history` (13 `.rs` files), and `layerfs-storage`'s pure layout code have zero async/DB dependencies, Aeneas + zero-Mathlib `FlowLean.RustScalar` cleanly covers:
- `layerfs-content/src/verify/{decode,inode,mapping,window,namespace}.rs`: no slice OOB, no integer overflow, encode/decode roundtrip consistency, bounded read window invariants, and path normalization free of traversal escapes.
- `layerfs-storage/src/pack/{layout,assemble,audit,units}.rs`: offset alignment, non-overlapping chunk spans, and total byte-length conservation.
- `layerfs-history/src/{identity,records}.rs`: monotonic non-colliding ID allocation and scoped range bounds.

### 5.4 L4 — Crash/Concurrency Protocols + Mandatory Single-Source Trace Validation

Three compact Lean 4 LTS models (~50–150 lines each) paired with optional test-only JSONL trace replay:

1. **Store GC Safety (`gc/{mark,fence,admission/intents,removal,compact}`)**:
   - *Invariant*: No physical pack referenced by any live branch head, unsettled intent, or active mount row is ever removed across arbitrary crash/restart interleavings.
   - *Link to `#811` / `#1963`*: unifies `MountHolders` / `intents` admission semantics with live fault-test traces (`tools/ci/test_store_ext4.sh`, PG chaos tests).
2. **Fused Commit & Generation Fence (`history/graph/fused` + `overlay/generation`)**:
   - *Invariant*: No partial commit is observable across SQLite or PostgreSQL; stale-generation writes after a fence bump are always rejected.
3. **Overlay Custody & Orphan Reclaim (`overlay/{custody,reclaim}`)**:
   - *Invariant*: Backing files referenced by any live `open` handle are never reclaimed; post-crash orphans are reclaimed idempotently.

---

## 6. Repository Layout and Developer Ergonomics

### 6.1 Minimal Isolated Directory

```text
tools/verification/
  flowlean.toml            # L1/L2 declarative symbolic rules, split by --scope
  lakefile.toml            # 1-line pinned rev of eunomia-bpf/flowlean (zero Mathlib)
  Proofs/
    Values.lean            # L3 pure core/crates/* theorems only
    Protocol.lean          # L4 GC / Fused Commit / Overlay Custody LTS proofs
  protocols/               # L4 declarative trace-check specs (Phase 3)
    gc.toml
    commit_fence.toml
    overlay_custody.toml
```

### 6.2 Five Guardrails Keeping Developer Burden Near Zero

1. **Zero production or Cargo edits**: ordinary `cargo build` / `cargo test` and `[profile.*]` settings are untouched.
2. **Zero local toolchain setup**: run via the pre-baked container (`ghcr.io/eunomia-bpf/flowlean`)—no local Elan, Lean, Nightly Rust, or Charon setup required.
3. **Fast scoped execution (`10–30s`)**: run only the crate scope touched by a change (`flowlean check -c tools/verification/flowlean.toml --scope storage`), fitting cleanly inside LayerFS's 120-second per-test budget (`AGENTS.md` §4).
4. **Shared infrastructure lives upstream**: `eunomia-bpf/flowlean` owns the Lean kernel, built-in generic packs, scalar shims, LTS framework, and `trace-check` CLI. Everyday contributors edit only concise TOML rules.
5. **Test-only, minimal trace points**: Phase 3 JSONL logging is gated behind a test environment variable (`LAYERFS_TRACE_OUT`), incurs zero production cost, and instruments only ~10–15 top-level protocol boundary events across the 3 critical protocols.

---

## 7. Phased Rollout, Acceptance Criteria, and Rollback

| Phase | Scope | Concrete Acceptance Criteria |
| :--- | :--- | :--- |
| **Phase 1**<br>(L1 Control-Flow MVP) | `layerfs-history`, `layerfs-storage`, `layerfs-persistence/gc`, `layerfs-overlay` | • `0 prod LOC`, `0 Cargo.toml` changes<br>• `flowlean check --scope <mod>` passes `<30s` per scope via `ghcr.io/eunomia-bpf/flowlean`<br>• `0 sorry`, `0 native_decide`, `0 custom axioms`<br>• At least 1 negative regression test proving a deleted guard/fence is caught with a counterexample |
| **Phase 2**<br>(L2 Bounds + L3 Pure Core) | `layerfs-content/verify`, `layerfs-storage/pack/layout` & `encoding/pool/memo.rs` (`#1535`), `layerfs-history/identity` | • Live Charon -> Aeneas extraction runs on declared `value_roots` (no hand-written shadow models)<br>• Offline `lake build` passes with zero Mathlib<br>• `#flowlean_audit` + `#flowlean_audit_bound` confirm `0` forbidden axioms and that every L2/L3 theorem references extracted Rust symbols<br>• Directly addresses delta-chain accounting invariant tracked in `#1535` |
| **Phase 3**<br>(L4 Protocols + Trace Replay) | Store GC, Fused Commit / Fence, Overlay Custody / Reclaim | • Single-source `protocols/*.toml` generates both the Lean 4 LTS and `trace-check` spec (zero hand-copied guard drift)<br>• All 3 Lean 4 LTS proofs pass `#flowlean_audit`<br>• Mandatory `trace_cmd` runs real `settle_faults`, `concurrent_commits`, `unmount/reclaim`, and `kernel/custody` Rust tests (`0 prod LOC`), verifies `required_events` coverage, and passes `flowlean trace-check`<br>• At least 1 injected negative mutation caught per protocol |

**Rollback**: Because verification lives strictly under `tools/verification/` with zero production crate coupling, rolling back any phase is a single directory removal (`git rm -r tools/verification/`) with zero runtime, storage, or API impact.

---

## 8. Open Questions for Maintainer Approval

1. **Scope of Phase 1**: Are `history`, `storage`, `persistence/gc`, and `overlay` the right initial 4 scopes, or should Phase 1 start strictly with `core/crates/*` (`history` + `storage`) first?
2. **Invocation hook**: Should `flowlean check --scope <mod>` be wired into an opt-in helper under `tools/` (matching LayerFS's local-first workflow) or also run in `nightly.yml`?
3. **Alignment with `#811` / `MountHolders` TLA+**: Should Phase 3 reuse the exact state/action vocabulary from `layerfs-project#406`'s `MountHolders` TLA+ spec so TLA+ and Lean/trace-check share one canonical event glossary?
