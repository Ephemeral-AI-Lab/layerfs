# LayerFS TLA+ Concurrency Models (`layerfs-project#406`)

Four TLA+ models checking LayerFS concurrency protocols against `src/layerfs` `main` (`325c8815a31d51`, git `172098711656c8cc7b945d29178901df0b802291`) with TLC v1.8.0 (`2026.12.31.144741`, official SHA-256 `31fe0a81bb10c68f42b1a3fbfb9b3134122e866bfe6191869291b4d41a55191c`).

## Models

| Folder | Protocol | Configs | Findings / status on `main` |
| --- | --- | --- | --- |
| [`commit-head/`](commit-head/README.md) | Concurrent writers, `file` guards (`--expected`, `--unchanged-since`, `--create`), `workspace commit --expected`, lane barrier & `commit_advance_branch` CAS | 11 | Guard docs fixed on `main` (#1305, #1309). Zero lost updates with lane or CAS; removing both violates `NoLostUpdate`. |
| [`save-waves/`](save-waves/README.md) | Live pipelined Save waves (#342): `IN_FLIGHT = 4`, `wave_chain`, `run_ordered` two-flight upload/commit, `hold`/`settle`, `Save::drop` | 8 | All safety invariants hold on `main`; every mutant (`OutOfOrder`, `IgnoreCancel`, `ReleaseHeldEarly`, `DropUncertain`, `NoLandOnFallback`) is caught. |
| [`mount-holders/`](mount-holders/README.md) | Mount-holder `gc_intent` rows across `reclaim_daemon`/`destroy_daemon` (#1349), `machine_stop::ended`, `PlaceAuthority`, `doctor` (#1422), `built_ins::forget_gone` | 9 | #1296 fixed (#1349) and #1297 fixed (#1422) on `main`. Two low-severity notes remain (see below). |
| [`merge-tx/`](merge-tx/README.md) | `merge_roots` single fallback (`Theirs -> Ours`), writeback kernel-ref recheck (`live.rs`), and published-install fold-back (`PendingMerge.merge_base`) | 6 | All safety invariants hold; cycling, dropped `merge_base`, and skipped recheck mutants are caught. |

## Running TLC

`formal/tla/check.sh` does not install system Java. Set `JAVA` (or `JAVA_HOME`) when `java` is not on `PATH`, and optionally `TLA_JAR` to avoid downloading `tla2tools.jar`.

```bash
JAVA=/path/to/java TLA_JAR=/path/to/tla2tools.jar formal/tla/check.sh --workers 1 --jobs 1
JAVA=/path/to/java TLA_JAR=/path/to/tla2tools.jar formal/tla/selftest/run.sh
```

`--jobs N` checks independent configs in parallel (default timeout 120 s per model via `--timeout S`). Temporary TLC metadata stays under `$TMPDIR` and is deleted on exit; the downloaded `$TMPDIR/layerfs-tla-cache/tla2tools-1.8.0.jar` persists for reuse after SHA-256 verification.

## CI Decision

**Kept as a manual/local check (`formal/tla/check.sh`), not CI.** Per `AGENTS.md`, CI is off on all branches; contributors touching commit/head publication, Save wave pipelining, mount-holder reclamation/admission, or merge-on-commit custody run `formal/tla/check.sh` locally (and `selftest/run.sh` when editing `check.sh`).

## Remaining Findings / Issue Notes on `main` (`325c8815a31d51`)

1. **Stale comment in `engine/crates/layerfs-persistence/src/gc/admission/intents.rs:33-36`:** Still claims a later compaction's admission settles mount rows left by a restarted worker, even though compaction runs without a `PlaceView`. (Docs/comment cleanup candidate; not filed yet.)
2. **Intentional `HandBack` discard in `control/crates/layerfs-sandbox/src/record/built_ins.rs:111` (`forget_gone`):** On a PostgreSQL Store with no resolved URL, `mount_intents::opened` returns `HandBack` and `reclaim_daemon` discards it to avoid PostgreSQL I/O under home/Store locks (`mount_intents.rs:105-108`). Modelled by `MountHoldersPgForgetGone.cfg` (`violates:NoSilentLeakedHolder`).

## Optimization

`CommitHead`, `MountHolders`, and `MergeTx` use `CanonicalIdle` (dead-local reset on idle/settled records; `SaveWaves.tla` declares the constant for config uniformity without reading it). `CommitHead` and `MountHolders` use `SYMMETRY` only on unordered model-value sets (never `CHOOSE` or `<`/`>`). See `perf/layerfs-project-406/` for before/after measurements across sizes ≥ 10× apart.
