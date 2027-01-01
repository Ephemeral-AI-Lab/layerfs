//! Store calls in this process (#352 F-020): the only route for fs, branch
//! and project Store calls.
//!
//! One `StoreService` per Store path per process, opened by the first client
//! that names the path and closed when the last one releases it. It is a live
//! opener of the installed Store, as a daemon is: never sealed here. The
//! kernel guard runs before any file is opened; where it refuses (macOS, a
//! filesystem that does not carry SQLite locks), every Store call fails
//! `Unsupported` with its reason. There is no other route.
//!
//! The private overlays file-changing calls construct through live in a
//! private folder of this process, under a random name so a directory left
//! by a crashed process with the same pid, or by another copy of the addon in
//! this process, never blocks the open (#436): in its temporary directory
//! when that is on a local disk, else in the home's `tmp/`, so neither the
//! overlay template nor the merges that spill beside it take RAM (a `TMPDIR`
//! on tmpfs). The folder is chosen by that rule alone, never switched on an
//! error. They are removed with the service. Each live service holds an
//! exclusive `flock` on its folder; a process that ends without closing
//! leaves its folder unlocked, and the next process that makes one in the
//! same folder removes it. Each call runs once: a refused or failed call
//! returns its own error, nothing is sent again.
use crate::admin::open::args::{OpenArgs, ROUTING};
use crate::admin::open::lease;
use crate::admin::record::identity::{identity, Identity, Kind};
use crate::admin::status::state::{outdated_fix, OLD_STORE};
use crate::backend::postgresql::open as postgres;
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::{
    busy, failed, in_use, invalid_input, refused, unsupported, with_fix, Outcome,
};
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::methods;
use layerfs_store_service::{OpenRefusal, StoreService};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// The entry points allowed to borrow the service. A host call's outer
/// cache slot accounts for every host borrower until its reply is ready.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Route {
    Direct,
    Host,
}

/// The route that owns open Store slots in this process.
pub(crate) fn current_route() -> Route {
    if crate::admin::open::host::is_host_worker() {
        Route::Host
    } else {
        Route::Direct
    }
}

impl Route {
    fn check(self, opened: &Opened) -> Result<(), SdkRefusal> {
        if self == opened.owner {
            Ok(())
        } else {
            Err(in_use("the Store service belongs to another route"))
        }
    }
}

/// One opened Store and the clients that hold it.
struct Opened {
    owner: Route,
    service: Arc<StoreService>,
    clients: usize,
    /// This service's private overlay directory, locked while it lives.
    private: Private,
}

/// A Store occupies its slot from reservation through physical release.
pub(crate) enum Slot<T, C> {
    Opening(Arc<Completion<()>>),
    Ready(T),
    Closing(Arc<Completion<C>>),
}

type ServiceSlot = Slot<Opened, ()>;
static STORES: Mutex<BTreeMap<PathBuf, ServiceSlot>> = Mutex::new(BTreeMap::new());

/// Shares the result of one transition with callers already waiting for it.
pub(crate) struct Completion<T> {
    result: Mutex<Option<Result<T, SdkRefusal>>>,
    done: Condvar,
}

impl<T: Clone> Completion<T> {
    pub(crate) fn new() -> Self {
        Self {
            result: Mutex::new(None),
            done: Condvar::new(),
        }
    }

    fn result(&self) -> std::sync::MutexGuard<'_, Option<Result<T, SdkRefusal>>> {
        self.result
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
    pub(crate) fn finish(&self, result: Result<T, SdkRefusal>) -> Result<T, SdkRefusal> {
        *self.result() = Some(result.clone());
        self.done.notify_all();
        result
    }

    // Take a reference to this exact transition before releasing its locks.
    pub(super) fn wait_after(self: Arc<Self>, locks: impl Sized) -> Result<T, SdkRefusal> {
        drop(locks);
        let result = self.result();
        let result = self
            .done
            .wait_while(result, |result| result.is_none())
            .unwrap_or_else(|error| error.into_inner());
        result.as_ref().expect("transition finished").clone()
    }
}

/// Lets the owner repair its cache slot and wake waiters even when open or
/// close unwinds. The initiating caller still observes its original panic.
pub(crate) fn transition<T, R>(
    work: impl FnOnce() -> Result<T, SdkRefusal>,
    publish: impl FnOnce(Result<T, SdkRefusal>) -> R,
) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(result) => publish(result),
        Err(panic) => {
            publish(Err(failed("Store cache transition panicked")));
            std::panic::resume_unwind(panic)
        }
    }
}

/// Opens the Store at `store` for this process, or refuses.
fn open(store: &Path, args: &OpenArgs, owner: Route) -> Result<Opened, SdkRefusal> {
    let (service, private) = open_private(args, |identity, template| match identity.kind {
        Kind::Sqlite => {
            StoreService::open_direct(store, &identity.binding, identity.cursor_key, template)
                .map_err(|refusal| match refusal {
                    OpenRefusal::Unsupported(reason) => unsupported(reason.0),
                    OpenRefusal::Missing(reason) => refused("NoStore", reason),
                    OpenRefusal::Busy(reason) => busy(reason),
                    OpenRefusal::Outdated(status) => refused(OLD_STORE, status),
                    OpenRefusal::Failed(reason) => refused("Failed", reason),
                })
        }
        Kind::Postgresql { .. } => {
            postgres::open_postgres(args.postgresql.as_ref(), identity, template)
        }
    })?;
    Ok(Opened {
        owner,
        service: Arc::new(service),
        clients: 1,
        private,
    })
}

fn open_private(
    args: &OpenArgs,
    open: impl FnOnce(&Identity, &Path) -> Result<StoreService, SdkRefusal>,
) -> Result<(StoreService, Private), SdkRefusal> {
    let identity = identity(args)?;
    let private = overlay_directory(args)?;
    let service = open(&identity, &private.directory.join("overlay.sqlite"))
        .map_err(|refusal| with_upgrade_fix(args, &identity, refusal))
        .inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&private.directory);
        })?;
    Ok((service, private))
}

/// A new private overlay directory under a random name (#436), readable
/// only by its owner: the folder of the service's overlay template, where
/// its merges also spill past their resident bound, in the parent
/// [`private_parent`] chooses. A parent or a folder that cannot be made
/// refuses the open `Failed`, naming it: nothing else is tried. A host that
/// runs a Store service (the SDK's, the host worker's) calls it once and
/// keeps the [`Private`] for the service's life.
pub fn overlay_directory(args: &OpenArgs) -> Result<Private, SdkRefusal> {
    let (parent, home_tmp) = private_parent(args);
    let cannot = |error: std::io::Error| {
        failed(format!(
            "the Store's private folder in {} cannot be made: {error}",
            parent.display()
        ))
    };
    if home_tmp {
        if let Err(error) = private_folder(&parent) {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(cannot(error));
            }
        }
    }
    private_in(&parent).map_err(cannot)
}

/// Where a Store service's private folder goes, by rule alone, and whether
/// it is the home's `tmp/` (made 0700 if missing): this process's temporary
/// directory when that is on a local disk filesystem
/// ([`layerfs_persistence::local_filesystem`], the check SQLite Stores
/// pass); else the home's `tmp/` when the home is one of this build's (its
/// `layerfs.json`) or a worker's own root, so a `TMPDIR` on tmpfs (`/tmp` on
/// several Linux distributions) or a container's overlay is not used; else
/// the temporary directory, as when no home is named or found, or the
/// home's layout cannot be read (no usable home: the folder is never refused
/// for want of one). A parent that is not on a local disk still takes the
/// folder: the Store opens, and its merges past their resident bound are
/// refused naming why (`MergeScratch::local`), never spilled to RAM or
/// anywhere else.
fn private_parent(args: &OpenArgs) -> (PathBuf, bool) {
    use layerfs_home::disk::layout::{detect, Layout};
    let temporary = std::env::temp_dir();
    if layerfs_persistence::local_filesystem(&temporary).is_ok() {
        return (temporary, false);
    }
    let home = args
        .home
        .clone()
        .or_else(|| layerfs_home::disk::root::home(None).ok());
    match home {
        Some(home) if matches!(detect(&home), Ok(Layout::Current(_) | Layout::WorkerRoot)) => {
            (layerfs_home::disk::paths::temporary_dir(&home), true)
        }
        _ => (temporary, false),
    }
}

/// The start of a private folder's name. Only builds that lock their folder
/// make it: an older build's `layerfs-store-<pid>-<random>` folder, never
/// locked though its process may live, never matches, and is left to the
/// system's cleanup of its temporary directory.
const PRIVATE: &str = "layerfs-store-v2-";

/// The start of a private folder's name until its lock is taken: a sweep
/// never opens it, so it never meets a `layerfs-store-v2-*` folder that is
/// not yet locked ([`fresh_private`]).
const PENDING: &str = ".layerfs-store-pending-";

/// A Store service's private folder, live while this value is: it holds an
/// exclusive `flock` on the folder, which the process's end releases however
/// it ends (a kill too), in any PID namespace. The service keeps it for its
/// life and puts its overlay template and its merges' spill files in
/// [`Private::directory`]; a host that runs a Store service of its own makes
/// one with [`overlay_directory`], or [`private_in`] for a parent it chose.
/// Dropping it unlocks the folder, which the next sweep in its parent then
/// removes.
pub struct Private {
    /// The folder, `<parent>/layerfs-store-v2-<pid>-<random>`.
    pub directory: PathBuf,
    held: std::fs::File,
}

impl Drop for Private {
    /// Releases the lock explicitly: a child another thread forks meanwhile
    /// shares the descriptor until its exec, and would keep a closed
    /// folder locked (F-053).
    fn drop(&mut self) {
        layerfs_home::lock::flock::unlock(&self.held);
    }
}

/// The private folder of a Store service whose host chose the parent (the
/// SDK's and the host worker's go through [`overlay_directory`]).
///
/// Makes a new private folder in `parent` and takes its lock, then removes
/// every other `layerfs-store-v2-*` folder of this user there whose lock it
/// can take: one a process left when it ended without closing its Store (a
/// kill), in whichever parent [`overlay_directory`] picked, `TMPDIR` too. A
/// live folder's lock is never taken, so it is never removed, in any PID
/// namespace; a folder of another user is never touched. No lock on `parent`
/// is taken (a shared `/tmp` is any user's to lock): a new folder is locked
/// under a name no sweep reads before it takes its `layerfs-store-v2-*`
/// name ([`fresh_private`]), so concurrent opens in one parent never sweep
/// each other's. The sweep runs only where it can trust the lock and the
/// path ([`sweepable`]); elsewhere the folder is made all the same.
pub fn private_in(parent: &Path) -> std::io::Result<Private> {
    let private = fresh_private(parent)?;
    sweep_private(parent, &private.directory);
    Ok(private)
}

/// A new locked folder in `parent`, in one attempt that fails only when the
/// system refuses a step. The folder is made as `.layerfs-store-pending-*`,
/// which no sweep opens, locked, then renamed within `parent` to its
/// `layerfs-store-v2-*` name: the rename keeps the folder and its lock, so a
/// sweep only ever meets it locked. A process that ends between the folder's
/// creation and its rename leaves an empty pending folder, which nothing
/// removes: a sweep cannot tell it from one another process is still
/// locking, and an empty 0700 folder costs nothing.
fn fresh_private(parent: &Path) -> std::io::Result<Private> {
    let name = format!(
        "{}-{}",
        std::process::id(),
        layerfs_protocol::sdk::hex(
            &layerfs_home::record::token::random()
                .map_err(|refusal| std::io::Error::other(refusal.message))?[..12]
        )
    );
    let pending = parent.join(format!("{PENDING}{name}"));
    let directory = parent.join(format!("{PRIVATE}{name}"));
    private_folder(&pending)?;
    let locked =
        open_directory(&pending).and_then(|held| {
            match layerfs_home::lock::flock::try_lock(&held, true)? {
                true => Ok(held),
                false => Err(std::io::Error::other(format!(
                    "{} is locked by another process",
                    pending.display()
                ))),
            }
        });
    let held = locked
        .and_then(|held| std::fs::rename(&pending, &directory).map(|()| held))
        .inspect_err(|_| {
            let _ = std::fs::remove_dir(&pending);
        })?;
    Ok(Private { directory, held })
}

/// Whether a sweep can trust `parent`. Its `flock`s must cover every process
/// that reaches it ([`layerfs_persistence::one_kernel`]: not NFS or SMB). And
/// no other user may rename its entries, since a folder is removed by its
/// path after its lock is taken: `parent` is this user's and writable by no
/// one else, or sticky (`/tmp`) and owned by root or this user, where only an
/// entry's owner (or the folder's) moves it. Mode bits only: extended ACLs on
/// `parent` are assumed absent.
fn sweepable(parent: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(folder) = std::fs::metadata(parent) else {
        return false;
    };
    let me = layerfs_home::lock::flock::euid();
    let mine = folder.uid() == me && folder.mode() & 0o022 == 0;
    let sticky = folder.mode() & 0o1000 != 0 && (folder.uid() == 0 || folder.uid() == me);
    (mine || sticky) && layerfs_persistence::one_kernel(parent)
}

/// Removes each `layerfs-store-v2-*` folder of this user in `parent`, other
/// than `own`, whose lock it can take, where [`sweepable`].
fn sweep_private(parent: &Path, own: &Path) {
    use std::os::unix::fs::MetadataExt;
    if !sweepable(parent) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let me = layerfs_home::lock::flock::euid();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own || !entry.file_name().to_string_lossy().starts_with(PRIVATE) {
            continue;
        }
        let Ok(left) = open_directory(&path) else {
            continue;
        };
        if left.metadata().map_or(true, |folder| folder.uid() != me) {
            continue;
        }
        if layerfs_home::lock::flock::try_lock(&left, true).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// A folder opened to hold its `flock`, never following a link.
fn open_directory(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_DIRECTORY | libc::O_NOFOLLOW,
    );
    options.open(path)
}

/// Makes `folder`, readable only by its owner; an existing one is an error.
fn private_folder(folder: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

fn with_upgrade_fix(args: &OpenArgs, identity: &Identity, refusal: SdkRefusal) -> SdkRefusal {
    if let (Some(store), OLD_STORE) = (&args.store, refusal.code.as_str()) {
        let postgresql = matches!(identity.kind, Kind::Postgresql { .. });
        if let Some(fix) = outdated_fix(store, postgresql, &refusal.message) {
            return with_fix(refusal, fix);
        }
    }
    refusal
}

/// Direct calls that use only published data, with no writer or Workspace.
pub(crate) fn is_one_shot_read(method: &str) -> bool {
    matches!(
        method,
        "file.read"
            | "file.stat"
            | "file.list"
            | "file.glob"
            | "file.grep"
            | "file.history"
            | "file.blame"
            | "commit.get"
            | "commit.list"
            | "commit.diff"
            | "branch.list"
            | "project.stats"
            | "store.stats"
    )
}

/// Checks the authoritative record's binding on the only session this read uses.
pub(crate) fn postgres_read(method: &str, args: &OpenArgs, fields: SdkValue) -> Outcome {
    let service = open_postgres_read(args, Some((method, &fields)))?;
    layerfs_home::log::trace::step("store_open");
    let outcome = dispatch(&service, method, fields);
    layerfs_home::log::trace::step("call");
    drop(service);
    layerfs_home::log::trace::step("store_close");
    outcome
}

/// A PostgreSQL read service over one new session, Full-checked against
/// the authoritative record's binding: one call's (P-A), or a host
/// worker's held session (#819 P-B, [`crate::backend::postgresql::pool`]).
/// `next` is the call it is opened for, a method with its arguments.
pub(crate) fn open_postgres_read(
    args: &OpenArgs,
    next: Option<(&str, &SdkValue)>,
) -> Result<StoreService, SdkRefusal> {
    let identity = identity(args)?;
    postgres::open_read_only(args.postgresql.as_ref(), &identity, next)
        .map_err(|refusal| with_upgrade_fix(args, &identity, refusal))
}

/// A writable PostgreSQL service over new sessions, held by a host worker
/// between CLI writes (#819 P-B, [`crate::backend::postgresql::pool`]), with its own
/// private overlay directory, which the caller removes after closing it.
pub(crate) fn open_postgres_write(args: &OpenArgs) -> Result<(StoreService, Private), SdkRefusal> {
    open_private(args, |identity, template| {
        postgres::open_postgres_held(args.postgresql.as_ref(), identity, template)
    })
}

/// One more client of the Store a call names, opening it first.
pub(super) fn acquire(store: &Path, args: &OpenArgs, owner: Route) -> Result<(), SdkRefusal> {
    let pending = loop {
        let mut stores = lock(&STORES)?;
        match stores.get_mut(store) {
            Some(Slot::Ready(opened)) => {
                owner.check(opened)?;
                opened.clients += 1;
                return Ok(());
            }
            Some(Slot::Opening(pending) | Slot::Closing(pending)) => {
                pending.clone().wait_after(stores)?;
            }
            None => {
                let pending = Arc::new(Completion::new());
                stores.insert(store.to_path_buf(), Slot::Opening(pending.clone()));
                break pending;
            }
        }
    };
    transition(
        || open(store, args, owner),
        |result| {
            let mut stores = lock(&STORES)?;
            pending.finish(match result {
                Ok(opened) => {
                    *stores.get_mut(store).expect("open reserved") = Slot::Ready(opened);
                    Ok(())
                }
                Err(refusal) => {
                    stores.remove(store);
                    Err(refusal)
                }
            })
        },
    )
}

/// One client less; the last one closes the Store and removes its overlay
/// directory. A call still running keeps the service alive until it
/// returns, and the service closes when it is dropped then: its idle
/// producer handle's kept ordinals are returned here, and only a handle
/// that running call gives back later is dropped without that release.
pub(super) fn release(store: &Path, owner: Route) -> Result<(), SdkRefusal> {
    let pending = Arc::new(Completion::new());
    let opened = {
        let mut stores = lock(&STORES)?;
        let Some(Slot::Ready(opened)) = stores.get_mut(store) else {
            return Err(invalid_input("this process holds no such Store"));
        };
        owner.check(opened)?;
        opened.clients -= 1;
        if opened.clients > 0 {
            return Ok(());
        }
        let Some(Slot::Ready(opened)) =
            stores.insert(store.to_path_buf(), Slot::Closing(pending.clone()))
        else {
            unreachable!("ready while locked");
        };
        opened
    };
    transition(
        || close_service(opened),
        |result| {
            lock(&STORES)?.remove(store);
            pending.finish(result)
        },
    )
}

fn close_service(opened: Opened) -> Result<(), SdkRefusal> {
    let closed = match Arc::try_unwrap(opened.service) {
        Ok(service) => service.close().map_err(failed),
        // A call still running holds the service; its idle producer handle
        // returns its kept ordinals now (#768). A handle that call hands
        // back after this is dropped with the service, unreleased.
        Err(service) if opened.owner == Route::Direct => {
            service.store.release_producer();
            Ok(())
        }
        Err(_) => Err(in_use("a host call still holds the Store service")),
    };
    let removed = std::fs::remove_dir_all(&opened.private.directory).map_err(failed);
    closed.and(removed)
}

/// The open service of the Store a call names.
pub(crate) fn service(args: &OpenArgs, owner: Route) -> Result<Arc<StoreService>, SdkRefusal> {
    service_at(&args.store_path()?, owner)
}

pub(super) fn service_at(store: &Path, owner: Route) -> Result<Arc<StoreService>, SdkRefusal> {
    let stores = lock(&STORES)?;
    let Some(Slot::Ready(opened)) = stores.get(store) else {
        return Err(invalid_input("the client has not opened its Store"));
    };
    owner.check(opened)?;
    Ok(opened.service.clone())
}

/// Runs `work` on the Store a call names, opened for it when this process
/// holds it not yet and closed after when no other client holds it (#506
/// Store-level calls: nothing stays open for a pull to find).
pub fn with_service<T>(
    args: &OpenArgs,
    work: impl FnOnce(&Arc<StoreService>) -> Result<T, SdkRefusal>,
) -> Result<T, SdkRefusal> {
    let path = args.store_path()?;
    let owner = current_route();
    acquire(&path, args, owner)?;
    transition(
        || service_at(&path, owner).and_then(|service| work(&service)),
        |result| {
            let released = release(&path, owner);
            let value = result?;
            released?;
            Ok(value)
        },
    )
}

/// Runs one Store call in this process on the Store `open` names, with
/// the call's own arguments `args` (any routing key in them is dropped).
pub fn call(method: &str, open: &OpenArgs, args: SdkValue) -> Outcome {
    call_owned(method, open, args, current_route())
}

/// One read (`commit.get`) of a Store no call here opened, under its own
/// lease ([`lease_of`]): a sqlite Store's as every call runs it
/// ([`cache::run`](super::cache::run)), a PostgreSQL Store's on one read
/// session, no service opened.
pub fn read(method: &str, open: &OpenArgs, args: SdkValue) -> Outcome {
    if open.postgresql.is_none() && super::host::is_host_worker() {
        let (Some(home), Some(store)) = (open.home.as_deref(), open.store.as_deref()) else {
            return Err(refused("InvalidInput", "a Store read names its Store"));
        };
        let project = open
            .project
            .as_deref()
            .or_else(|| args.get_text("project"))
            .unwrap_or_default()
            .to_owned();
        return super::host::run_host(home, store, &project, method, args);
    }
    let lease = lease_of(open)?;
    match open.postgresql {
        Some(_) => postgres_read(method, open, args),
        None => super::cache::run(method, open, args, Some(lease)),
    }
}

/// This process's use of the lease of the Store `open` names, for a read of
/// a Store no call here opened: inside the host worker, its `host-worker`
/// lease; under a worker's own root, whose records admit nothing, one held
/// there; else one taken through checked admission. An operation that holds
/// the Store alone refuses either.
pub(crate) fn lease_of(open: &OpenArgs) -> Result<lease::Lease, SdkRefusal> {
    use layerfs_home::disk::layout::{detect, Layout};
    let (Some(home), Some(store)) = (open.home.as_deref(), open.store.as_deref()) else {
        return Err(refused("InvalidInput", "a Store read names its Store"));
    };
    if super::host::is_host_worker() {
        return lease::hold_host(home, store);
    }
    match detect(home) {
        Ok(Layout::WorkerRoot) => lease::hold_locked(home, store),
        _ => lease::hold(home, store),
    }
}

pub(crate) fn call_owned(method: &str, open: &OpenArgs, args: SdkValue, owner: Route) -> Outcome {
    let service = service(open, owner)?;
    dispatch(&service, method, args)
}

/// Runs write `method` once on `service`, its content or changes pulled
/// from `source` (a host worker's held PostgreSQL write session).
pub(crate) fn dispatch_streamed(
    service: &StoreService,
    method: &str,
    args: SdkValue,
    source: &mut dyn layerfs_store_service::methods::Source,
) -> Outcome {
    methods::call_streamed(service, &routed_call(method, args), source)
}

fn routed_call(method: &str, mut args: SdkValue) -> SdkCall {
    if let SdkValue::Map(fields) = &mut args {
        fields.retain(|(name, _)| !ROUTING.contains(&name.as_str()));
    }
    SdkCall {
        method: method.to_owned(),
        args,
    }
}

pub(crate) fn dispatch(service: &StoreService, method: &str, args: SdkValue) -> Outcome {
    methods::call(service, &routed_call(method, args))
}
