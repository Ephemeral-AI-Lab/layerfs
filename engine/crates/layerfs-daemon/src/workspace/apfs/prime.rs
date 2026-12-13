//! First mount of an unseen tree over NFSv3, then an APFSX image of that
//! tree for the mounts after it.
//!
//! A cold mount of a multi-directory root that no parked volume or cached
//! image serves pays, before Ready, the whole APFSX synthesis plus one
//! `DiskImages2` attach and container probe. When the daemon enables it
//! ([`ApfsCache::enable_cold_nfs`], production startup only), such a root
//! with at most [`LOCAL_SYNTH_MAX_BYTES`] of regular-file bytes (and no
//! SQLite WAL database files at root) is mounted over the loopback NFSv3
//! export instead, whose mount reads nothing ahead.
//!
//! Background priming uses one low-QoS debounced worker that waits a short
//! quiet window ([`PRIME_QUIET_WINDOW`]) before reading the Store so short
//! one-shot `Exec`/`Commit` calls and tight mount-commit-unmount loops pay
//! zero background CPU/SQLite/SSD contention. Sustained mounts (or a second
//! mount of the same root in the same daemon) synthesize and promote the
//! root's APFSX image into `apfs-cache/roots/` keyed by content identity.
use super::{
    image::{content_cache_key, ApfsCache},
    service::{classify_flat_root, FlatRootKind},
    synth::{open_aux_pool, synthesize_root, SynthOutcome, LOCAL_SYNTH_MAX_BYTES},
};
use crate::store::BoundWorkspace;
use layerfs_content::ObjectId;
use std::{
    collections::HashSet,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, Weak,
    },
    time::{Duration, Instant},
};

/// How long a daemon that ends (normal close or `SIGTERM`) waits for running
/// primings; a forced stop's `SIGKILL` ends them without waiting.
pub(crate) const EXIT_WAIT: Duration = Duration::from_secs(3);
/// Independent read-only Store connections one priming opens.
const PRIME_READERS: usize = 2;
/// Quiet delay before priming a first-seen root so short one-shot commands
/// and rapid commit loops suffer zero SQLite/CPU/SSD contention.
const PRIME_QUIET_WINDOW: Duration = Duration::from_millis(150);
const MAX_SEEN_ROOTS: usize = 64;

struct PendingPrime {
    workspace: Arc<BoundWorkspace>,
    cache_key: ObjectId,
    ready_at: Instant,
}

#[derive(Default)]
struct PrimerState {
    pending: Option<PendingPrime>,
    running: HashSet<ObjectId>,
    seen: HashSet<ObjectId>,
    closing: bool,
    worker_alive: bool,
}

/// The cold-NFS switch and debounced background priming coordinator.
#[derive(Default)]
pub(crate) struct Primer {
    enabled: AtomicBool,
    state: Mutex<PrimerState>,
    cv: Condvar,
    hook: Mutex<Option<u64>>,
}

impl Primer {
    /// Cancels any unstarted debounced prime and waits at most `limit` for
    /// an already-running priming to finish cleanly.
    pub(crate) fn wait_idle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.closing = true;
        state.pending = None;
        self.cv.notify_all();
        while !state.running.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            match self.cv.wait_timeout(state, left) {
                Ok((guard, _)) => state = guard,
                Err(_) => return,
            }
        }
    }

    /// Registers, once, the `SIGTERM` hook that waits for running primings.
    fn ensure_hook(self: &Arc<Self>) {
        let Ok(mut slot) = self.hook.lock() else {
            return;
        };
        if slot.is_none() {
            let weak: Weak<Primer> = Arc::downgrade(self);
            *slot = Some(layerfs_os::process::register_term_cleanup(Box::new(
                move || {
                    if let Some(primer) = weak.upgrade() {
                        primer.wait_idle(EXIT_WAIT);
                    }
                },
            )));
        }
    }
}

impl Drop for Primer {
    fn drop(&mut self) {
        if let Some(id) = self.hook.get_mut().ok().and_then(Option::take) {
            layerfs_os::process::unregister_term_cleanup(id);
        }
    }
}

impl ApfsCache {
    /// Mounts unseen multi-directory roots over NFSv3 first ([module docs](self)).
    pub(crate) fn enable_cold_nfs(&self) {
        self.primer.enabled.store(true, Ordering::Release);
    }

    /// Waits at most [`EXIT_WAIT`] for this daemon's running primings.
    pub(crate) fn wait_priming(&self) {
        self.primer.wait_idle(EXIT_WAIT);
    }

    /// Returns `Some((cache_key, root_serial))` when `workspace` should mount
    /// over NFSv3 now and queue background priming: enabled, no parked volume
    /// and no cached image of its content key, a `General` root without SQLite
    /// WAL files at root, and at most [`LOCAL_SYNTH_MAX_BYTES`] of recorded
    /// regular-file bytes. `None` keeps the APFSX attach.
    pub(crate) fn cold_nfs_root(&self, workspace: &BoundWorkspace) -> Option<(ObjectId, u64)> {
        if !self.primer.enabled.load(Ordering::Acquire) {
            return None;
        }
        let operation = workspace.operation().ok()?;
        let base = operation.workspace().base().ok()?;
        let cache_key = content_cache_key(&base);
        if self.pool().has_parked(cache_key) || self.has_cached_root(cache_key) {
            return None;
        }
        let serial = base.root().root_inode().serial();
        let (kind, has_wal) = classify_flat_root(&base, serial, operation.ports());
        if !matches!(kind, FlatRootKind::General) || has_wal {
            return None;
        }
        (workspace.base_logical()? <= LOCAL_SYNTH_MAX_BYTES).then_some((cache_key, serial))
    }

    /// Enqueues debounced background priming of `cache_key` (superseding any
    /// still-waiting unstarted prime so tight commit loops do zero wasted work).
    pub(crate) fn prime(&self, workspace: Arc<BoundWorkspace>, cache_key: ObjectId) {
        let should_spawn = {
            let Ok(mut state) = self.primer.state.lock() else {
                return;
            };
            if state.closing || state.running.contains(&cache_key) {
                return;
            }
            if state.seen.len() >= MAX_SEEN_ROOTS {
                state.seen.clear();
            }
            let seen_before = !state.seen.insert(cache_key);
            let delay = if seen_before {
                Duration::ZERO
            } else {
                PRIME_QUIET_WINDOW
            };
            state.pending = Some(PendingPrime {
                workspace,
                cache_key,
                ready_at: Instant::now() + delay,
            });
            self.primer.cv.notify_all();
            if state.worker_alive {
                false
            } else {
                state.worker_alive = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        Primer::ensure_hook(&self.primer);
        let cache = self.clone();
        let spawned = std::thread::Builder::new()
            .name("layerfs-apfs-prime".into())
            .spawn(move || {
                layerfs_os::process::utility_qos_this_thread();
                cache.prime_worker_loop();
            });
        if spawned.is_err() {
            if let Ok(mut state) = self.primer.state.lock() {
                state.worker_alive = false;
                state.pending = None;
                self.primer.cv.notify_all();
            }
        }
    }

    fn prime_worker_loop(&self) {
        loop {
            let job = {
                let Ok(mut state) = self.primer.state.lock() else {
                    return;
                };
                loop {
                    if state.closing {
                        state.pending = None;
                        state.worker_alive = false;
                        self.primer.cv.notify_all();
                        return;
                    }
                    let Some(ready_at) = state.pending.as_ref().map(|p| p.ready_at) else {
                        state.worker_alive = false;
                        self.primer.cv.notify_all();
                        return;
                    };
                    let now = Instant::now();
                    if now < ready_at {
                        match self.primer.cv.wait_timeout(state, ready_at - now) {
                            Ok((guard, _)) => state = guard,
                            Err(_) => return,
                        }
                        continue;
                    }
                    let next = state.pending.take().expect("checked above");
                    if state.running.contains(&next.cache_key)
                        || self.has_cached_root(next.cache_key)
                    {
                        continue;
                    }
                    state.running.insert(next.cache_key);
                    break next;
                }
            };

            if let Err(detail) = self.prime_once(&job.workspace, job.cache_key) {
                eprintln!("LAYERFS_APFS_PRIME skipped: {detail}");
            }
            drop(job.workspace);
            if let Ok(mut state) = self.primer.state.lock() {
                state.running.remove(&job.cache_key);
                self.primer.cv.notify_all();
            }
        }
    }

    fn prime_once(&self, workspace: &BoundWorkspace, cache_key: ObjectId) -> Result<(), String> {
        // The control reader: this Workspace may unmount while priming reads.
        let operation = workspace
            .control_operation()
            .map_err(|error| format!("operation: {error:?}"))?;
        let base = operation
            .workspace()
            .base()
            .map_err(|error| format!("base: {error:?}"))?;
        if content_cache_key(&base) != cache_key {
            return Err("the Workspace base changed".to_owned());
        }
        let aux = open_aux_pool(workspace, PRIME_READERS);
        let (template_path, template) = self.load_template()?;
        let SynthOutcome::Synthesized(image) = synthesize_root(
            &template,
            &base,
            &aux,
            operation.ports(),
            LOCAL_SYNTH_MAX_BYTES,
        )?
        else {
            return Err("root is outside the synthetic subset".to_owned());
        };
        if !image.prefers_local_raw() {
            return Err("root exceeds the local synthesis bound".to_owned());
        }
        let path = self
            .prime_image_path(cache_key)
            .map_err(|error| format!("work directory: {error}"))?;
        if let Err(detail) = image.write_local_raw(&template_path, &path, &aux, operation.ports()) {
            let _ = fs::remove_file(&path);
            return Err(detail);
        }
        self.promote_clean_image(&path, &Arc::new(image.manifest), cache_key);
        Ok(())
    }
}
