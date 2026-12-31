//! Store users (H §7.8): a local opener, native cache or guest worker
//! holds a shared lock outside the replaceable Store directory until
//! the last close. Maintenance tries the same lock exclusively, once.
//! For mixed builds every opener also holds
//! `store/<name>/open/<pid>`: the process that opens it (a PostgreSQL
//! Store's too), or, for a Store behind a worker, the host process that
//! sends it calls. A lease is taken under the Store's lock (#536 §8) after
//! the Store's record shows no operation holding it (`op`), so a lease and
//! a move or remove never overlap. `store move`, `store remove` and
//! `store disconnect` read leases under the Store's lock and refuse `InUse` while
//! one is held. A lease names its process by id, kernel start time and
//! boot, so a reused id does not keep it alive; a lease whose process is
//! not alive on this host is stale: a move, remove or disconnect, and
//! a process taking its own lease on the Store ([`claim`]), removes it under
//! the Store's lock and logs the removal (O35), so a process that ended
//! without closing its Stores leaves nothing once the Store is used again;
//! reads (`store.get`, `store.list`, the doctors) ignore it and
//! change nothing.
use crate::admin::record::store::StoreRecord;
use crate::Result;
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::record::process::{alive_as, me};
use layerfs_home::reply::outcome::{failed, in_use, refused};
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The guard lives in the registry through the final PID file unlink.
/// An exclusive operation must never admit a reader via the same PID.
struct Holder {
    _users: Option<EntityLock>,
    shared: bool,
    claimed: usize,
}

static HELD: Mutex<BTreeMap<Arc<Path>, Holder>> = Mutex::new(BTreeMap::new());
const HOST_WORKER: &str = "host-worker";

/// One use of a Store's lease; the last drop in this process removes it.
pub struct Lease {
    path: Option<Arc<Path>>,
    /// Whether this use came through [`claim`] (or shares one that did).
    claimed: bool,
}

impl Lease {
    /// One more use of this process's same lease, which this one keeps held
    /// meanwhile: nothing is read or written.
    pub fn share(&self) -> Lease {
        if self.claimed {
            if let Some(path) = self.path.as_ref() {
                let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(holder) = held.get_mut(path) {
                    holder.claimed += 1;
                }
            }
        }
        Lease {
            path: self.path.clone(),
            claimed: self.claimed,
        }
    }

    /// Releases this use and reports failure to remove the last lease file.
    /// A file that is already absent is settled.
    pub fn release(mut self) -> Result<()> {
        self.release_file().map(|_| ())
    }

    /// Report whether this was the final user under the same lock as unlink.
    pub(super) fn release_file(&mut self) -> Result<bool> {
        let Some(path) = self.path.take() else {
            return Ok(true);
        };
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if self.claimed {
            if let Some(holder) = held.get_mut(&path) {
                holder.claimed = holder.claimed.saturating_sub(1);
            }
        }
        // The registry and this closing lease each own a reference. Sharing
        // requires another live lease. Drop our reference under HELD so two
        // concurrent releases cannot both leave the unlink to the other.
        if Arc::strong_count(&path) > 2 {
            drop(path);
            return Ok(false);
        }
        let _last = held.remove(&path);
        remove_file(&path)?;
        Ok(true)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.release_file();
    }
}

/// Claims a lease under the Store lock. A live exclusive operation or
/// worker-close fence refuses admission. Dead operations are left for
/// explicit maintenance. Only stale PID leases are removed here.
pub fn hold(home: &Path, store: &str) -> Result<Lease> {
    claim(home, store).map(|(lease, _)| lease)
}

/// [`hold`], answering the Store's record as read under the Store's lock.
pub fn claim(home: &Path, store: &str) -> Result<(Lease, StoreRecord)> {
    let none = || refused("NoSuchStore", format!("no Store named {store}"));
    if !paths::store_record(home, store).is_file() {
        return Err(none());
    }
    let _store = crate::admin::record::store::lock(home, store)?;
    let record = StoreRecord::read(home, store)?.ok_or_else(none)?;
    record.unblocked()?;
    record.admit_machine(home)?;
    let mut lease = claim_unblocked_locked(home, store)?;
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(holder) = lease.path.as_ref().and_then(|path| held.get_mut(path)) {
        holder.claimed += 1;
        lease.claimed = true;
    }
    drop(held);
    Ok((lease, record))
}

/// One more use of this process's lease of Store `store` under `root` when
/// a holder of it took it through [`claim`] (a call's checked admission,
/// never an exclusive operation's lease): counted under the lock that
/// counts its uses, so its last holder cannot release it in between, and
/// with nothing read or written. `None` when this process holds no such
/// lease.
pub fn share_claimed(root: &Path, store: &str) -> Option<Lease> {
    let path = paths::lease_dir(root, store).join(std::process::id().to_string());
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let (existing, holder) = held.get_key_value(path.as_path())?;
    if !holder.shared || holder.claimed == 0 {
        return None;
    }
    let existing = existing.clone();
    held.get_mut(&existing)?.claimed += 1;
    Some(Lease {
        path: Some(existing),
        claimed: true,
    })
}

/// Claims a lease after the caller checked the record under the Store lock.
pub(crate) fn claim_unblocked_locked(home: &Path, store: &str) -> Result<Lease> {
    // the leases of processes that ended go now; the live holders' stay
    holders(home, store)?;
    hold_locked(home, store)
}

/// Shared lifetime of an opener already admitted under the Store lock.
pub fn hold_locked(root: &Path, store: &str) -> Result<Lease> {
    hold_role_locked(root, store, Role::Reader)
}

/// The caller has closed its cache and checked legacy leases under lock.
#[doc(hidden)]
pub fn hold_exclusive_locked(root: &Path, store: &str) -> Result<Lease> {
    hold_role_locked(root, store, Role::Exclusive)
}

/// For coordinators whose actual file steps acquire the exclusive lock
/// on the machine touching the file, or a worker already holding it.
pub(crate) fn hold_step_locked(root: &Path, store: &str) -> Result<Lease> {
    hold_role_locked(root, store, Role::Step)
}

/// A worker has no host record lock. Keep protection through the last
/// cached use, including after the caller disappears.
pub use hold_locked as hold_worker;

/// Pin an existing Store for a diagnostic without claiming a PID lease.
pub fn probe(root: &Path, store: &str) -> Result<EntityLock> {
    users_lock(root, store, false)
}

/// After checking legacy leases under the Store lock, keep the kernel
/// guard until the Store directory or login record has been removed.
pub(crate) fn exclude_locked(root: &Path, store: &str) -> Result<EntityLock> {
    users_lock(root, store, true)
}

/// One gate for conversion and live SQLite file steps. Only a raw piece
/// read can reuse the snapshot's PID check. It still takes the users lock.
pub(crate) enum Access {
    Upgrade([u8; 32]),
    File,
    Piece,
}

pub(crate) fn exclusive(root: &Path, store: &str, access: Access) -> Result<EntityLock> {
    let guard = users_lock(root, store, true)?;
    let live = match access {
        Access::Piece => return Ok(guard),
        Access::File => read_holders(root, store)?.0,
        Access::Upgrade(receipt) => {
            // A lost reply needs proof that the request reached admission,
            // even when a legacy holder ultimately refuses conversion.
            guard.remember(&receipt)?;
            let mut live = holders(root, store)?;
            if held_here(root, store) {
                live.push(std::process::id());
            }
            live
        }
    };
    if !live.is_empty() {
        return Err(in_use(format!(
            "Store {store} is open on that machine in process(es) {live:?}"
        )));
    }
    Ok(guard)
}

fn users_lock(root: &Path, store: &str, exclusive: bool) -> Result<EntityLock> {
    layerfs_home::names::StoreName::parse(store)?;
    let dir = root.join("store");
    if !exclusive {
        disk::private_dir(&dir)?;
    }
    let path = dir.join(format!(".{store}.users.lock"));
    entity::try_current(&path, exclusive)?
        .ok_or_else(|| in_use(format!("Store {store} is in use on this machine")))
}

/// Acquires a native worker cache lease while holding the Store record lock.
pub(crate) fn hold_host_locked(root: &Path, store: &str) -> Result<Lease> {
    hold_role_locked(root, store, Role::HostWorker)
}

enum Role {
    Reader,
    HostWorker,
    Exclusive,
    Step,
}

fn hold_role_locked(root: &Path, store: &str, role: Role) -> Result<Lease> {
    let dir = paths::lease_dir(root, store);
    let path = dir.join(std::process::id().to_string());
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let shared = matches!(role, Role::Reader | Role::HostWorker);
    if let Some((existing, holder)) = held.get_key_value(path.as_path()) {
        if !shared || !holder.shared {
            return Err(in_use(format!("Store {store} is in use here")));
        }
        return Ok(Lease {
            path: Some(existing.clone()),
            claimed: false,
        });
    }
    let users = match role {
        Role::Step => None,
        _ => Some(users_lock(root, store, !shared)?),
    };
    disk::private_dir(&dir)?;
    let mut text = disk::now_ms().to_string();
    if let Some((start, boot)) = me() {
        text.push_str(&format!(" {start} {boot:032x}"));
    }
    if matches!(role, Role::HostWorker) {
        text.push(' ');
        text.push_str(HOST_WORKER);
    }
    text.push('\n');
    if let Err(error) = std::fs::write(&path, text) {
        // A partial write must not leave a lease for a failed admission.
        let _ = std::fs::remove_file(&path);
        return Err(failed(error));
    }
    let path: Arc<Path> = path.into();
    held.insert(
        path.clone(),
        Holder {
            _users: users,
            shared,
            claimed: 0,
        },
    );
    Ok(Lease {
        path: Some(path),
        claimed: false,
    })
}

/// Whether this process holds Store `store`'s lease under `root` now.
pub fn held_here(root: &Path, store: &str) -> bool {
    let path = paths::lease_dir(root, store).join(std::process::id().to_string());
    HELD.lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(path.as_path())
}

/// A process identity that can be matched to a lease without PID reuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pid: u32,
    start: u64,
    boot: u128,
}

impl Owner {
    /// Reads the three identity fields of an authenticated process.
    pub fn decode(value: &SdkValue) -> Option<Self> {
        Some(Self {
            pid: u32::try_from(value.get_int("pid")?).ok()?,
            start: value.get_text("pid_start")?.parse().ok()?,
            boot: u128::from_str_radix(value.get_text("pid_boot")?, 16).ok()?,
        })
    }

    /// Identity stored with a maintenance intent.
    pub fn to_value(&self) -> SdkValue {
        SdkValue::map([
            ("pid", SdkValue::Int(i64::from(self.pid))),
            ("pid_start", SdkValue::text(self.start.to_string())),
            ("pid_boot", SdkValue::text(format!("{:032x}", self.boot))),
        ])
    }

    /// The process number shown in holder refusals.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether this is the current process with its exact identity.
    pub fn mine(&self) -> bool {
        self.pid == std::process::id() && me() == Some((self.start, self.boot))
    }

    // A fence names one PID. Other holders are checked separately for
    // admission, never to establish whether this worker has released.
    fn live_lease(&self, home: &Path, store: &str) -> Result<Option<LeaseFile>> {
        let path = paths::lease_dir(home, store).join(self.pid.to_string());
        Ok(read_lease(path, self.pid)?.filter(|lease| lease.alive))
    }

    /// Read-only observation of this exact live lease. A caller making an
    /// admission decision must already hold the Store lock.
    pub fn holds(&self, home: &Path, store: &str) -> Result<bool> {
        Ok(self
            .live_lease(home, store)?
            .and_then(|lease| lease.owner)
            .as_ref()
            == Some(self))
    }

    /// Whether the exact previous owner released its lease or is proved dead.
    /// A live PID with an incomplete identity still blocks settlement.
    pub fn released(&self, home: &Path, store: &str) -> Result<bool> {
        Ok(self
            .live_lease(home, store)?
            .is_none_or(|lease| lease.owner.is_some_and(|owner| owner != *self)))
    }
}

struct LeaseFile {
    pid: u32,
    path: PathBuf,
    alive: bool,
    owner: Option<Owner>,
    host_worker: bool,
}

impl LeaseFile {
    fn live_except(&self, except: Option<&Owner>) -> bool {
        self.alive && !except.is_some_and(|owner| self.owner.as_ref() == Some(owner))
    }
}

fn read_lease(path: PathBuf, pid: u32) -> Result<Option<LeaseFile>> {
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        // its holder dropped it meanwhile
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(e)),
    };
    let mut fields = text.split_ascii_whitespace().skip(1);
    let start = fields.next().and_then(|s| s.parse().ok());
    let boot = fields.next().and_then(|b| u128::from_str_radix(b, 16).ok());
    let owner = start
        .zip(boot)
        .map(|(start, boot)| Owner { pid, start, boot });
    Ok(Some(LeaseFile {
        pid,
        path,
        alive: alive_as(pid, start, boot),
        owner,
        host_worker: text.split_ascii_whitespace().next_back() == Some(HOST_WORKER),
    }))
}

/// Store `store`'s leases other than this process's. Read only.
fn leases(home: &Path, store: &str) -> Result<Vec<LeaseFile>> {
    let dir = paths::lease_dir(home, store);
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(failed(e)),
        Ok(entries) => entries,
    };
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if let Some(lease) = read_lease(entry.path(), pid)? {
            found.push(lease);
        }
    }
    found.sort_unstable_by_key(|lease| lease.pid);
    Ok(found)
}

/// Live host worker leases whose exact owner was not authenticated. Caller
/// holds the Store lock, so a freshly acquired host lease is visible here.
pub(crate) fn unmatched_host_workers(
    home: &Path,
    store: &str,
    verified: Option<&Owner>,
) -> Result<Vec<u32>> {
    Ok(leases(home, store)?
        .into_iter()
        .filter(|lease| lease.host_worker && lease.live_except(verified))
        .map(|lease| lease.pid)
        .collect())
}

/// Removes the lease file at `path`: `false` when it is gone already. A
/// holder drops its own lease without the Store's lock ([`Lease`]'s drop),
/// so a lease read here can be gone by the time its holder is found ended:
/// the holder dropped it and then ended, and nothing stale is left.
fn remove_file(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(failed(e)),
    }
}

/// The processes holding Store `store`, other than this one; stale leases
/// are removed and logged (O35). The caller holds the Store's lock.
pub fn holders(home: &Path, store: &str) -> Result<Vec<u32>> {
    holders_except(home, store, None)
}

/// Like `holders`, excluding only an exact authenticated worker lease.
pub fn holders_except(home: &Path, store: &str, except: Option<&Owner>) -> Result<Vec<u32>> {
    let mut live = Vec::new();
    for lease in leases(home, store)? {
        if lease.live_except(except) {
            live.push(lease.pid);
        }
        if lease.alive {
            continue;
        }
        if !remove_file(&lease.path)? {
            continue;
        }
        disk::log_line(
            home,
            "leases.jsonl",
            &SdkValue::map([
                ("at", SdkValue::Int(disk::now_ms())),
                ("store", SdkValue::text(store)),
                (
                    "removed_stale_lease_of",
                    SdkValue::Int(i64::from(lease.pid)),
                ),
            ]),
        )?;
    }
    Ok(live)
}

/// Read only (the doctors, `store.get`, `store.list`): the live and the
/// stale holders of Store `store` other than this process; nothing is
/// removed and no lock is taken.
pub fn read_holders(home: &Path, store: &str) -> Result<(Vec<u32>, Vec<u32>)> {
    let (mut live, mut stale) = (Vec::new(), Vec::new());
    for lease in leases(home, store)? {
        if lease.alive {
            live.push(lease.pid)
        } else {
            stale.push(lease.pid)
        }
    }
    Ok((live, stale))
}
