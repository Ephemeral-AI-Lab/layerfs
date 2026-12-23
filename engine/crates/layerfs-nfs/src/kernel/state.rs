//! The synthetic kernel's state: the export's bounds, the table of what it
//! holds for a stateless client, and the [`Kernel`] that owns both.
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
    collections::{HashMap, HashSet, VecDeque},
    hash::{BuildHasher, RandomState},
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
/// Bounded clean-directory set size for AppleDouble view-lookup bypass.
const CLEAN_DIRS_HELD: usize = 16_384;

/// Progress of a contiguous from-0 directory listing on one open handle, used
/// to confirm an enumerated directory contains no Workspace `._*` entries.
#[derive(Clone, Copy)]
pub(crate) struct CleanScan {
    pub serial: u64,
    pub epoch: u64,
    pub expected_offset: u64,
}

/// Fixed 64 KiB overflow bitset for directories whose resumable cookies were
/// pruned past the exact set's limit.
const PRUNED_FILTER_WORDS: usize = 8192;
const PRUNED_FILTER_MASK: u64 = (PRUNED_FILTER_WORDS * 64 - 1) as u64;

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
    /// Issued in a multi-page or continuation listing, or presented as a
    /// continuation cookie: pruning it records the directory in
    /// [`Table::pruned_resumable`] so later removals still keep it resumable.
    pub resumable: bool,
}
/// Directories that have had at least one resumable cookie pruned from
/// [`Table::cookies`], with zero false negatives.
#[derive(Default)]
pub(crate) struct PrunedResumable {
    exact: HashSet<u64>,
    overflow: Option<Box<[u64]>>,
}
impl PrunedResumable {
    pub(crate) fn note(&mut self, serial: u64, key: &RandomState, limit: usize) {
        if self.exact.contains(&serial) {
            return;
        }
        if self.exact.len() < limit {
            self.exact.insert(serial);
            return;
        }
        let bits = self
            .overflow
            .get_or_insert_with(|| vec![0u64; PRUNED_FILTER_WORDS].into_boxed_slice());
        for index in filter_indices(key, serial) {
            bits[index >> 6] |= 1u64 << (index & 63);
        }
    }
    pub(crate) fn forget(&mut self, serial: u64) {
        self.exact.remove(&serial);
    }
    pub(crate) fn may_contain(&self, serial: u64, key: &RandomState) -> bool {
        if self.exact.contains(&serial) {
            return true;
        }
        let Some(bits) = self.overflow.as_deref() else {
            return false;
        };
        filter_indices(key, serial)
            .into_iter()
            .all(|index| (bits[index >> 6] & (1u64 << (index & 63))) != 0)
    }
}
fn filter_indices(key: &RandomState, serial: u64) -> [usize; 4] {
    let first = key.hash_one((serial, 0u8));
    let second = key.hash_one((serial, 1u8));
    [
        (first & PRUNED_FILTER_MASK) as usize,
        ((first >> 32) & PRUNED_FILTER_MASK) as usize,
        (second & PRUNED_FILTER_MASK) as usize,
        ((second >> 32) & PRUNED_FILTER_MASK) as usize,
    ]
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
    pub tick: u64,
    pub writable: bool,
    pub users: Arc<AtomicUsize>,
}

#[derive(Default)]
pub(crate) struct Table {
    /// Serials holding the export's one lookup reference (the root's is implicit).
    pub lookups: HashSet<u64>,
    /// Held serial -> in-flight LOOKUPs expecting to reuse its reference.
    /// Collection skips these so `collect_excess` cannot drop the reference
    /// between reading `table` and `entry_taken_with`.
    pub lookup_claims: HashMap<u64, usize>,
    /// Shared invalidation marker for each in-flight leaf reacquisition.
    pub leaf_recoveries: HashMap<u64, Arc<std::sync::atomic::AtomicBool>>,
    /// Directory serial -> the parent it was last seen under.
    pub parents: HashMap<u64, u64>,
    /// File serial -> its implicit descriptor.
    pub files: HashMap<u64, Held>,
    /// Descriptor ID -> serial for closes removed from the cache but still owed.
    pub retiring_files: HashMap<u64, u64>,
    /// Directory descriptor -> (directory serial, last use).
    pub directories: HashMap<u64, (u64, u64)>,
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
    pub cookie_key: RandomState,
    /// Entries [`Table::cookies`] kept after its last pruning.
    pub cookies_pruned: usize,
    /// Prunings of [`Table::cookies`] so far.
    pub cookie_prunings: u64,
    /// Names marked removed since the last pruning. At most the export's
    /// `cookies_held` are, so what one pruning keeps for them is bounded.
    pub cookies_removed: usize,
    /// Directory serial -> in-flight READDIR/READDIRPLUS claims. Survives
    /// `close_directories` while a call is still publishing cookies.
    pub active_listings: HashMap<u64, usize>,
    /// Directories whose resumable cookies have been pruned from `cookies`.
    pub pruned_resumable: PrunedResumable,
    /// (directory serial, cookie) pairs that a listing of the whole
    /// directory found no name for: refused again without a listing, until
    /// a reply gives a name that cookie, a name is made in the directory or
    /// an install clears it. At most [`REFUSED_HELD`].
    pub cookies_refused: HashSet<(u64, u64)>,
    /// Silly-renamed inodes: (directory, client name) -> serial. Their
    /// descriptors are never evicted; their source name is gone.
    pub silly: HashMap<Named, u64>,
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
    /// Directories known to hold no Workspace `._*` entry during this mount
    /// (created via MKDIR or enumerated from offset 0 to EOF without `._*`),
    /// bounded by [`CLEAN_DIRS_HELD`]; invalidated on real `._*` writes and
    /// cleared on `installed()`.
    pub clean_apple_double_dirs: HashSet<u64>,
    pub clean_apple_double_order: VecDeque<u64>,
    pub clean_dirs_epoch: u64,
    pub clean_scans: HashMap<u64, CleanScan>,
    pub tick: u64,
}
impl Table {
    pub fn tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }
    /// Serials kept alive by a silly name.
    pub fn pinned(&self, serial: u64) -> bool {
        self.silly.values().any(|held| *held == serial)
    }
    /// Files which cannot be retired by cache eviction or a Commit drain.
    pub fn pinned_files(&self) -> impl Iterator<Item = u64> + '_ {
        self.silly
            .values()
            .copied()
            .chain(self.pending_silly.keys().copied())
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
    /// Whether a client may hold (or be about to receive) a resumable cookie
    /// of directory `serial` that is not currently in `cookies`.
    pub(crate) fn may_have_untracked_cookie(&self, serial: u64) -> bool {
        self.active_listings.contains_key(&serial)
            || self.pruned_resumable.may_contain(serial, &self.cookie_key)
    }
    pub(crate) fn mark_clean_dir(&mut self, serial: u64) {
        if self.clean_apple_double_dirs.contains(&serial) {
            return;
        }
        while self.clean_apple_double_dirs.len() >= CLEAN_DIRS_HELD {
            let Some(oldest) = self.clean_apple_double_order.pop_front() else {
                self.clean_apple_double_dirs.clear();
                break;
            };
            self.clean_apple_double_dirs.remove(&oldest);
        }
        if self.clean_apple_double_order.len() >= CLEAN_DIRS_HELD * 2 {
            let dirs = &self.clean_apple_double_dirs;
            self.clean_apple_double_order.retain(|id| dirs.contains(id));
        }
        if self.clean_apple_double_dirs.insert(serial) {
            self.clean_apple_double_order.push_back(serial);
        }
    }
    pub(crate) fn dirty_clean_dir(&mut self, serial: u64) {
        self.clean_apple_double_dirs.remove(&serial);
    }
    pub(crate) fn clear_clean_dirs(&mut self) {
        self.clean_apple_double_dirs.clear();
        self.clean_apple_double_order.clear();
        self.clean_scans.clear();
        self.clean_dirs_epoch = self.clean_dirs_epoch.wrapping_add(1);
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
    pub(crate) fn clear_clean_apple_double_dirs(&self) {
        self.table().clear_clean_dirs();
    }
    pub(crate) fn clean_dirs_epoch(&self) -> u64 {
        self.table().clean_dirs_epoch
    }
    pub(crate) fn match_clean_scan(&self, serial: u64, handle: u64, offset: u64) -> Option<u64> {
        let table = self.table();
        table
            .clean_scans
            .get(&handle)
            .filter(|scan| {
                scan.serial == serial
                    && scan.expected_offset == offset
                    && scan.epoch == table.clean_dirs_epoch
            })
            .map(|scan| scan.epoch)
    }
    pub(crate) fn finish_clean_scan_end(&self, serial: u64, handle: u64, epoch: Option<u64>) {
        if !self.refuses_apple_double() {
            return;
        }
        let mut table = self.table();
        table.clean_scans.remove(&handle);
        if epoch == Some(table.clean_dirs_epoch) {
            table.mark_clean_dir(serial);
        }
    }
    pub(crate) fn record_clean_scan_batch(
        &self,
        serial: u64,
        handle: u64,
        epoch: Option<u64>,
        saw_apple_double: bool,
        at_end: bool,
        next_offset: u64,
    ) {
        if !self.refuses_apple_double() && !saw_apple_double {
            return;
        }
        let mut table = self.table();
        if saw_apple_double {
            table.dirty_clean_dir(serial);
            table.clean_scans.remove(&handle);
            return;
        }
        let Some(epoch) = epoch.filter(|epoch| *epoch == table.clean_dirs_epoch) else {
            table.clean_scans.remove(&handle);
            return;
        };
        if at_end {
            table.clean_scans.remove(&handle);
            table.mark_clean_dir(serial);
        } else {
            table.clean_scans.insert(
                handle,
                CleanScan {
                    serial,
                    epoch,
                    expected_offset: next_offset,
                },
            );
        }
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
