//! The synthetic kernel's state: the export's bounds, the table of what it
//! holds for a stateless client, and the [`Kernel`] that owns both.
use super::lru::LruMap;
use crate::{
    kernel::read::failure,
    protocol::{
        attributes::{Identity, Status},
        handle::SqliteHandles,
    },
};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::{Fence, MountServices, RequestServices};
use layerfs_vfs::{requests::MutationFailure, ViewStat};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
};

/// Implicit file descriptors kept open at once.
pub const FILES_HELD: usize = 1024;
/// Implicit directory descriptors (enumerations) kept open at once.
pub const DIRECTORIES_HELD: usize = 256;
/// EXCLUSIVE CREATE verifiers remembered for retransmissions.
pub const VERIFIERS_HELD: usize = 1024;
/// Lookup references an export keeps by default before collecting.
pub const LOOKUPS_HELD: usize = 65_536;
/// Listed names an export keeps by default; the first pruning of names no
/// open descriptor published comes at twice this many.
pub const COOKIES_HELD: usize = 65_536;
/// Cookies remembered as refused after a listing of their whole directory
/// found no name for them; the set is cleared when it reaches this many.
pub(super) const REFUSED_HELD: usize = 1024;
/// Remembered names beyond which a handle of a forgotten serial is stale.
pub(super) const NAMES_HELD: usize = 4 * 1024 * 1024;
/// Parents resolved again for one handle at most (directory depth).
pub(super) const DEPTH: usize = 4096;
/// Serials used within this many most recent uses are never collected: a
/// call another connection is serving may be about to use them.
pub const RECENT_KEPT: u64 = 64;

/// A name in one directory: (directory serial, name bytes).
pub(crate) type Named = (u64, Vec<u8>);
/// What one client directory cookie stands for.
pub(crate) struct Cookie {
    /// The name the cookie follows in its directory.
    pub name: Box<[u8]>,
    /// The latest descriptor that published the name and the engine offset
    /// it published it at. `None` only for a name this export removed after
    /// its entry was pruned: the removal records the name again, with no
    /// publisher, so its cookie still resumes after it (see
    /// [`Kernel::name_removed`]).
    pub publisher: Option<(u64, u64)>,
    /// The cookie is not its name's hash, or another name probed past it:
    /// never pruned, so both names keep their cookies.
    pub pinned: bool,
    /// [`Table::cookie_prunings`] when this export last removed the name:
    /// the next pruning keeps it.
    pub removed: Option<u64>,
}
/// An EXCLUSIVE CREATE's verifier, the serial it created and its last use.
pub(crate) type Verified = ([u8; 8], u64, u64);

/// One implicit file descriptor.
#[derive(Clone)]
pub(crate) struct Held {
    pub handle: u64,
    /// The facts last published or observed for the file through this
    /// descriptor. A COMMIT is answered from them.
    pub stat: ViewStat,
    pub writable: bool,
    pub users: Arc<AtomicUsize>,
}

#[derive(Default)]
pub(crate) struct Table {
    /// Serials holding the export's one lookup reference (the root's is implicit).
    pub lookups: HashSet<u64>,
    /// Shared invalidation marker for each in-flight leaf reacquisition.
    pub leaf_recoveries: HashMap<u64, Arc<std::sync::atomic::AtomicBool>>,
    /// Directory serial -> the parent it was last seen under.
    pub parents: HashMap<u64, u64>,
    /// File serial -> its implicit descriptor.
    pub files: LruMap<Held>,
    /// Descriptor ID -> serial for closes removed from the cache but still owed.
    pub retiring_files: HashMap<u64, u64>,
    /// Directory descriptor -> directory serial.
    pub directories: LruMap<u64>,
    /// Directory descriptor -> the requests that claim it. Eviction passes
    /// over a claimed descriptor (see [`super::DirectoryClaim`]).
    pub directory_claims: HashMap<u64, usize>,
    /// The listed names: (directory serial, client cookie) -> the name the
    /// cookie stands for and the latest open descriptor that published it.
    /// A name's cookie is a keyed hash of (directory serial, name), so
    /// forgetting an entry never renumbers a name (see
    /// [`Kernel::continuing`]).
    pub cookies: HashMap<(u64, u64), Cookie>,
    /// The key of [`Table::cookies`]' hash, drawn once per export.
    pub cookie_key: std::hash::RandomState,
    /// Entries [`Table::cookies`] kept after its last pruning.
    pub cookies_pruned: usize,
    /// Prunings of [`Table::cookies`] so far.
    pub cookie_prunings: u64,
    /// Names marked removed since the last pruning. At most the export's
    /// `cookies_held` are, so what one pruning keeps for them is bounded.
    pub cookies_removed: usize,
    /// (directory serial, cookie) pairs that a listing of the whole
    /// directory found no name for: refused again without a listing, until
    /// a reply gives a name that cookie, a name is made in the directory or
    /// an install clears it. At most [`REFUSED_HELD`].
    pub cookies_refused: HashSet<(u64, u64)>,
    /// Silly-renamed inodes: (directory, client name) -> serial. Their
    /// descriptors are never evicted; their source name is gone.
    pub silly: HashMap<Named, u64>,
    /// Reference counts of `silly` values by serial for O(1) pin checks.
    silly_counts: HashMap<u64, usize>,
    /// Silly renames that still need to publish their synthetic names.
    pub pending_silly: HashMap<u64, usize>,
    /// The first file close whose outcome the export could not confirm.
    pub file_close_failure: Option<super::FileCloseFailure>,
    /// EXCLUSIVE CREATE: (directory, name) -> (verifier, serial, last use).
    pub verifiers: HashMap<Named, Verified>,
    /// Serial -> the name it was last reached by, kept after its reference
    /// is collected so a later handle can be resolved again.
    pub names: HashMap<u64, Named>,
    /// Every observed (directory, name) -> serial, including hard-link aliases.
    /// A second name does not retire the first; unlink/rename remove known
    /// vanished names, and retiring a serial removes all its keys.
    pub by_name: HashMap<Named, u64>,
    /// Serial -> the names it is reached by besides [`Table::names`]: the
    /// hard-link aliases it was also observed under. Every key of
    /// [`Table::by_name`] is one of the two, so dropping one record removes
    /// exactly its own keys instead of scanning the whole index.
    pub aliases: HashMap<u64, Vec<Named>>,
    /// Serial -> last use, for the collection order.
    pub used: HashMap<u64, u64>,
    /// Serials marked for a cache refresh: the mode asked, and when.
    pub refreshing: HashMap<u64, (u32, std::time::Instant)>,
    /// Directory serial -> the facts last published or observed for it. A
    /// change of an AppleDouble companion names a directory but changes
    /// nothing in it, so its `wcc_data` answers from here (see
    /// [`Kernel::directory_wcc`]).
    pub directory_stats: HashMap<u64, ViewStat>,
    pub tick: u64,
}
impl Table {
    pub fn tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }
    /// Serials kept alive by a silly name.
    pub fn pinned(&self, serial: u64) -> bool {
        self.silly_counts.contains_key(&serial)
    }
    /// Serials whose descriptor cannot be retired by cache eviction or drain.
    pub fn file_pinned(&self, serial: u64) -> bool {
        self.silly_counts.contains_key(&serial) || self.pending_silly.contains_key(&serial)
    }
    /// Files which cannot be retired by cache eviction or a Commit drain.
    pub fn pinned_files(&self) -> impl Iterator<Item = u64> + '_ {
        self.silly_counts
            .keys()
            .copied()
            .chain(self.pending_silly.keys().copied())
    }
    pub(crate) fn insert_silly(&mut self, key: Named, serial: u64) -> Option<u64> {
        *self.silly_counts.entry(serial).or_default() += 1;
        let replaced = self.silly.insert(key, serial);
        if let Some(old) = replaced {
            self.decrement_silly_count(old);
            if old != serial {
                let evictable = !self.file_pinned(old);
                self.files.set_evictable(old, evictable);
            }
        }
        self.files.set_evictable(serial, false);
        replaced
    }
    pub(crate) fn remove_silly(&mut self, key: &Named) -> Option<u64> {
        let serial = self.silly.remove(key)?;
        self.decrement_silly_count(serial);
        let evictable = !self.file_pinned(serial);
        self.files.set_evictable(serial, evictable);
        Some(serial)
    }
    pub(crate) fn reserve_pending_silly(&mut self, serial: u64) {
        *self.pending_silly.entry(serial).or_default() += 1;
        self.files.set_evictable(serial, false);
    }
    pub(crate) fn release_pending_silly(&mut self, serial: u64) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.pending_silly.entry(serial)
        {
            if *entry.get() == 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
        let evictable = !self.file_pinned(serial);
        self.files.set_evictable(serial, evictable);
    }
    fn decrement_silly_count(&mut self, serial: u64) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.silly_counts.entry(serial)
        {
            if *entry.get() == 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
    /// Records that `serial` is reached as `named`.
    pub(crate) fn bind_name(&mut self, named: Named, serial: u64) {
        self.by_name.insert(named, serial);
    }
    /// Remembers that `serial` is also reached as `named`, a name beyond its
    /// remembered one, so dropping the serial needs no scan of `by_name`.
    pub(crate) fn remember_alias(&mut self, serial: u64, named: &Named) {
        let aliases = self.aliases.entry(serial).or_default();
        if !aliases.iter().any(|alias| alias == named) {
            aliases.push(named.clone());
        }
    }
    /// Drops `named`, which `serial` no longer holds. Returns whether it did.
    pub(crate) fn unbind_name(&mut self, named: &Named, serial: u64) -> bool {
        if self.by_name.get(named) != Some(&serial) {
            return false;
        }
        self.by_name.remove(named);
        self.drop_alias(serial, named);
        true
    }
    /// Drops `named` whatever serial holds it, and its alias record.
    pub(crate) fn unbind_any(&mut self, named: &Named) -> Option<u64> {
        let serial = self.by_name.remove(named)?;
        self.drop_alias(serial, named);
        Some(serial)
    }
    fn drop_alias(&mut self, serial: u64, named: &Named) {
        let Some(aliases) = self.aliases.get_mut(&serial) else {
            return;
        };
        aliases.retain(|alias| alias != named);
        if aliases.is_empty() {
            self.aliases.remove(&serial);
        }
    }
    /// Drops every key `serial` holds: its remembered name and its aliases.
    pub(crate) fn unbind_serial(&mut self, serial: u64) {
        if let Some(named) = self.names.remove(&serial) {
            if self.by_name.get(&named) == Some(&serial) {
                self.by_name.remove(&named);
            }
        }
        for named in self.aliases.remove(&serial).unwrap_or_default() {
            if self.by_name.get(&named) == Some(&serial) {
                self.by_name.remove(&named);
            }
        }
    }
    /// Remembers an EXCLUSIVE CREATE verifier under `named`, evicting the
    /// least recently used entry when inserting a new key at capacity.
    /// Companion serials are monotonic, so a late companion record never
    /// overwrites a newer companion's entry.
    pub(crate) fn remember_verifier(&mut self, named: Named, verifier: [u8; 8], serial: u64) {
        if crate::apple_double::companions::companion(serial)
            && self.verifiers.get(&named).is_some_and(|entry| {
                crate::apple_double::companions::companion(entry.1) && entry.1 > serial
            })
        {
            return;
        }
        if !self.verifiers.contains_key(&named) && self.verifiers.len() >= VERIFIERS_HELD {
            let oldest = self
                .verifiers
                .iter()
                .min_by_key(|(_, entry)| entry.2)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.verifiers.remove(&oldest);
            }
        }
        let tick = self.tick();
        self.verifiers.insert(named, (verifier, serial, tick));
    }
    /// Drops any remembered EXCLUSIVE CREATE verifier bound to `serial`.
    pub(crate) fn forget_verifier_serial(&mut self, serial: u64) {
        if !self.verifiers.is_empty() {
            self.verifiers.retain(|_, entry| entry.1 != serial);
        }
    }
    /// Drops any remembered EXCLUSIVE CREATE verifiers bound to `serials`.
    pub(crate) fn forget_verifier_serials(&mut self, serials: &HashSet<u64>) {
        if !self.verifiers.is_empty() && !serials.is_empty() {
            self.verifiers
                .retain(|_, entry| !serials.contains(&entry.1));
        }
    }
}
/// One kernel mount served over NFS: its ports and its synthetic kernel state.
pub struct Kernel {
    pub(super) services: Arc<dyn MountServices>,
    pub(super) fence: Fence,
    pub(super) mount: KernelMount,
    pub(super) identity: Identity,
    pub(super) handles: SqliteHandles,
    pub(super) table: Mutex<Table>,
    pub(super) files_drained: Condvar,
    pub(super) requests: AtomicU64,
    /// Mutations whose failure keeps engine custody (possibly a publication
    /// ticket): kept, never released or undone on a guess, as the FUSE
    /// connection retains them.
    pub(super) retained: Mutex<Vec<MutationFailure>>,
    /// Keep macOS AppleDouble (`._*`) names out of the Workspace: a regular
    /// file lives in the export alone (see [`crate::apple_double`]), any
    /// other kind is refused.
    pub(super) refuse_apple_double: bool,
    /// The AppleDouble companions held in memory.
    pub(crate) companions: Mutex<crate::apple_double::companions::Companions>,
    /// Lookup references kept before the least recently used are collected.
    pub(super) lookups_held: usize,
    /// Listed names kept before the first pruning of those no open
    /// descriptor published.
    pub(super) cookies_held: usize,
    /// References collected, handles resolved again, and resolutions that
    /// found another serial or none (stale), over the export's life.
    pub(super) collected: AtomicU64,
    pub(super) resolved: AtomicU64,
    pub(super) unresolved: AtomicU64,
    /// Silly renames served as unlinks, and creations refused by name.
    pub(crate) silly_renamed: AtomicU64,
    pub(crate) names_refused: AtomicU64,
    /// AppleDouble companions created in memory.
    pub(crate) names_detached: AtomicU64,
}
impl Kernel {
    pub fn new(services: Arc<dyn MountServices>, mount: KernelMount, uid: u32, gid: u32) -> Self {
        let root = mount.root_serial();
        Self {
            services,
            fence: Fence::default(),
            mount,
            identity: Identity {
                root,
                uid,
                gid,
                fsid: mount.owner_id(),
            },
            handles: SqliteHandles::new(mount.owner_id()),
            table: Mutex::default(),
            files_drained: Condvar::new(),
            requests: AtomicU64::new(1),
            retained: Mutex::default(),
            refuse_apple_double: false,
            companions: Mutex::default(),
            lookups_held: LOOKUPS_HELD,
            cookies_held: COOKIES_HELD,
            collected: AtomicU64::new(0),
            resolved: AtomicU64::new(0),
            unresolved: AtomicU64::new(0),
            silly_renamed: AtomicU64::new(0),
            names_refused: AtomicU64::new(0),
            names_detached: AtomicU64::new(0),
        }
    }
    /// Whether creating `._*` names is refused (see [`crate::kernel::names`]).
    pub fn refusing_apple_double(mut self, refuse: bool) -> Self {
        self.refuse_apple_double = refuse;
        self
    }
    pub fn refuses_apple_double(&self) -> bool {
        self.refuse_apple_double
    }
    /// How many listed names are kept before the first pruning (at least 4).
    pub fn holding_cookies(mut self, cookies: usize) -> Self {
        self.cookies_held = cookies.max(4);
        self
    }
    /// How many lookup references are kept before collection (at least 4).
    pub fn holding(mut self, lookups: usize) -> Self {
        self.lookups_held = lookups.max(4);
        self
    }
    pub fn identity(&self) -> Identity {
        self.identity
    }
    pub fn root(&self) -> u64 {
        self.identity.root
    }
    pub fn mount(&self) -> KernelMount {
        self.mount
    }
    pub fn encode(&self, serial: u64) -> Vec<u8> {
        self.handles.encode(serial).to_vec()
    }
    pub(crate) fn table(&self) -> MutexGuard<'_, Table> {
        self.table
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
    /// Keeps a failed mutation's remaining custody.
    pub(crate) fn retain(&self, failure: MutationFailure) {
        self.retained
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(failure);
    }
    pub fn request(&self) -> Result<(Arc<dyn RequestServices>, u64), Status> {
        let services = self.services.request(&self.fence).map_err(failure)?;
        Ok((services, self.requests.fetch_add(1, Ordering::Relaxed)))
    }
}
