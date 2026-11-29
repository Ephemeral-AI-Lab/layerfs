//! Named Sandboxes on the machine that runs them (#536 §6): a local daemon
//! process (native on macOS, namespaces on Linux, the docker machine's
//! worker container included, D-8) whose directory is `<prefix><name>`,
//! running on its project's Store and recorded in its folder
//! `<root>/sandbox/<name>/`. A Sandbox starts only when an agent asks for
//! one ([`create`], through `launch::local`); its records go when an agent
//! closes it ([`close`]), after a stopped runtime is deleted ([`reclaim`])
//! when it ended by itself. A record of the retired docker backend, or one
//! whose daemon's name this home does not give, is forgotten by `sandbox
//! remove`, which removes its records alone. Nothing is retried on the
//! caller's behalf.
use crate::lifecycle::registry::{SandboxState, SANDBOXES};
use crate::record::DaemonRecord;
use crate::route::daemon::refusal;
use crate::route::machine::{Deploy, Host, Started};
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup};
use layerfs_protocol::provision::manifest::StoreManifest;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{DaemonStore, KernelRoute};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Wait for the daemon's listener after Start.
pub const STARTUP: Duration = Duration::from_secs(30);
/// A failed create's report keeps its daemon's last log lines, up to this many bytes.
pub const LOG_LINES: u16 = 20;
pub const LOG_BYTES: usize = 2048;
/// How long an explicit close waits for the daemon's Workspace status before
/// it returns the exact admission refusal. The close's `op` intent must not
/// be held for the whole admission wait (#540).
const CLOSE_STATUS_WAIT: Duration = Duration::from_secs(2);

/// Workspaces one Sandbox holds at once; a mount into a full one is refused
/// `Capacity`.
pub const WORKSPACES: u32 = 16;

/// Control connections a Sandbox's daemon admits: [`crate::route::daemon::channel::pool::CONNECTIONS`]
/// for this process and the rest for others (#352 F-017).
pub const DAEMON_CONNECTIONS: u16 = 8;

/// A control connection parked in `receive()` this long is reclaimable when
/// admission is refused (#547 slice 4): long enough that an idle pool
/// connection is likely abandoned, short enough that recovery stays bounded.
pub const IDLE_TTL_MS: u32 = 60_000;

/// A decoded request still in flight this long is expired (#547 slice 5):
/// long enough that a 64 MiB Commit finishes normally, short enough that a
/// fence/Store/diagnostic wait cannot hold a pool slot forever.
pub const REQUEST_DEADLINE_MS: u32 = 300_000;

pub fn setup(
    private: [u8; 32],
    peer: [u8; 32],
    store: DaemonStore,
    route: KernelRoute,
) -> DaemonSetup {
    DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: private,
        control_peer: peer,
        route,
        overlay: "/layerfs-local/overlay/template.sqlite".into(),
        mounts: "/workspaces".into(),
        command_uid: 501,
        command_gid: 20,
        limits: DaemonLimits {
            connections: DAEMON_CONNECTIONS,
            handshake_ms: 2000,
            idle_ttl_ms: IDLE_TTL_MS,
            request_deadline_ms: REQUEST_DEADLINE_MS,
            // The daemon's shared immutable-object cache: a fixed bound, the
            // daemon's own default. 64 KiB held too few directory and inode
            // pages for lookups in a large directory to stay resident
            // (#356 F-032); 8 MiB was overrun by one `find`, vitest or
            // `ls -l` of 10,000 entries, so a later Workspace re-read it all.
            // 64 MiB by owner decision (#359 warm daemon, record 031).
            cache_bytes: 64 * 1024 * 1024,
            namespaces: WORKSPACES,
            // 4 MiB (1,024 pages), not 1 MiB: one 256 KiB write window's
            // transaction dirties a few hundred pages, and a 1 MiB pager
            // spilled it while it was still writing.
            pager_kib: 4096,
            serial_low_water: 256,
        },
        store,
        idle_exit: None,
    }
}

/// A Sandbox name prefix when the deployment sets none.
pub const PREFIX: &str = "layerfs-";

/// A new Sandbox `id`'s runtime name (its id is its name in the home), on
/// every backend: `<prefix><id>`. The prefix is the deployment's
/// (`layerfs-<home id8>-` from the home; `layerfs-` by default), so a
/// Sandbox's directory says whose it is.
pub fn sandbox_name(deploy: Option<&Deploy>, id: &str) -> Result<String, SdkRefusal> {
    let prefix = deploy
        .and_then(|d| d.container_prefix.as_deref())
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or(PREFIX);
    layerfs_home::names::SandboxName::parse(id)?;
    Ok(format!("{prefix}{id}"))
}

/// The labels of Sandbox `id` of `project`: what it is, whose, and which. Saved in its record, so a reopen expects the same.
/// A project of a shared Store (#506) also carries `layerfs.store`.
pub fn labels(project: &str, store: Option<&str>, id: &str) -> Vec<(String, String)> {
    [
        ("layerfs.role", "sandbox"),
        ("layerfs.project", project),
        ("layerfs.sandbox", id),
    ]
    .into_iter()
    .chain(store.map(|store| ("layerfs.store", store)))
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

/// The Store a call's project selected for its Sandbox's daemon: the
/// project's installed Store file, or a PostgreSQL Store (#506), whose
/// Sandbox binds no Store folder.
pub enum OpenedStore {
    File(
        Box<(
            layerfs_store::data::project::record::discovery::Project,
            StoreManifest,
        )>,
    ),
    Postgres(Box<DaemonStore>),
}

/// The installed Store file of the project a call names.
fn installed(host: &Host) -> Result<OpenedStore, SdkRefusal> {
    let name = &host.project;
    let identity = layerfs_store::admin::record::identity::identity(&host.open_args())?;
    layerfs_store::admin::record::identity::sqlite_only(&identity, "a Sandbox of a Store file")?;
    let found = layerfs_store::data::project::record::discovery::project(
        Some(&host.home),
        Some(&host.store),
        Some(&host.project),
    );
    // a record without a complete `manifest` and `installed` (#749: one an
    // older worker Init wrote) is rebuilt from the Store file here, once;
    // a repair that cannot complete it leaves the refusal as it was
    let project = match found {
        Ok(project) if project.installed.is_some() => project,
        Err(refusal) if !matches!(refusal.code.as_str(), "NoSuchProject" | "Failed") => {
            return Err(refusal)
        }
        found => match repaired(host, identity) {
            Some(project) => project,
            None => found?,
        },
    };
    let Some(installed) = project.installed.clone() else {
        return Err(refused(
            "NoStore",
            format!("project {name} has no installed Store: its Import did not finish, so import it again"),
        ));
    };
    Ok(OpenedStore::File(Box::new((project, installed))))
}

/// The project of `host`, its record completed from the Store file this
/// kernel holds ([`restored::repair_project`]); `None` when there is no such
/// file, the record needs no repair or the repair does not complete it.
///
/// [`restored::repair_project`]: layerfs_store::data::project::record::restored::repair_project
fn repaired(
    host: &Host,
    identity: layerfs_store::admin::record::identity::Identity,
) -> Option<layerfs_store::data::project::record::discovery::Project> {
    let file = host.open_args().store_path().ok().filter(|p| p.is_file())?;
    let record = layerfs_store::data::project::record::restored::repair_project(
        &host.home,
        &host.store,
        &host.project,
        identity,
        &file,
    )
    .ok()??;
    layerfs_store::data::project::record::discovery::project_of(
        Some(&host.home),
        Some(&host.store),
        Some(&host.project),
        record.to_record(),
    )
    .ok()
}

/// Starts the Sandbox the call names (`sandbox`) as its deployment says
/// (`deploy.sandbox`: native or namespaces), its daemon on `store`. Called
/// under the guard of its folder `directory`, so no other call on it runs
/// meanwhile. `place`, the machine and generation the caller's home minted,
/// is written with its record ([`crate::record::discovery::save_sandbox`]).
pub fn start(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    store: OpenedStore,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let deploy = host
        .deploy()
        .ok_or_else(|| refused("InvalidInput", "missing `deploy`"))?;
    // Inputs are read first, so a refused request leaves no creation intent.
    let backend = crate::backend::select::backend(deploy)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::lifecycle::boot::start((host, platform, place), directory, store, backend)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop((directory, store, backend, platform, place));
        Err(refused(
            "Unsupported",
            "a Sandbox runs on Linux (namespaces) or macOS (native)",
        ))
    }
}

/// `sandbox.create(sandbox, { image, platform })`: under its folder's guard,
/// starts the Sandbox the call names on the call's image (`deploy.image`)
/// and waits for its daemon: `{ sandbox, name, image, platform, runtime,
/// route, runtime_id, network }` (`network` for a namespaces Sandbox: its
/// host end and its commands' address). A folder that already records a started Sandbox
/// is `Exists`; one the retired docker backend recorded is forgotten first,
/// as `sandbox remove` forgets it (D-8). `deploy.sandbox` names its backend, `native` or
/// `namespaces`; a native one's `image` is `local`. `platform` (#529) is
/// checked against that backend and recorded.
/// `place`, the machine and generation the caller's home minted, goes into
/// a worker's own record in the same write that records it started
/// ([`crate::record::discovery::save_sandbox`]).
/// The only call that starts a Sandbox. Failures are `Failed` or
/// `Unknown`, never retried.
pub fn create(host: &Host, named: Option<&str>, place: Option<&(String, String)>) -> Outcome {
    // the platform is checked against the deployment before any effect (#529)
    let deploy = host
        .deploy()
        .ok_or_else(|| refused("InvalidInput", "missing `deploy`"))?;
    let platform = crate::backend::select::platform(named, deploy)?;
    // a PostgreSQL Store's URL is the call's
    let store = match layerfs_store::backend::postgresql::open::sandbox_store(&host.open_args())? {
        Some(selected) => OpenedStore::Postgres(Box::new(selected)),
        None => installed(host)?,
    };
    let directory = crate::record::discovery::sandbox_dir(host)?;
    layerfs_home::disk::private_dir(&directory)?;
    let made = (|| {
        let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
        let recorded = crate::record::discovery::started(&directory)?;
        // a record of the retired docker backend is forgotten, as `sandbox
        // remove` forgets it, so its name is free again (D-8): nothing it
        // named runs
        match recorded {
            Some(retired) if retired.retired() => {
                discard(&directory, &retired)?;
            }
            Some(_) => {
                return Err(refused(
                    "Exists",
                    format!(
                        "a Sandbox is recorded at {} on this machine; `sandbox.remove` removes it",
                        directory.display()
                    ),
                ));
            }
            None => {}
        }
        start((host, &platform, place), &directory, store)
    })();
    let state = match made {
        Ok(state) => state,
        Err(refusal) => {
            // a worker's folder held only this call's turn; on `native` the
            // folder keeps the caller's record, which the caller removes
            if refusal.code == "Failed" || refusal.code == "InvalidInput" {
                let _ = std::fs::remove_file(
                    directory.join(layerfs_store::data::project::record::discovery::TURN),
                );
                let _ = std::fs::remove_dir(&directory);
            }
            return Err(refusal);
        }
    };
    let runtime = state.runtime()?;
    let started = Started {
        sandbox: Some(state.id.clone()),
        name: Some(state.name.clone()),
        image: Some(crate::backend::select::image(runtime).to_owned()),
        platform: Some(platform.to_owned()),
        runtime: Some(crate::backend::select::kind(runtime).to_owned()),
        route: Some(crate::record::discovery::route(runtime).to_owned()),
        runtime_id: Some(runtime.identity().to_string()),
        network: crate::backend::select::network(runtime),
        control: None,
    };
    Ok(started.encode())
}

/// The forced unmount a close runs on each Workspace its Sandbox still
/// holds, before the daemon stops: the control-layer workspace crate's,
/// passed in by its caller (the Workspace crate sits above this one).
pub trait WorkspaceDrain {
    /// Drains and unmounts the Workspace at `path` of the Sandbox `host`
    /// names, discarding what it did not commit. Its outcome is not awaited:
    /// a Workspace it cannot drain is reported as unknown by the close.
    fn drain(&self, host: &Host, path: &str);
}

/// `sandbox.remove(sandbox, { force })`: stops Sandbox `sandbox` now, under
/// its folder's guard. Refused `NoSuchSandbox` when nothing is recorded,
/// and, unless `force`, `MountsActive` while a Workspace is mounted in it.
/// Forced (O31), it stops the Sandbox through its backend anyway and
/// answers each Workspace it could not drain as `Unknown` (`unknown`: their
/// paths): their uncommitted changes and processes end with the Sandbox.
/// `held` names Workspaces the caller records (a Sandbox it reaches
/// directly, #535 G4), counted as mounted.
/// Stop, then delete, each attempted once: a failed stop is not followed by
/// a delete and keeps its cause; the folder goes after the delete. A
/// Sandbox whose runtime ended by itself is reclaimed ([`reclaim`]) and
/// answered `NoSuchSandbox`, as gone (its `left` detail names a retired
/// tombstone the reclaim could not write). A local record this build does
/// not read is forgotten ([`forget_unread`]), no signal sent: a worker's own
/// record, when the caller's home keeps only the forward to it. Neither it
/// nor a retired docker record ([`forget`]) gets a retired tombstone: its
/// runtime was not stopped, so nothing proves its mounts dead.
/// Once the runtime is gone, each drained Workspace's mount intent is
/// ended once (`left` names each one not ended); on a PostgreSQL Store
/// whose URL this machine cannot dial, those bound by id go back to the
/// caller in `ending` instead, which ends them
/// (`crate::lifecycle::mount_intents::end_handed`).
pub fn close(host: &Host, force: bool, held: &[String], drain: &dyn WorkspaceDrain) -> Outcome {
    let id = host.sandbox()?.to_owned();
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let Some(recorded) = crate::record::discovery::started(&directory)? else {
        return Err(refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} runs on this machine"),
        ));
    };
    if recorded.retired() {
        return forget(&id, &directory, &recorded);
    }
    if let Some(why) = crate::record::reopen::unread(&recorded) {
        return forget_unread(&id, &directory, &recorded, &why);
    }
    let state = match crate::lifecycle::registry::sandbox_live(host) {
        Ok(state) => state,
        Err(gone) if gone.detail.get_bool("containerGone") => {
            let container = gone.detail.get_text("container").unwrap_or("").to_owned();
            let reclaimed = reclaim(host, &container, gone.detail.get_bool("containerStopped"))?;
            return Err(match reclaimed.get("left") {
                Some(left @ SdkValue::List(items)) if !items.is_empty() => SdkRefusal {
                    detail: layerfs_home::disk::with_field(gone.detail, "left", left.clone()),
                    ..gone
                },
                _ => gone,
            });
        }
        Err(refusal) => return Err(refusal),
    };
    let _guard = layerfs_store::data::project::record::discovery::guard(&state.directory)?;
    // its running commands (D-10): `Busy`, or with `force` cancelled first
    let unreached = &mut crate::exec::settle::unreached;
    crate::exec::settle::settle(&state.directory, &id, None, force, unreached)?;
    let recoverable = crate::record::unmount_guard::check_all(&state)?;
    if !force {
        // A daemon that refuses all control connections must refuse this close
        // with its exact cause in bounded time, not hold the `op` intent while
        // the SDK's ordinary 60 s admission wait runs out. One shared deadline
        // bounds all Workspace probes; N Workspaces cannot multiply it.
        crate::record::discovery::refresh_except_within(&state, &recoverable, CLOSE_STATUS_WAIT)?;
    }
    // `force` is the recovery path: it skips the daemon status probe and stops
    // the runtime anyway, reporting every Workspace it could not drain as
    // `unknown` below. It is still never blocked by the daemon it stops.
    // Explicit close can take over an orphaned/retained unmount, but must
    // still refuse every unrelated live Workspace. Stop detaches before
    // killing the daemon; Delete independently checks physical detach.
    let mut mounted = lock(&state.mounts)?
        .keys()
        .filter(|path| !recoverable.contains(path))
        .cloned()
        .collect::<Vec<_>>();
    // a caller that reaches the daemon directly keeps the Workspace records
    // and sends the paths it holds (#535 G4)
    for path in held {
        if !mounted.iter().any(|known| known == path) {
            mounted.push(path.to_owned());
        }
    }
    if !mounted.is_empty() && !force {
        return Err(SdkRefusal {
            code: "MountsActive".to_owned(),
            message: format!(
                "Sandbox {id} still holds {} Workspace(s); commit or unmount them first",
                mounted.len()
            ),
            detail: SdkValue::map([(
                "workspaces",
                SdkValue::List(mounted.into_iter().map(SdkValue::Text).collect()),
            )]),
        });
    }
    // §5.1: the daemon unmount transaction releases each mount intent; a
    // force close drains the Workspaces it is about to kill first. A forced
    // unmount may leave its release queued in the daemon it then stops, so
    // each mount intent still left is ended below once the daemon is gone.
    // A Workspace the daemon cannot drain is reported as unknown below.
    let bound = bound_mounts(&state, &mounted)?;
    drop(_guard);
    for path in &mounted {
        drain.drain(host, path);
    }
    let value = crate::record::discovery::started(&directory)?
        .ok_or_else(|| refused("NoSuchSandbox", format!("Sandbox {id} was closed")))?;
    let mut owner = crate::record::reopen::recorded(host, &id, &value)?
        .reopen()
        .map_err(refusal::wire)?;
    owner.stop(STOP_S).map_err(refusal::wire)?;
    owner.delete().map_err(refusal::wire)?;
    // a PostgreSQL Store's URL that was not resolved for the close (one
    // the machine cannot dial, `route`): the intents bound by id go back
    // to the caller, which runs PostgreSQL Store calls and ends them
    // (`mount_intents::end_handed`); what records less is reported here
    // The runtime is confirmed stopped: write the durable home tombstone
    // before the record (the folder) goes. It is best effort: a missing
    // tombstone is only "no proof of death", so the close goes on, still
    // ends the mount intents and reports the failure in `left`.
    let unretired = retired(host, &id);
    let pg = (host.store_record.as_ref())
        .is_some_and(|r| r.kind().ok() == Some(layerfs_protocol::StoreKind::Postgresql));
    let (left, handed) = match (pg, &host.postgresql) {
        (true, None) => {
            let handed = crate::lifecycle::mount_intents::handed(&bound);
            let unbound = (bound.into_iter())
                .filter(|workspace| {
                    !matches!(
                        workspace.bound,
                        Some((_, crate::lifecycle::mount_intents::Branch::Id(_)))
                    )
                })
                .collect::<Vec<_>>();
            let why = "no URL of the PostgreSQL Store this machine can dial was resolved";
            (
                crate::lifecycle::mount_intents::end(Err(why), &unbound),
                Some(handed),
            )
        }
        _ => (
            crate::lifecycle::mount_intents::end(Ok(&host.open_args()), &bound),
            None,
        ),
    };
    let left = left.into_iter().chain(unretired).collect();
    crate::lifecycle::create::unmounted(&directory)?;
    lock(&SANDBOXES)?.remove(&directory);
    std::fs::remove_dir_all(&directory).map_err(failed)?;
    layerfs_home::record::generation::moved_above(&directory);
    let mut answer = vec![
        ("kind", SdkValue::text("Closed")),
        ("sandbox", SdkValue::text(&id)),
        (
            "unknown",
            SdkValue::List(mounted.into_iter().map(SdkValue::Text).collect()),
        ),
        ("left", SdkValue::List(left)),
    ];
    answer.extend(handed.map(|handed| (crate::lifecycle::mount_intents::HANDED, handed)));
    Ok(SdkValue::Map(
        (answer.into_iter())
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ))
}

/// The `left` sentence of a close whose retired tombstone of Sandbox `id`
/// was not written for reason `why` ([`crate::record::unretired`]).
pub(crate) fn not_retired(id: &str, why: &str) -> SdkValue {
    SdkValue::text(crate::record::unretired(id, why))
}

/// Writes the retirement tombstone of Sandbox `id` from its record in
/// `host`'s home, best effort, before that record goes: `left`'s sentence
/// when it was not written. On a worker's root there is no home record to
/// retire ([`crate::record::retire`] writes none there): the caller writes the
/// home's tombstone when its `sandbox.remove` removes its own record.
fn retired(host: &Host, id: &str) -> Option<SdkValue> {
    match crate::record::SandboxRecord::read(&host.home, id) {
        Ok(Some(record)) => crate::record::retire(&host.home, &record).err(),
        Ok(None) => None,
        Err(refusal) => Some(refusal),
    }
    .map(|refusal| not_retired(id, &refusal.message))
}

/// The Branch and Workspace identity of each of `mounted` this process
/// holds, read before a forced close drains them; a `held` path it does
/// not hold is listed with neither, so its answer says so.
fn bound_mounts(
    state: &crate::lifecycle::registry::SandboxState,
    mounted: &[String],
) -> Result<Vec<crate::lifecycle::mount_intents::Bound>, SdkRefusal> {
    let mounts = lock(&state.mounts)?;
    Ok((mounted.iter())
        .map(|path| crate::lifecycle::mount_intents::Bound {
            path: path.clone(),
            bound: mounts.get(path).map(|mount| {
                let bound = &mount.workspace.bound;
                let workspace = bound.token.workspace.to_bytes();
                let branch = crate::lifecycle::mount_intents::Branch::Id(bound.binding.branch.id);
                (workspace, branch)
            }),
        })
        .collect())
}

/// Forgets Sandbox `id`, recorded in `directory` (its daemon record
/// `recorded`) under the retired docker backend (D-8, layerfs-project#111):
/// its folder goes and the answer names its container, which is left for
/// the user to remove (`docker rm -f`); nothing else is touched.
fn forget(id: &str, directory: &Path, recorded: &DaemonRecord) -> Outcome {
    let _guard = layerfs_store::data::project::record::discovery::guard(directory)?;
    crate::lifecycle::create::unmounted(directory)?;
    let container = discard(directory, recorded)?;
    std::fs::remove_dir_all(directory).map_err(failed)?;
    layerfs_home::record::generation::moved_above(directory);
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Forgotten")),
        ("sandbox", SdkValue::text(id)),
        ("container", SdkValue::text(&container)),
        (
            "remove",
            SdkValue::text(format!("docker rm -f {container}")),
        ),
    ]))
}

/// Forgets Sandbox `id`, recorded in `directory` by a local record this
/// build does not read (`why`, [`crate::record::reopen::unread`]; RV3 FAIL 2, 3):
/// its identity cannot be checked, so nothing is signalled. Its folder goes
/// under its guard, and the answer (`Forgotten`, with `left`) says what may
/// remain: its daemon or init process and its run folder. No retired
/// tombstone is written: that process may still run.
fn forget_unread(id: &str, directory: &Path, recorded: &DaemonRecord, why: &str) -> Outcome {
    let _guard = layerfs_store::data::project::record::discovery::guard(directory)?;
    crate::lifecycle::create::unmounted(directory)?;
    discard(directory, recorded)?;
    std::fs::remove_dir_all(directory).map_err(failed)?;
    layerfs_home::record::generation::moved_above(directory);
    let left = vec![SdkValue::text(unread_left(recorded, why))];
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Forgotten")),
        ("sandbox", SdkValue::text(id)),
        ("left", SdkValue::List(left)),
    ]))
}

/// What a Sandbox forgotten by [`forget_unread`] may have left, and the
/// line that removes its run folder once nothing runs in it.
pub fn unread_left(recorded: &DaemonRecord, why: &str) -> String {
    let said = format!(
        "its record is not one this build reads ({why}), so only its records were removed and \
         no signal was sent: its daemon process, if it still runs, was not stopped"
    );
    match recorded.directory() {
        Some(folder) => format!(
            "{said}, and its run folder {folder} stays: `rm -rf {}` removes it once nothing \
             runs in it",
            layerfs_home::reply::outcome::shell_word(folder)
        ),
        None => said,
    }
}

/// Removes what folder `directory` holds of a Sandbox the retired docker
/// backend recorded (`recorded`, its daemon record), under the folder's
/// guard, whose turn file stays; answers the container's name.
fn discard(directory: &Path, recorded: &DaemonRecord) -> Result<String, SdkRefusal> {
    lock(&SANDBOXES)?.remove(directory);
    for entry in std::fs::read_dir(directory).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        if entry.file_name() == layerfs_store::data::project::record::discovery::TURN {
            continue;
        }
        let path = entry.path();
        match entry.file_type().map_err(failed)?.is_dir() {
            true => std::fs::remove_dir_all(&path),
            false => std::fs::remove_file(&path),
        }
        .map_err(failed)?;
    }
    Ok(recorded.name().unwrap_or("").to_owned())
}

/// Seconds a closing Sandbox's daemon has to exit before it is killed.
const STOP_S: u16 = 5;

/// Reclaims the Sandbox a call names, whose daemon a reopen found gone or
/// stopped (`container`, its runtime id; `stopped`): one Delete of a
/// stopped runtime, then its folder. Under its folder's guard the record is
/// read again: a Sandbox started again meanwhile has another runtime id
/// and is left alone (`Busy`). Its runtime is confirmed gone, so the home
/// record's retired tombstone is written before the folder goes; one that
/// was not written is the sentence of its answer's `left`.
pub fn reclaim(host: &Host, container: &str, stopped: bool) -> Outcome {
    let id = host.sandbox()?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
    let Some(value) = crate::record::discovery::started(&directory)? else {
        return Err(refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} runs on this machine"),
        ));
    };
    if layerfs_home::reply::values::required(value.container(), "container")? != container {
        return Err(refused(
            "Busy",
            format!("Sandbox {id} was started again while it was reclaimed; nothing was removed"),
        ));
    }
    if stopped {
        crate::record::reopen::recorded(host, id, &value)?
            .stopped()
            .delete()
            .map_err(refusal::wire)?;
    }
    // its runtime is gone: the home record's tombstone first, best effort
    // (the close that reclaimed it answers `NoSuchSandbox`, its `left`
    // detail naming a tombstone that was not written)
    let unretired = retired(host, id);
    crate::lifecycle::create::unmounted(&directory)?;
    lock(&SANDBOXES)?.remove(&directory);
    std::fs::remove_dir_all(&directory).map_err(failed)?;
    layerfs_home::record::generation::moved_above(&directory);
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Reclaimed")),
        ("id", SdkValue::text(id)),
        ("left", SdkValue::List(unretired.into_iter().collect())),
    ]))
}
