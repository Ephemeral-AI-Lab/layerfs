# `save-waves` (`SaveWaves.tla`)

Models the live pipelined Save wave protocol (`#342`) on `src/layerfs` `main` (`325c8815a31d51`).

| TLA+ Action | Rust Code on `main` | Notes |
| --- | --- | --- |
| `SendWave` | `core/crates/layerfs-storage/src/save/publish/register.rs:336-421` (`acknowledge_with`, `send`) | Bounded by `IN_FLIGHT = 4`; holds wave locally and links `wave_chain`. |
| `SpawnFail` | `core/crates/layerfs-storage/src/save/publish/register.rs:407-413` | Spawning `layerfs-save-publish` fails; drops `done` sender (disconnects `wave_chain`), aborts Save. |
| `InlineFallback` | `core/crates/layerfs-storage/src/save/publish/register.rs:354-374` | Calls `land()` before publishing inline when `publication_peer()` returns `Ok(None)`. |
| `FinishUpload` / `UploadFail` | `engine/crates/layerfs-persistence/src/backend/postgresql/objects/publish_flight.rs:240-249` (`run_ordered`) | Flight 1 uploads packs in open tx; failure sends `false` on `done` channel. |
| `CommitWave` | `publish_flight.rs:251-266`, `core/crates/layerfs-storage/src/port/persistence.rs:179` (`previous_committed`) | Flight 2 waits on `after.recv()`; returns `Cancelled` unless `Ok(true)`. |
| `CommitUnknown` | `register.rs:443-455, 599-604`, `operation.rs:295-298` | Reply lost or worker thread panicked -> `PersistenceError::Uncertain` -> `write_uncertain = true`. |
| `LandOldest` | `register.rs:433-536` (`land_oldest`, `settle`) | FIFO settle; verifies `lost` winners while wave remains `held`, then releases `held` key. |

## Abstracted Away

Individual pack bytes/object hashes, SQLite single-session path, `settle` returning `Err(Collision)`/`Err(Integrity)` after `done.send(true)` (`register.rs:402,527`), `publication_peer()` errors with waves in flight (`register.rs:348-349`), and concurrent readers observing wrong ordinals (`#1439`). `SaveWavesSafe4.cfg` checks `MaxInFlight = 4` with `AllowSpawnFail = FALSE` and `AllowLostWinner = FALSE` (both enabled at `MaxInFlight = 2` in `Safe2`/`Safe3`). `CanonicalIdle` is declared for config uniformity and unused in `SaveWaves.tla`.
