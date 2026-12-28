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
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::{failed, refused, with_fix, Outcome};
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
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

impl Route {
    fn check(self, opened: &Opened) -> Result<(), SdkRefusal> {
        if self == opened.owner {
            Ok(())
        } else {
            Err(refused(
                "InUse",
                "the Store service belongs to another route",
            ))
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

    pub(crate) fn finish(&self, result: Result<T, SdkRefusal>) -> Result<T, SdkRefusal> {
        *self
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(result.clone());
        self.done.notify_all();
        result
    }

    pub(crate) fn wait(&self) -> Result<T, SdkRefusal> {
        let result = self
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner());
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
            publish(Err(refused("Failed", "Store cache transition panicked")));
            std::panic::resume_unwind(panic)
        }
    }
}

/// Opens the Store at `store` for this process, or refuses.
fn open(store: &Path, args: &OpenArgs, owner: Route) -> Result<Opened, SdkRefusal> {
    let identity = crate::admin::record::identity::identity(args)?;
    let private = overlay_directory(args)?;
    let template = private.directory.join("overlay.sqlite");
    let opened = match identity.kind {
        crate::admin::record::identity::Kind::Sqlite => {
            StoreService::open_direct(store, &identity.binding, identity.cursor_key, &template)
                .map_err(|refusal| match refusal {
                    OpenRefusal::Unsupported(reason) => refused("Unsupported", reason.0),
                    OpenRefusal::Missing(reason) => refused("NoStore", reason),
                    OpenRefusal::Busy(reason) => refused("Busy", reason),
                    OpenRefusal::Outdated(status) => {
                        refused(crate::admin::status::state::OLD_STORE, status)
                    }
                    OpenRefusal::Failed(reason) => refused("Failed", reason),
                })
        }
        crate::admin::record::identity::Kind::Postgresql { .. } => {
            crate::backend::postgresql::open::open_postgres(
                args.postgresql.as_ref(),
                &identity,
                &template,
            )
        }
    };
    // an older-format Store names the call that clears it, if any (`state::outdated_fix`)
    let opened = opened.map_err(|refusal| with_upgrade_fix(args, &identity, refusal));
    match opened {
        Ok(service) => Ok(Opened {
            owner,
            service: Arc::new(service),
            clients: 0,
            private,
        }),
        Err(refusal) => {
            let _ = std::fs::remove_dir_all(&private.directory);
            Err(refusal)
        }
    }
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
    let home = match &args.home {
        Some(home) => Some(home.clone()),
        None => layerfs_home::disk::root::home(None).ok(),
    };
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

fn with_upgrade_fix(
    args: &OpenArgs,
    identity: &crate::admin::record::identity::Identity,
    refusal: SdkRefusal,
) -> SdkRefusal {
    match (&args.store, refusal.code.as_str()) {
        (Some(store), crate::admin::status::state::OLD_STORE) => {
            let postgresql = matches!(
                identity.kind,
                crate::admin::record::identity::Kind::Postgresql { .. }
            );
            match crate::admin::status::state::outdated_fix(store, postgresql, &refusal.message) {
                Some(fix) => with_fix(refusal, fix),
                None => refusal,
            }
        }
        _ => refusal,
    }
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
    let identity = crate::admin::record::identity::identity(args)?;
    crate::backend::postgresql::open::open_read_only(args.postgresql.as_ref(), &identity, next)
        .map_err(|refusal| with_upgrade_fix(args, &identity, refusal))
}

/// A writable PostgreSQL service over new sessions, held by a host worker
/// between CLI writes (#819 P-B, [`crate::backend::postgresql::pool`]), with its own
/// private overlay directory, which the caller removes after closing it.
pub(crate) fn open_postgres_write(args: &OpenArgs) -> Result<(StoreService, Private), SdkRefusal> {
    let identity = crate::admin::record::identity::identity(args)?;
    let private = overlay_directory(args)?;
    let template = private.directory.join("overlay.sqlite");
    let opened = crate::backend::postgresql::open::open_postgres_held(
        args.postgresql.as_ref(),
        &identity,
        &template,
    )
    .map_err(|refusal| with_upgrade_fix(args, &identity, refusal));
    match opened {
        Ok(service) => Ok((service, private)),
        Err(refusal) => {
            let _ = std::fs::remove_dir_all(&private.directory);
            Err(refusal)
        }
    }
}

/// One more client of the Store a call names, opening it first.
pub(crate) fn acquire(args: &OpenArgs, owner: Route) -> Result<(), SdkRefusal> {
    let store = args.store_path()?;
    let pending = loop {
        let mut stores = lock(&STORES)?;
        match stores.get_mut(&store) {
            Some(Slot::Ready(opened)) => {
                owner.check(opened)?;
                opened.clients += 1;
                return Ok(());
            }
            Some(Slot::Opening(pending) | Slot::Closing(pending)) => {
                let pending = pending.clone();
                drop(stores);
                pending.wait()?;
            }
            None => {
                let pending = Arc::new(Completion::new());
                stores.insert(store.clone(), Slot::Opening(pending.clone()));
                break pending;
            }
        }
    };
    transition(
        || open(&store, args, owner),
        |result| {
            let mut stores = lock(&STORES)?;
            pending.finish(match result {
                Ok(mut opened) => {
                    opened.clients = 1;
                    *stores.get_mut(&store).expect("open reserved") = Slot::Ready(opened);
                    Ok(())
                }
                Err(refusal) => {
                    stores.remove(&store);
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
pub(crate) fn release(args: &OpenArgs, owner: Route) -> Result<(), SdkRefusal> {
    let store = args.store_path()?;
    let pending = Arc::new(Completion::new());
    let opened = {
        let mut stores = lock(&STORES)?;
        let Some(Slot::Ready(opened)) = stores.get_mut(&store) else {
            return Err(refused("InvalidInput", "this process holds no such Store"));
        };
        owner.check(opened)?;
        opened.clients -= 1;
        if opened.clients > 0 {
            return Ok(());
        }
        let Some(Slot::Ready(opened)) =
            stores.insert(store.clone(), Slot::Closing(pending.clone()))
        else {
            unreachable!("ready while locked");
        };
        opened
    };
    transition(
        || close_service(opened),
        |result| {
            lock(&STORES)?.remove(&store);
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
        Err(_) => Err(refused(
            "InUse",
            "a host call still holds the Store service",
        )),
    };
    let removed = std::fs::remove_dir_all(&opened.private.directory).map_err(failed);
    closed.and(removed)
}

/// The open service of the Store a call names.
pub(crate) fn service(args: &OpenArgs, owner: Route) -> Result<Arc<StoreService>, SdkRefusal> {
    let store = args.store_path()?;
    let stores = lock(&STORES)?;
    let Some(Slot::Ready(opened)) = stores.get(&store) else {
        return Err(refused(
            "InvalidInput",
            "the client has not opened its Store",
        ));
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
    acquire(args, Route::Direct)?;
    transition(
        || service(args, Route::Direct).and_then(|service| work(&service)),
        |result| {
            let released = release(args, Route::Direct);
            let value = result?;
            released?;
            Ok(value)
        },
    )
}

/// Runs one Store call in this process on the Store `open` names, with
/// the call's own arguments `args` (any routing key in them is dropped).
pub fn call(method: &str, open: &OpenArgs, args: SdkValue) -> Outcome {
    call_owned(method, open, args, Route::Direct)
}

/// [`call`] for one read (`commit.get`, `branch.list`) on the Store `open`
/// names, whether or not this process holds it, all of it under this
/// read's own use of the Store's lease ([`lease_of`]): on the Store's service
/// when this process holds one (a PostgreSQL Store's too), else a sqlite
/// Store's opened for the read and closed after ([`with_service`]), a
/// PostgreSQL Store's on one new read session ([`postgres_read`]), as a
/// Sandbox's calls open no Store service on one (#65). A Workspace call
/// reads its own Store with it, which need not be the one its caller holds
/// (a Sandbox's second Store, #1666).
pub fn read(method: &str, open: &OpenArgs, args: SdkValue) -> Outcome {
    let _lease = lease_of(open)?;
    match service(open, Route::Direct) {
        Ok(service) => dispatch(&service, method, args),
        Err(_) if open.postgresql.is_some() => postgres_read(method, open, args),
        Err(_) => with_service(open, |service| dispatch(service, method, args)),
    }
}

/// This process's use of the lease of the Store `open` names, held for one
/// read on it, so the read never outlives it, whichever reader opened the
/// service it uses: one more use of a lease a call's checked admission took
/// here (the call's own Store, or another read's), counted with nothing read
/// or written ([`lease::share_claimed`]); else under a worker's own root one
/// held there ([`lease::hold_locked`]); else one taken through that
/// admission, the Store's record checked under its lock ([`lease::hold`]).
pub(crate) fn lease_of(open: &OpenArgs) -> Result<lease::Lease, SdkRefusal> {
    use layerfs_home::disk::layout::{detect, Layout};
    let (Some(home), Some(store)) = (open.home.as_deref(), open.store.as_deref()) else {
        let why = "a Store read names its home and Store";
        return Err(refused("InvalidInput", why));
    };
    if let Some(shared) = lease::share_claimed(home, store) {
        return Ok(shared);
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

/// [`call_owned`] with the write's content or changes pulled from `source`.
pub(crate) fn call_streamed(
    method: &str,
    open: &OpenArgs,
    args: SdkValue,
    owner: Route,
    source: &mut dyn layerfs_store_service::methods::Source,
) -> Outcome {
    let service = service(open, owner)?;
    dispatch_streamed(&service, method, args, source)
}

/// Runs write `method` once on `service`, its content or changes pulled
/// from `source` (a host worker's held PostgreSQL write session).
pub(crate) fn dispatch_streamed(
    service: &StoreService,
    method: &str,
    args: SdkValue,
    source: &mut dyn layerfs_store_service::methods::Source,
) -> Outcome {
    let call = SdkCall {
        method: method.to_owned(),
        args: routed_out(args),
    };
    layerfs_store_service::methods::call_streamed(service, &call, source)
}

fn routed_out(args: SdkValue) -> SdkValue {
    match args {
        SdkValue::Map(fields) => SdkValue::Map(
            fields
                .into_iter()
                .filter(|(name, _)| !ROUTING.contains(&name.as_str()))
                .collect(),
        ),
        other => other,
    }
}

pub(crate) fn dispatch(service: &StoreService, method: &str, args: SdkValue) -> Outcome {
    let call = SdkCall {
        method: method.to_owned(),
        args: routed_out(args),
    };
    layerfs_store_service::methods::call(service, &call)
}
