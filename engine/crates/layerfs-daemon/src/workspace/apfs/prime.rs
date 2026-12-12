//! First mount of an unseen tree over NFSv3, then an APFSX image of that
//! tree for the mounts after it.
//!
//! A cold mount of a multi-directory root that no parked volume or cached
//! image serves pays, before Ready, the whole APFSX synthesis plus one
//! `DiskImages2` attach and container probe (about 130 ms whatever the tree).
//! When the daemon enables it ([`ApfsCache::enable_cold_nfs`], production
//! startup only), such a root with at most [`LOCAL_SYNTH_MAX_BYTES`] of
//! regular-file bytes is mounted over the loopback NFSv3 export instead,
//! whose mount reads nothing ahead. One background thread then synthesizes
//! the root's APFSX image from the Store and promotes it into
//! `apfs-cache/roots/` exactly as a clean unmount promotes a pristine image;
//! later mounts of the root, in any Sandbox of the machine, attach it.
//!
//! The NFSv3 mount is the complete NFS route: status, Commit and unmount
//! dispatch on the export's backend. Priming reads the Store through its
//! control reader, so it goes on after that Workspace unmounts, and writes
//! only a file of this daemon's own work directory before the atomic
//! promotion: a priming that fails or that the daemon's end cuts short leaves
//! no cache entry. It builds this machine's template through
//! [`ApfsCache::load_template`] when that cache holds none yet, which attaches
//! the template image while `newfs_apfs` formats it; that temporary image is
//! in the daemon's work directory too, which a Sandbox's cleanup or the next
//! daemon's reclaim ejects and deletes. Larger roots, roots outside the
//! synthetic subset and every warm root keep the APFSX attach.
//!
//! An empty or tiny flat root attaches a copy of the machine's
//! `template-16k.raw` (or the Sandbox's pre-staged one). While the machine's
//! cache holds none yet, such a root also mounts over NFSv3 first, and the
//! background thread builds `template-16k.raw` instead of the mount: its
//! later mounts attach a copy, and the next Sandbox created on the machine
//! pre-stages one.
use super::{
    image::ApfsCache,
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
const PRIME_READERS: usize = 4;

/// The cold-NFS switch and the roots being primed now.
#[derive(Default)]
pub(crate) struct Primer {
    enabled: AtomicBool,
    running: Mutex<HashSet<ObjectId>>,
    idle: Condvar,
    hook: Mutex<Option<u64>>,
}

impl Primer {
    /// Claims `root` for one priming; false when one already runs.
    fn begin(&self, root: ObjectId) -> bool {
        self.running
            .lock()
            .is_ok_and(|mut running| running.insert(root))
    }

    fn end(&self, root: ObjectId) {
        if let Ok(mut running) = self.running.lock() {
            running.remove(&root);
        }
        self.idle.notify_all();
    }

    /// Waits at most `limit` for the running primings to end.
    pub(crate) fn wait_idle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let Ok(mut running) = self.running.lock() else {
            return;
        };
        while !running.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            match self.idle.wait_timeout(running, left) {
                Ok((guard, _)) => running = guard,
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

    /// The root to prime when `workspace` mounts over NFSv3 now: enabled,
    /// no parked volume and no cached image of its base root, and either a
    /// `General` root with at most [`LOCAL_SYNTH_MAX_BYTES`] of recorded
    /// regular-file bytes, or an empty or tiny root while this machine has
    /// no `template-16k.raw`. `None` (also when a read fails) keeps the
    /// APFSX attach, which then reports any failure itself.
    pub(crate) fn cold_nfs_root(&self, workspace: &BoundWorkspace) -> Option<ObjectId> {
        if !self.primer.enabled.load(Ordering::Acquire) {
            return None;
        }
        let operation = workspace.operation().ok()?;
        let base = operation.workspace().base().ok()?;
        let root = base.identity().0;
        if self.pool().has_parked(root) || self.has_cached_root(root) {
            return None;
        }
        let serial = base.root().root_inode().serial();
        match classify_flat_root(&base, serial, operation.ports()) {
            FlatRootKind::General => {
                (workspace.base_logical()? <= LOCAL_SYNTH_MAX_BYTES).then_some(root)
            }
            FlatRootKind::Empty | FlatRootKind::Tiny16k => {
                (!self.has_16k_raw_template()).then_some(root)
            }
        }
    }

    /// Starts one background priming of `root` unless one already runs.
    pub(crate) fn prime(&self, workspace: Arc<BoundWorkspace>, root: ObjectId) {
        if !self.primer.begin(root) {
            return;
        }
        Primer::ensure_hook(&self.primer);
        let cache = self.clone();
        let spawned = std::thread::Builder::new()
            .name("layerfs-apfs-prime".into())
            .spawn(move || {
                // Below the mounts and calls it shares the machine with.
                layerfs_os::process::utility_qos_this_thread();
                if let Err(detail) = cache.prime_once(&workspace, root) {
                    eprintln!("LAYERFS_APFS_PRIME skipped: {detail}");
                }
                drop(workspace);
                cache.primer.end(root);
            });
        if spawned.is_err() {
            self.primer.end(root);
        }
    }

    fn prime_once(&self, workspace: &BoundWorkspace, root: ObjectId) -> Result<(), String> {
        // The control reader: this Workspace may unmount while priming reads.
        let operation = workspace
            .control_operation()
            .map_err(|error| format!("operation: {error:?}"))?;
        let base = operation
            .workspace()
            .base()
            .map_err(|error| format!("base: {error:?}"))?;
        if base.identity().0 != root {
            return Err("the Workspace base changed".to_owned());
        }
        let serial = base.root().root_inode().serial();
        if !matches!(
            classify_flat_root(&base, serial, operation.ports()),
            FlatRootKind::General
        ) {
            return self.ensure_16k_raw_template().map(drop);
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
            .prime_image_path(root)
            .map_err(|error| format!("work directory: {error}"))?;
        if let Err(detail) = image.write_local_raw(&template_path, &path, &aux, operation.ports()) {
            let _ = fs::remove_file(&path);
            return Err(detail);
        }
        self.promote_clean_image(&path, &Arc::new(image.manifest), root);
        Ok(())
    }
}
