//! Hot-path isolation runtime primitives for the unified database plugin layer:
//! - [`CommitWake`]: 1-slot lock-free coalesced wakeup (0 ms / 0 SQL / 0 locks)
//! - [`BoundedSpillOutbox`]: bounded RAM ring + `0600` spill file with drain and drop counter
//! - [`CircuitBreaker`]: epoch-safe `Closed -> Open -> HalfOpen` isolation
//! - [`PluginSecretBroker`]: `0600` `O_NOFOLLOW` per-plugin secret file outside `DaemonSetup`
//! - [`probe_plugin`]: quick liveness/lag probe + full prefix-isolation probe

use super::taxonomy::{
    DataPlugin, NamespaceSandbox, PluginError, PluginHealth, MAX_PLUGIN_WINDOW_BYTES,
};
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_SECRET_BYTES: u64 = 16 * 1024;
const O_NOFOLLOW: i32 = libc_nofollow();

#[cfg(target_os = "linux")]
const fn libc_nofollow() -> i32 {
    0x0002_0000
}
#[cfg(target_os = "macos")]
const fn libc_nofollow() -> i32 {
    0x0000_0100
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const fn libc_nofollow() -> i32 {
    0
}

/// Lock-free single-slot post-commit wakeup guaranteeing plugins add zero
/// locks, zero SQL statements and zero waits to `Prepare -> Publish -> Settle`.
#[derive(Default)]
pub struct CommitWake {
    latest_seq: AtomicU64,
    pending: AtomicBool,
}

impl CommitWake {
    /// Creates an idle wakeup handle.
    pub const fn new() -> Self {
        Self {
            latest_seq: AtomicU64::new(0),
            pending: AtomicBool::new(false),
        }
    }

    /// Publishes a committed `commit_seq` after the catalog transaction commits.
    /// Returns `true` only when transitioning from idle to pending.
    pub fn notify(&self, commit_seq: u64) -> bool {
        self.latest_seq.fetch_max(commit_seq, Ordering::Release);
        !self.pending.swap(true, Ordering::AcqRel)
    }

    /// Drains the coalesced wakeup on the plugin worker thread.
    pub fn take(&self) -> Option<u64> {
        if self.pending.swap(false, Ordering::AcqRel) {
            Some(self.latest_seq.load(Ordering::Acquire))
        } else {
            None
        }
    }
}

/// Bounded RAM ring with `0600` disk-spill backing for `EventSink` telemetry.
///
/// Accounts for the 4-byte length prefix in `max_spill_bytes`, rejects
/// symlinks and records past `MAX_PLUGIN_WINDOW_BYTES`, truncates partial
/// writes on error, and exposes [`Self::drain_spill`] to reclaim disk space.
pub struct BoundedSpillOutbox {
    ring: VecDeque<Vec<u8>>,
    ring_bytes: usize,
    max_ring_bytes: usize,
    spill_path: PathBuf,
    spill_bytes: u64,
    max_spill_bytes: u64,
    dropped_events: u64,
}

impl BoundedSpillOutbox {
    /// Creates a bounded outbox spilling to `spill_path`, initializing
    /// `spill_bytes` from existing file metadata when present.
    pub fn new(spill_path: PathBuf, max_ring_bytes: usize, max_spill_bytes: u64) -> Self {
        let spill_bytes = fs::symlink_metadata(&spill_path)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        Self {
            ring: VecDeque::new(),
            ring_bytes: 0,
            max_ring_bytes: max_ring_bytes.max(64),
            spill_path,
            spill_bytes,
            max_spill_bytes,
            dropped_events: 0,
        }
    }

    /// Enqueues one encoded telemetry record without blocking the caller.
    pub fn enqueue(&mut self, record: Vec<u8>) {
        if record.len() > MAX_PLUGIN_WINDOW_BYTES || u32::try_from(record.len()).is_err() {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return;
        }
        if self.ring_bytes.saturating_add(record.len()) <= self.max_ring_bytes {
            self.ring_bytes += record.len();
            self.ring.push_back(record);
            return;
        }
        let framed_len = (record.len() as u64).checked_add(4);
        if self.max_spill_bytes > 0 {
            if let Some(add) = framed_len {
                if self
                    .spill_bytes
                    .checked_add(add)
                    .is_some_and(|next| next <= self.max_spill_bytes)
                    && self.append_spill_frame(&record).is_ok()
                {
                    self.spill_bytes += add;
                    return;
                }
            }
        }
        if record.len() <= self.max_ring_bytes {
            while self.ring_bytes.saturating_add(record.len()) > self.max_ring_bytes {
                let Some(old) = self.ring.pop_front() else {
                    break;
                };
                self.ring_bytes = self.ring_bytes.saturating_sub(old.len());
                self.dropped_events = self.dropped_events.saturating_add(1);
            }
            if self.ring_bytes.saturating_add(record.len()) <= self.max_ring_bytes {
                self.ring_bytes += record.len();
                self.ring.push_back(record);
                return;
            }
        }
        self.dropped_events = self.dropped_events.saturating_add(1);
    }

    fn append_spill_frame(&self, record: &[u8]) -> Result<(), ()> {
        let parent = self.spill_path.parent().ok_or(())?;
        ensure_private_dir(parent).map_err(|_| ())?;
        if let Ok(meta) = fs::symlink_metadata(&self.spill_path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(());
            }
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&self.spill_path)
            .map_err(|_| ())?;
        if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
            return Err(());
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| ())?;
        let prev_len = file.seek(SeekFrom::End(0)).map_err(|_| ())?;
        let mut buf = Vec::with_capacity(4 + record.len());
        buf.extend_from_slice(&(record.len() as u32).to_be_bytes());
        buf.extend_from_slice(record);
        if file.write_all(&buf).is_err() {
            let _ = file.set_len(prev_len);
            return Err(());
        }
        Ok(())
    }

    /// Drains up to `max_records` from the spill file, compacting/removing it
    /// once empty so disk space is reclaimed cleanly.
    pub fn drain_spill(&mut self, max_records: usize) -> Result<Vec<Vec<u8>>, PersistenceError> {
        if max_records == 0 {
            return Ok(Vec::new());
        }
        let meta = match fs::symlink_metadata(&self.spill_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(PersistenceError::BackendUnavailable),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(PersistenceError::Malformed);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(&self.spill_path)
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut out = Vec::new();
        let mut consumed = 0u64;
        while out.len() < max_records {
            let mut len_buf = [0u8; 4];
            match file.read_exact(&mut len_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(_) => return Err(PersistenceError::Malformed),
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PersistenceError::Malformed);
            }
            let mut rec = vec![0u8; len];
            file.read_exact(&mut rec)
                .map_err(|_| PersistenceError::Malformed)?;
            consumed += 4 + len as u64;
            out.push(rec);
        }
        let remaining = meta.len().saturating_sub(consumed);
        if remaining == 0 {
            let _ = fs::remove_file(&self.spill_path);
            self.spill_bytes = 0;
        } else {
            let parent = self
                .spill_path
                .parent()
                .ok_or(PersistenceError::Malformed)?;
            ensure_private_dir(parent)?;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp_path = parent.join(format!(".spill.{}.{nanos}.tmp", std::process::id()));
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(O_NOFOLLOW)
                .open(&tmp_path)
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let copied = std::io::copy(&mut file, &mut tmp_file)
                .and_then(|n| tmp_file.sync_all().map(|()| n))
                .map_err(|_| {
                    let _ = fs::remove_file(&tmp_path);
                    PersistenceError::BackendUnavailable
                })?;
            fs::rename(&tmp_path, &self.spill_path).map_err(|_| {
                let _ = fs::remove_file(&tmp_path);
                PersistenceError::BackendUnavailable
            })?;
            self.spill_bytes = copied;
        }
        Ok(out)
    }

    /// Pops the oldest in-memory record.
    pub fn pop_ring(&mut self) -> Option<Vec<u8>> {
        let item = self.ring.pop_front()?;
        self.ring_bytes = self.ring_bytes.saturating_sub(item.len());
        Some(item)
    }

    /// Total records explicitly dropped after overflowing ring and spill budgets.
    pub const fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// Bytes currently spilled to disk.
    pub const fn spill_bytes(&self) -> u64 {
        self.spill_bytes
    }

    /// Bytes currently resident in RAM.
    pub const fn ring_bytes(&self) -> usize {
        self.ring_bytes
    }
}

/// Circuit-breaker state isolating plugin failures from the authoritative Store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BreakerState {
    /// Accepting normal batches.
    Closed,
    /// Shedding work until `until`.
    Open {
        /// Earliest instant a half-open probe is permitted.
        until: Instant,
    },
    /// Allowing one probe request until `probe_expires`.
    HalfOpen,
}

/// Per-plugin circuit breaker (`Closed -> Open -> HalfOpen`) with monotonic
/// permit epochs, stale-probe expiry and overflow-safe cooldown calculation.
pub struct CircuitBreaker {
    state: BreakerState,
    epoch: u64,
    probe_expires: Option<Instant>,
    failures: u32,
    threshold: u32,
    cooldown: Duration,
}

/// Upper bound on breaker cooldown (10 years) so `Instant::checked_add` never overflows.
const MAX_BREAKER_COOLDOWN: Duration = Duration::from_secs(10 * 365 * 86_400);

impl CircuitBreaker {
    /// Creates a breaker tripping after `threshold` consecutive failures.
    pub fn new(threshold: u32, cooldown: Duration) -> Self {
        Self {
            state: BreakerState::Closed,
            epoch: 0,
            probe_expires: None,
            failures: 0,
            threshold: threshold.max(1),
            cooldown: cooldown.min(MAX_BREAKER_COOLDOWN),
        }
    }

    /// Acquires a permit at `now`, returning the active breaker epoch when allowed.
    ///
    /// Pass the returned epoch to [`Self::record_ok_epoch`] or
    /// [`Self::record_failure_epoch`] so stale callers started before an `Open`
    /// or probe transition cannot prematurely close `HalfOpen` or abort a newer probe.
    pub fn try_acquire(&mut self, now: Instant) -> Option<u64> {
        match self.state {
            BreakerState::Closed => Some(self.epoch),
            BreakerState::Open { until } if now >= until => {
                self.epoch = self.epoch.wrapping_add(1);
                self.state = BreakerState::HalfOpen;
                self.probe_expires = now.checked_add(self.cooldown);
                Some(self.epoch)
            }
            BreakerState::HalfOpen if self.probe_expires.is_some_and(|exp| now >= exp) => {
                self.epoch = self.epoch.wrapping_add(1);
                self.probe_expires = now.checked_add(self.cooldown);
                Some(self.epoch)
            }
            BreakerState::Open { .. } | BreakerState::HalfOpen => None,
        }
    }

    /// Returns whether a call is currently permitted at `now`.
    pub fn allow(&mut self, now: Instant) -> bool {
        self.try_acquire(now).is_some()
    }

    /// Records a successful call for `epoch`; ignores stale epochs and `Open`.
    /// Returns `true` when the outcome applied to the current epoch.
    pub fn record_ok_epoch(&mut self, epoch: u64) -> bool {
        if matches!(self.state, BreakerState::Open { .. }) || epoch != self.epoch {
            return false;
        }
        self.failures = 0;
        self.probe_expires = None;
        self.state = BreakerState::Closed;
        true
    }

    /// Records a successful call in the current epoch (never closes an `Open` breaker).
    pub fn record_ok(&mut self) {
        let _ = self.record_ok_epoch(self.epoch);
    }

    /// Records a failure for `epoch`; ignores stale epochs so an older caller
    /// cannot abort a newer probe or re-trip an already recovered epoch.
    /// Returns `true` when the outcome applied to the current epoch.
    pub fn record_failure_epoch(&mut self, epoch: u64, now: Instant) -> bool {
        if epoch != self.epoch {
            return false;
        }
        self.failures = self.failures.saturating_add(1);
        if self.state == BreakerState::HalfOpen || self.failures >= self.threshold {
            self.probe_expires = None;
            self.epoch = self.epoch.wrapping_add(1);
            let until = now.checked_add(self.cooldown).unwrap_or(now);
            self.state = BreakerState::Open { until };
        }
        true
    }

    /// Records a timeout, HTTP 408/429, 5xx or crash in the current epoch.
    pub fn record_failure(&mut self, now: Instant) {
        let _ = self.record_failure_epoch(self.epoch, now);
    }

    /// Current breaker state.
    pub const fn state(&self) -> BreakerState {
        self.state
    }

    /// Current monotonic permit epoch.
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// Host-only secret store placing per-plugin credentials under
/// `<home>/secret/plugin/<store>/<plugin_id>.json` (`0600`, `O_NOFOLLOW`),
/// completely outside catalog tables, Sandbox env and `DaemonSetup`.
pub struct PluginSecretBroker {
    home_root: PathBuf,
}

impl PluginSecretBroker {
    /// Binds to one LayerFS home directory.
    pub fn new(home_root: impl Into<PathBuf>) -> Self {
        Self {
            home_root: home_root.into(),
        }
    }

    /// Computes the validated secret file path for `(store, plugin_id)`.
    pub fn secret_path(&self, store: &str, plugin_id: &str) -> Result<PathBuf, PersistenceError> {
        if !safe_name(store) || !safe_name(plugin_id) {
            return Err(PersistenceError::Malformed);
        }
        Ok(self
            .home_root
            .join("secret")
            .join("plugin")
            .join(store)
            .join(format!("{plugin_id}.json")))
    }

    /// Atomically writes `secret_bytes` via a unique `0600` `O_NOFOLLOW` temp file.
    pub fn put_secret(
        &self,
        store: &str,
        plugin_id: &str,
        secret_bytes: &[u8],
    ) -> Result<PathBuf, PersistenceError> {
        if secret_bytes.len() as u64 > MAX_SECRET_BYTES {
            return Err(PersistenceError::Malformed);
        }
        let path = self.secret_path(store, plugin_id)?;
        let parent = path.parent().ok_or(PersistenceError::Malformed)?;
        ensure_private_dir(parent)?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(".{plugin_id}.{}.{nanos}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&tmp)
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        file.write_all(secret_bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| {
                let _ = fs::remove_file(&tmp);
                PersistenceError::BackendUnavailable
            })?;
        fs::rename(&tmp, &path).map_err(|_| {
            let _ = fs::remove_file(&tmp);
            PersistenceError::BackendUnavailable
        })?;
        Ok(path)
    }

    /// Reads a secret only if it is a regular non-symlink file with mode `0600`
    /// and bounded length (`<= 16 KiB`).
    pub fn read_secret(&self, store: &str, plugin_id: &str) -> Result<Vec<u8>, PersistenceError> {
        let path = self.secret_path(store, plugin_id)?;
        let parent = path.parent().ok_or(PersistenceError::Malformed)?;
        let pmeta =
            fs::symlink_metadata(parent).map_err(|_| PersistenceError::BackendUnavailable)?;
        if pmeta.file_type().is_symlink()
            || !pmeta.is_dir()
            || (pmeta.permissions().mode() & 0o077 != 0)
        {
            return Err(PersistenceError::Refused {
                status: "plugin secret directory permissions or symlink check failed".to_owned(),
            });
        }
        let meta = fs::symlink_metadata(&path).map_err(|_| PersistenceError::Missing)?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SECRET_BYTES {
            return Err(PersistenceError::Refused {
                status: "plugin secret file must be a regular bounded non-symlink file".to_owned(),
            });
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(PersistenceError::Refused {
                status: "plugin secret file permissions are broader than 0600".to_owned(),
            });
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(&path)
            .map_err(|_| PersistenceError::Missing)?;
        let mut buf = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_SECRET_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|_| PersistenceError::Malformed)?;
        if buf.len() as u64 > MAX_SECRET_BYTES {
            return Err(PersistenceError::Malformed);
        }
        Ok(buf)
    }
}

/// Diagnostic report returned by `store doctor` for one database plugin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginDoctorReport {
    /// Plugin health snapshot.
    pub health: PluginHealth,
    /// True when all negative authoritative-prefix probes were refused.
    pub sandbox_isolated: bool,
    /// True when secret file passed `0600` non-symlink check (if provided).
    pub secret_mode_ok: bool,
}

/// Runs quick and full doctor probes against one plugin instance.
pub fn probe_plugin(
    plugin: &dyn DataPlugin,
    sandbox: &NamespaceSandbox,
    expected_store_id: ExternalStoreId,
    head_seq: u64,
    secret_file: Option<&Path>,
    full: bool,
) -> Result<PluginDoctorReport, PluginError> {
    let health = plugin.health(head_seq, Duration::from_secs(5))?;
    if health.store_id != Some(expected_store_id) {
        return Err(PluginError::FenceMismatch(
            "plugin doctor observed missing or mismatched store_id".to_owned(),
        ));
    }
    let secret_mode_ok = match secret_file {
        Some(path) => fs::symlink_metadata(path)
            .map(|m| {
                !m.file_type().is_symlink() && m.is_file() && (m.permissions().mode() & 0o077 == 0)
            })
            .unwrap_or(false),
        None => true,
    };
    let sandbox_isolated = if full {
        let store_packs = if sandbox.store_prefix().is_empty() {
            "packs/0000/0000000000000001-00.lfpack".to_owned()
        } else {
            format!(
                "{}/packs/0000/0000000000000001-00.lfpack",
                sandbox.store_prefix()
            )
        };
        sandbox
            .check_not_authoritative("packs/0000/0000000000000001-00.lfpack")
            .is_err()
            && sandbox.check_not_authoritative(&store_packs).is_err()
            && sandbox.check_not_authoritative("UPPER.LFPACK").is_err()
            && sandbox.resolve("../packs/escape.lfpack").is_err()
    } else {
        true
    };
    Ok(PluginDoctorReport {
        health,
        sandbox_isolated,
        secret_mode_ok,
    })
}

fn ensure_private_dir(dir: &Path) -> Result<(), PersistenceError> {
    fs::create_dir_all(dir).map_err(|_| PersistenceError::BackendUnavailable)?;
    let meta = fs::symlink_metadata(dir).map_err(|_| PersistenceError::BackendUnavailable)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(PersistenceError::Refused {
            status: "plugin directory must not be a symlink".to_owned(),
        });
    }
    let mut perms = meta.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(dir, perms).map_err(|_| PersistenceError::BackendUnavailable)
}

fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
