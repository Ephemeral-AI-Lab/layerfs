//! Named Sandboxes on the machine that runs them (#536 §6), records layout
//! 4: an environment (native folders on macOS, namespaces on Linux, the
//! docker machine's worker container included, D-8) whose run directory is
//! `<prefix><name>`, bound to no project, recorded in its folder
//! `<root>/sandbox/<name>/`, with one daemon per Store that a mount from
//! that Store started (`route::place`). A Sandbox starts only when an agent
//! asks for one ([`create`]); its records go when an agent closes it
//! ([`close`]), after a stopped runtime is deleted ([`reclaim`]) when it
//! ended by itself. A record of the retired docker backend, of an earlier
//! layout (3), or one whose name this home does not give, is forgotten by
//! `sandbox remove`, which removes its records alone. Nothing is retried on
//! the caller's behalf.
use crate::record::{DaemonRecord, SandboxRecord, WorkspaceRecord};
use crate::route::daemon::refusal;
use crate::route::machine::{Deploy, Host, Started};
use crate::Sandbox;
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup};
use layerfs_protocol::provision::manifest::StoreManifest;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{DaemonStore, KernelRoute};
use std::path::{Path, PathBuf};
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

/// Workspaces one daemon of a Sandbox holds at once (K) when neither its
/// create nor its machine names another (`--workspaces`); a mount into a
/// full one is refused `Capacity`.
pub const WORKSPACES: u32 = 16;

/// The most Workspaces `--workspaces` gives one daemon.
pub const MAX_WORKSPACES: u32 = 256;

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
/// (`layerfs-<home id16>-` from the home, layerfs-project#752 c2;
/// `layerfs-` by default), so a Sandbox's directory says whose it is. A
/// Sandbox a home made before c2 keeps its `layerfs-<home id8>-` name
/// ([`crate::record::reopen::environment_name`], #980).
pub fn sandbox_name(deploy: Option<&Deploy>, id: &str) -> Result<String, SdkRefusal> {
    let prefix = deploy
        .and_then(|d| d.container_prefix.as_deref())
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or(PREFIX);
    layerfs_home::names::SandboxName::parse(id)?;
    Ok(format!("{prefix}{id}"))
}

/// The labels of Sandbox `id`'s environment: what it is, whose, and
/// which. Saved in its record, so a reopen expects the same.
pub fn labels(id: &str) -> Vec<(String, String)> {
    [("layerfs.role", "sandbox"), ("layerfs.sandbox", id)]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// The labels of the daemon of Store `store` in Sandbox `id`.
pub fn daemon_labels(id: &str, store: &str) -> Vec<(String, String)> {
    [
        ("layerfs.role", "daemon"),
        ("layerfs.sandbox", id),
        ("layerfs.store", store),
    ]
    .into_iter()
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

/// The Store a mount's project selected for its daemon (`host.store`,
/// `host.project`): a PostgreSQL Store's (#506), whose URL is the call's,
/// or the project's installed Store file.
pub fn opened(host: &Host) -> Result<OpenedStore, SdkRefusal> {
    match layerfs_store::backend::postgresql::open::sandbox_store(&host.open_args())? {
        Some(selected) => Ok(OpenedStore::Postgres(Box::new(selected))),
        None => installed(host),
    }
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

/// Starts the environment of the Sandbox the call names (`sandbox`) as its
/// deployment says (`deploy.sandbox`: native or namespaces). Called under
/// the guard of its folder `directory`, so no other call on it runs
/// meanwhile. `place`, the machine and generation the caller's home
/// minted, is written with its record
/// ([`crate::record::discovery::save_environment`]).
pub fn start(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
) -> Result<Arc<crate::Sandbox>, SdkRefusal> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::lifecycle::boot::start((host, platform, place), directory)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop((host, directory, platform, place));
        Err(refused(
            "Unsupported",
            "a Sandbox runs on Linux (namespaces) or macOS (native)",
        ))
    }
}

/// `sandbox.create(sandbox, { image, platform })`: under its folder's guard,
/// starts the environment of the Sandbox the call names on the call's image
/// (`deploy.image`), bound to no project and running no daemon (the first
/// mount from each Store starts that Store's): `{ sandbox, name, image,
/// platform, runtime, route, runtime_id, network }` (`network` for a
/// namespaces Sandbox: its host end and its commands' address). A folder
/// that already records a started Sandbox is `Exists`, one of an earlier
/// layout (3) is refused with its recreate message, and one the retired
/// docker backend recorded is forgotten first, as `sandbox remove` forgets
/// it (D-8). `deploy.sandbox` names its backend, `native` or `namespaces`;
/// a native one's `image` is `local`. `platform` (#529) is checked against
/// that backend and recorded. `place`, the machine and generation the
/// caller's home minted, goes into a worker's own record in the same write
/// that records it started ([`crate::record::discovery::save_environment`]).
/// The only call that starts a Sandbox. Failures are `Failed` or `Unknown`,
/// never retried.
pub fn create(host: &Host, named: Option<&str>, place: Option<&(String, String)>) -> Outcome {
    create_as(host, named, place, false)
}

/// [`create`], or with `revive` the start again of a Sandbox its machine's
/// previous worker ran (`lifecycle::revive`): only one recorded started
/// here, at the caller's `place`, which starts again in its run folder
/// unless its environment still runs (then answered `existing`); with
/// none recorded it is `NoSuchSandbox`, and nothing new is started.
pub fn create_as(
    host: &Host,
    named: Option<&str>,
    place: Option<&(String, String)>,
    revive: bool,
) -> Outcome {
    // the platform is checked against the deployment before any effect (#529)
    let deploy = host
        .deploy()
        .ok_or_else(|| refused("InvalidInput", "missing `deploy`"))?;
    let platform = crate::backend::select::platform(named, deploy)?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    layerfs_home::disk::private_dir(&directory)?;
    let id = host.sandbox()?;
    enum CreatedEnv {
        Existing(Box<Started>),
        Fresh(Arc<Sandbox>, Vec<String>),
    }
    let made = (|| -> Result<CreatedEnv, SdkRefusal> {
        let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
        // a carried Sandbox's record, moved aside so no worker start sweeps
        // it, comes back for its start again, and goes aside again when it
        // does not start, its run folder kept for a later one
        let restored = revive && crate::record::sweep::put_back(&directory).map_err(failed)?;
        let made = (|| -> Result<CreatedEnv, SdkRefusal> {
            // a record of the retired docker backend is forgotten, as `sandbox
            // remove` forgets it, so its name is free again (D-8): nothing it
            // named runs
            if let Some(outdated) = crate::record::discovery::outdated(&directory)? {
                let daemon = outdated
                    .layout_3_daemon()
                    .unwrap_or_else(|| DaemonRecord::from_record(&SdkValue::Null));
                if !(outdated.retired() || daemon.retired()) {
                    return Err(crate::record::reopen::layout_3(id));
                }
                discard(&directory, &daemon)?;
            }
            if let Some(environment) = crate::record::discovery::started(&directory)? {
                let recorded = SandboxRecord::read_in(&directory, id)?;
                let same_place = place.as_ref().is_some_and(|(machine, generation)| {
                    recorded.as_ref().is_some_and(|record| {
                        record.machine() == machine
                            && record.generation() == Some(generation.as_str())
                    })
                });
                if same_place && revive {
                    let started = (host, platform.as_str(), place);
                    let revived =
                        crate::lifecycle::revive::revive(started, &directory, &environment)?;
                    if let Some((runtime, left)) = revived {
                        return Ok(CreatedEnv::Fresh(runtime, left));
                    }
                }
                if same_place {
                    let name = environment
                        .name()
                        .map(str::to_owned)
                        .unwrap_or(sandbox_name(host.deploy(), id)?);
                    return Ok(CreatedEnv::Existing(Box::new(Started {
                        sandbox: Some(id.to_owned()),
                        name: Some(name),
                        image: environment.image().map(str::to_owned),
                        platform: environment.platform().map(str::to_owned),
                        runtime: environment.runtime().map(str::to_owned),
                        route: recorded.as_ref().and_then(|r| r.route().map(str::to_owned)),
                        runtime_id: recorded
                            .as_ref()
                            .and_then(|r| r.runtime_id().map(str::to_owned))
                            .or_else(|| environment.container().map(str::to_owned)),
                        network: environment.network().map(str::to_owned),
                        control: None,
                        existing: true,
                    })));
                }
                return Err(refused(
                    "Exists",
                    format!(
                        "a Sandbox is recorded at {} on this machine; `sandbox.remove` removes it",
                        directory.display()
                    ),
                ));
            }
            if revive {
                return Err(refused(
                    "NoSuchSandbox",
                    format!("no Sandbox {id} is recorded on this machine to start again"),
                ));
            }
            start((host, &platform, place), &directory)
                .map(|runtime| CreatedEnv::Fresh(runtime, Vec::new()))
        })();
        if restored && made.is_err() {
            let _ = crate::record::sweep::set_aside(&directory);
        }
        made
    })();
    let (runtime, left) = match made {
        Ok(CreatedEnv::Existing(started)) => return Ok(started.encode()),
        Ok(CreatedEnv::Fresh(runtime, left)) => (runtime, left),
        Err(refusal) => {
            // a worker's folder held only this call's turn; on `native` the
            // folder keeps the caller's record, which the caller removes
            let nothing = revive && refusal.code == "NoSuchSandbox";
            if refusal.code == "Failed" || refusal.code == "InvalidInput" || nothing {
                let _ = std::fs::remove_file(
                    directory.join(layerfs_store::data::project::record::discovery::TURN),
                );
                let _ = std::fs::remove_dir(&directory);
            }
            return Err(refusal);
        }
    };
    let started = Started {
        sandbox: Some(id.to_owned()),
        name: Some(sandbox_name(host.deploy(), id)?),
        image: Some(crate::backend::select::image(&runtime).to_owned()),
        platform: Some(platform.to_owned()),
        runtime: Some(crate::backend::select::kind(&runtime).to_owned()),
        route: Some(crate::record::discovery::route(&runtime).to_owned()),
        runtime_id: Some(runtime.identity().to_string()),
        network: crate::backend::select::network(&runtime),
        control: None,
        existing: false,
    };
    // what a start again left undone (`lifecycle::revive`)
    Ok(match left.is_empty() {
        true => started.encode(),
        false => layerfs_home::disk::with_field(
            started.encode(),
            "left",
            SdkValue::List(left.into_iter().map(SdkValue::Text).collect()),
        ),
    })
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
/// its folder's guard: every daemon, then its environment. Refused
/// `NoSuchSandbox` when nothing is recorded, and, unless `force`,
/// `MountsActive` while a Workspace is mounted in it. Forced (O31), it
/// stops the Sandbox through its backend anyway and answers each Workspace
/// it could not drain as `Unknown` (`unknown`: their paths): their
/// uncommitted changes and processes end with the Sandbox. `held` names
/// Workspaces the caller records, counted as mounted.
/// Stop, then delete, each attempted once: a failed stop is not followed by
/// a delete and keeps its cause; the folder goes after the delete. A
/// Sandbox whose environment ended by itself is reclaimed ([`reclaim`]) and
/// answered `NoSuchSandbox`, as gone (its `left` detail names a retired
/// tombstone the reclaim could not write). A local record this build does
/// not read is forgotten ([`forget_unread`]), no signal sent, and so is a
/// record of an earlier layout (3) or of the retired docker backend
/// ([`forget`]). None gets a retired tombstone: its runtime was not
/// stopped, so nothing proves its mounts dead.
/// Once the runtime is gone, each drained Workspace's mount intent is
/// ended once on its own Store (`left` names each one not ended); on a
/// PostgreSQL Store whose URL this machine cannot dial, those bound by id
/// go back to the caller in `ending` instead, which ends them
/// (`crate::lifecycle::mount_intents::end_handed`).
pub fn close(host: &Host, force: bool, held: &[String], drain: &dyn WorkspaceDrain) -> Outcome {
    let id = host.sandbox()?.to_owned();
    let directory = crate::record::discovery::sandbox_dir(host)?;
    if let Some(outdated) = crate::record::discovery::outdated(&directory)? {
        let daemon = outdated
            .layout_3_daemon()
            .unwrap_or_else(|| DaemonRecord::from_record(&SdkValue::Null));
        // a layout 3 daemon record with no runtime is the docker backend's
        return match outdated.retired() || daemon.retired() {
            true => forget(&id, &directory, &daemon),
            false => forget_unread(&id, &directory, &daemon, "records layout 3"),
        };
    }
    // a Sandbox a `machine start` carried here and the home removed before
    // it started again: its record, moved aside, comes back, so it is
    // reclaimed below as any ended one is
    if directory.join(crate::record::sweep::CARRIED).exists() {
        let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
        crate::record::sweep::put_back(&directory).map_err(failed)?;
    }
    let Some(recorded) = crate::record::discovery::started(&directory)? else {
        return Err(refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} runs on this machine"),
        ));
    };
    if let Some(why) = crate::record::reopen::unread(&recorded) {
        return forget_unread(&id, &directory, &recorded, &why);
    }
    if let Err(gone) = crate::lifecycle::registry::environment(host) {
        if !gone.detail.get_bool("containerGone") {
            return Err(gone);
        }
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
    let guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
    // its running commands (D-10): `Busy`, or with `force` cancelled first
    let unreached = &mut crate::exec::settle::unreached;
    crate::exec::settle::settle(&directory, &id, None, force, unreached)?;
    // every live daemon's Workspaces; a daemon found gone (it crashed) lost
    // its Workspaces with it and is only deleted below
    let stores = crate::record::discovery::daemon_stores(&directory)?;
    let deadline = std::time::Instant::now() + CLOSE_STATUS_WAIT;
    let mut mounted: Vec<(String, String)> = Vec::new();
    let mut bound = Vec::new();
    for store in &stores {
        let Ok(state) = crate::lifecycle::registry::daemon_live(host, store) else {
            continue;
        };
        let (recoverable, dialable) = crate::record::unmount_guard::check_all(&state)?;
        if !force {
            // A daemon that refuses all control connections must refuse
            // this close with its exact cause in bounded time, not hold the
            // `op` intent while the SDK's ordinary 60 s admission wait runs
            // out. One shared deadline bounds every daemon's probes (#540).
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            crate::record::discovery::refresh_except_within(&state, &recoverable, wait)?;
        }
        let paths = lock(&state.mounts)?
            .keys()
            .filter(|path| !recoverable.contains(path))
            .cloned()
            .collect::<Vec<_>>();
        bound.push((store.clone(), bound_mounts(&state, &paths)?));
        mounted.extend(paths.into_iter().map(|path| (store.clone(), path)));
        // A record a later call may still dial keeps its custody, even when
        // the daemon reports no mount row for it: a non-force close must
        // report it instead of stopping the runtime and deleting the
        // Sandbox (#538).
        for path in dialable {
            if !mounted.iter().any(|(_, known)| known == &path) {
                mounted.push((String::new(), path));
            }
        }
    }
    // A caller that keeps Workspace records sends the paths it holds; each
    // record decides one: a pending attempt refuses the close, a terminal
    // one is skipped, and anything still dialable (or with no record at all)
    // stays mounted (#538).
    for path in held {
        if mounted.iter().any(|(_, known)| known == path) {
            continue;
        }
        match crate::record::unmount_guard::held(&directory, path)? {
            crate::record::unmount_guard::Held::Refuse(refusal) => return Err(refusal),
            crate::record::unmount_guard::Held::Terminal => {}
            crate::record::unmount_guard::Held::Dialable
            | crate::record::unmount_guard::Held::Mounted => {
                mounted.push((String::new(), path.to_owned()));
            }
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
                SdkValue::List(
                    (mounted.into_iter())
                        .map(|(_, path)| SdkValue::Text(path))
                        .collect(),
                ),
            )]),
        });
    }
    // §5.1: the daemon unmount transaction releases each mount intent; a
    // force close drains the Workspaces it is about to kill first. A forced
    // unmount may leave its release queued in the daemon it then stops, so
    // each mount intent still left is ended below once the daemon is gone.
    drop(guard);
    for (_, path) in &mounted {
        drain.drain(host, path);
    }
    if crate::record::discovery::started(&directory)?.is_none() {
        return Err(refused("NoSuchSandbox", format!("Sandbox {id} was closed")));
    }
    stop_all(host, &id, &directory, &recorded)?;
    // The runtime is confirmed stopped: write the durable home tombstone
    // before the record (the folder) goes. It is best effort: a missing
    // tombstone is only "no proof of death", so the close goes on, still
    // ends the mount intents and reports the failure in `left`.
    let unretired = retired(host, &id);
    let mut left = Vec::new();
    let mut handed = None;
    for (store, bound) in bound {
        let selected = host.select(store.as_str(), "");
        let pg = (selected.as_ref().ok())
            .and_then(|host| host.store_record.as_ref())
            .is_some_and(|r| r.kind().ok() == Some(layerfs_protocol::StoreKind::Postgresql));
        match (selected, pg) {
            (Ok(selected), true) if selected.postgresql.is_none() => {
                // a PostgreSQL Store's URL this machine cannot dial: the
                // intents bound by id go back to the caller, which runs
                // PostgreSQL Store calls and ends them
                // (`mount_intents::end_handed`); what records less is
                // reported here
                if store == host.store {
                    handed = Some(crate::lifecycle::mount_intents::handed(&bound));
                }
                let unbound = (bound.into_iter())
                    .filter(|workspace| {
                        store != host.store
                            || !matches!(
                                workspace.bound,
                                Some((_, crate::lifecycle::mount_intents::Branch::Id(_)))
                            )
                    })
                    .collect::<Vec<_>>();
                let why = "no URL of the PostgreSQL Store this machine can dial was resolved";
                left.extend(crate::lifecycle::mount_intents::end(Err(why), &unbound));
            }
            (Ok(selected), _) => left.extend(crate::lifecycle::mount_intents::end(
                Ok(&selected.open_args()),
                &bound,
            )),
            (Err(refusal), _) => left.extend(crate::lifecycle::mount_intents::end(
                Err(refusal.message.as_str()),
                &bound,
            )),
        }
    }
    let left = left.into_iter().chain(unretired).collect();
    crate::lifecycle::create::unmounted(&directory)?;
    crate::lifecycle::registry::forget(&directory)?;
    std::fs::remove_dir_all(&directory).map_err(failed)?;
    layerfs_home::record::generation::moved_above(&directory);
    let mut answer = vec![
        ("kind", SdkValue::text("Closed")),
        ("sandbox", SdkValue::text(&id)),
        (
            "unknown",
            SdkValue::List(
                (mounted.into_iter())
                    .map(|(_, path)| SdkValue::Text(path))
                    .collect(),
            ),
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

/// Stops Sandbox `id`'s environment (`environment`, its record), then each
/// of its daemons, then deletes each daemon's folder and the environment,
/// each attempted once. A native environment's stop detaches every mount in
/// its mount home while its daemons still answer; a namespaces one's ends
/// everything in its cgroup, its daemons with it.
fn stop_all(
    host: &Host,
    id: &str,
    directory: &Path,
    environment: &DaemonRecord,
) -> Result<(), SdkRefusal> {
    let mut owner = crate::record::reopen::recorded(host, id, environment)?
        .reopen()
        .map_err(refusal::wire)?;
    owner.stop(STOP_S).map_err(refusal::wire)?;
    for store in crate::record::discovery::daemon_stores(directory)? {
        let Some(value) = crate::record::discovery::daemon_record(directory, &store)? else {
            continue;
        };
        let recorded = crate::record::reopen::recorded_daemon(host, id, &value)?;
        let mut daemon = match recorded.for_stop()? {
            Some(mut daemon) => {
                daemon.stop(STOP_S).map_err(refusal::wire)?;
                daemon
            }
            None => crate::record::reopen::recorded_daemon(host, id, &value)?.stopped(),
        };
        daemon.delete().map_err(refusal::wire)?;
    }
    owner.delete().map_err(refusal::wire)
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
    crate::lifecycle::registry::forget(directory)?;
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

/// Reclaims the Sandbox a call names, whose environment a reopen found
/// gone or stopped (`container`, its runtime id; `stopped`): one Delete of
/// a stopped runtime and of each daemon's folder, then its folder. Under
/// its folder's guard the record is read again: a Sandbox started again
/// meanwhile has another runtime id and is left alone (`Busy`). Its runtime
/// is confirmed gone, so the home record's retired tombstone is written
/// before the folder goes; one that was not written is the sentence of its
/// answer's `left`.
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
    for store in crate::record::discovery::daemon_stores(&directory)? {
        if let Some(daemon) = crate::record::discovery::daemon_record(&directory, &store)? {
            let recorded = || crate::record::reopen::recorded_daemon(host, id, &daemon);
            let mut owner = match recorded()?.for_stop()? {
                Some(mut live) => {
                    live.stop(STOP_S).map_err(refusal::wire)?;
                    live
                }
                None => recorded()?.stopped(),
            };
            owner.delete().map_err(refusal::wire)?;
        }
    }
    if stopped {
        if let Some(mut runtime) = crate::record::reopen::recorded(host, id, &value)?.stopped() {
            runtime.delete().map_err(refusal::wire)?;
        }
    }
    // its runtime is gone: the home record's tombstone first, best effort
    // (the close that reclaimed it answers `NoSuchSandbox`, its `left`
    // detail naming a tombstone that was not written)
    let unretired = retired(host, id);
    crate::lifecycle::create::unmounted(&directory)?;
    crate::lifecycle::registry::forget(&directory)?;
    std::fs::remove_dir_all(&directory).map_err(failed)?;
    layerfs_home::record::generation::moved_above(&directory);
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Reclaimed")),
        ("id", SdkValue::text(id)),
        ("left", SdkValue::List(unretired.into_iter().collect())),
    ]))
}

/// Clears `points`, a dead daemon's Workspace mounts, inside the running
/// namespaces Sandbox `id` recorded in `directory`; one that no longer runs
/// took them with it.
pub(crate) fn clear_inside(
    host: &Host,
    (id, directory): (&str, &Path),
    points: &[PathBuf],
) -> Result<(), SdkRefusal> {
    let Some(value) = crate::record::discovery::started(directory)? else {
        return Ok(());
    };
    match crate::record::reopen::recorded(host, id, &value)?.reopen() {
        Ok(environment) => environment
            .clear_mounts(points)
            .map_err(crate::route::daemon::refusal::wire),
        Err(error) if error.container_stopped() => Ok(()),
        Err(error) => Err(crate::route::daemon::refusal::wire(error)),
    }
}

/// What a reclaim of the daemon of Store `store` in Sandbox `sandbox`
/// (folder `directory`) needs before any effect. Its recorded process must
/// be proven gone (`discovery::may_run`; a reopen reads a process it cannot
/// look at as gone): else `Busy`, nothing reclaimed, whose message says
/// the process may run or could not be read, and how to look at it. No Workspace of that Store
/// may still have changes in the overlay the daemon left
/// (`discovery::kept_overlays`): some may be changes no Commit took, which
/// the reclaim would delete with the daemon's folder. Each refuses
/// `InUse`, named in the message, `detail.related` and the next field
/// `workspaces` (`<sandbox>:<name>`, or `<sandbox>:<id>` for one with no
/// name), nothing reclaimed. No call can commit those changes any more,
/// and only `layerfs workspace unmount <ws> --discard` (which drops them)
/// frees each, so the message names that command and there is no `fix`:
/// a fix never drops changes. A Workspace whose overlay holds none goes
/// with the reclaim, without a word.
fn reclaimable((sandbox, directory): (&str, &Path), store: &str) -> Result<(), SdkRefusal> {
    use layerfs_home::reply::outcome::{shell_word, with_next};
    if let Some(value) = crate::record::discovery::daemon_record(directory, store)? {
        if crate::record::discovery::may_run(&value) {
            let pid = crate::record::reopen::recorded_process(&value)
                .map(|process| process.pid.to_string())
                .unwrap_or_default();
            return Err(refused(
                "Busy",
                format!(
                    "the daemon of Store {store} in Sandbox {sandbox} answers no call, but its \
                     process {pid} is not proven gone: it runs, or the process under that id \
                     could not be read (another user's, or a failed read); nothing was \
                     reclaimed: look at it (`ps -p {pid}`), stop it if it is a LayerFS daemon, \
                     then mount again"
                ),
            ));
        }
    }
    let kept = crate::record::discovery::kept_overlays(directory, store)?;
    if kept.is_empty() {
        return Ok(());
    }
    let handle = |record: &WorkspaceRecord| {
        format!(
            "{sandbox}:{}",
            record.name().or(record.id()).unwrap_or_default()
        )
    };
    let shown: Vec<String> = kept.iter().map(handle).collect();
    let discards: Vec<String> = (shown.iter())
        .map(|name| format!("`layerfs workspace unmount {} --discard`", shell_word(name)))
        .collect();
    let mut refusal = refused(
        "InUse",
        format!(
            "the daemon of Store {store} in Sandbox {sandbox} is gone, and Workspaces of it \
             keep changes in its overlay ({}): some may be changes no Commit took, which no \
             call can take any more; {} drops them and frees the Store; nothing was reclaimed",
            shown.join(", "),
            discards.join(", ")
        ),
    );
    let related = (shown.iter())
        .map(|name| {
            SdkValue::map([
                ("kind", SdkValue::text("workspace")),
                ("name", SdkValue::text(name)),
            ])
        })
        .collect();
    refusal.detail = SdkValue::map([("related", SdkValue::List(related))]);
    let listed = shown.iter().map(SdkValue::text).collect();
    Err(with_next(refusal, "workspaces", SdkValue::List(listed)))
}

/// Reclaims the daemon of the call's Store in the Sandbox it names, found
/// gone (it crashed, its Workspaces with it): the mount points its
/// Workspace records name are cleared ([`crate::Daemon::clear_mounts`]),
/// then one Delete of its folder, then its records and those of its
/// Workspaces, under the Sandbox folder's guard, which the caller holds
/// (`route::place`). Its Store's mount intents are not ended here: nothing
/// proves its mounts dead to the Store. Before any effect ([`reclaimable`]):
/// a recorded process not proven gone refuses it `Busy`, and a Workspace
/// whose overlay the daemon left holding changes refuses it `InUse`.
pub fn reclaim_daemon(host: &Host, store: &str) -> Result<(), SdkRefusal> {
    let id = host.sandbox()?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    reclaimable((id, &directory), store)?;
    let (records, points): (Vec<_>, Vec<_>) = (crate::record::discovery::workspaces(&directory)?)
        .into_iter()
        .filter(|(_, workspace)| workspace.store() == Some(store))
        .map(|(path, workspace)| (path, workspace.path().map(std::path::PathBuf::from)))
        .unzip();
    // its mounts first (the engine no longer clears the shared mount home
    // when a daemon starts): a failure keeps every record that names them
    let points: Vec<_> = points.into_iter().flatten().collect();
    // a process environment's mount home is in this kernel's mount table
    let process = cfg!(target_os = "macos") || crate::record::built_ins::is_host(id);
    let home = process.then(|| directory.join("workspaces"));
    crate::Daemon::clear_mounts(&points, home.as_deref()).map_err(|error| {
        refused(
            "Failed",
            format!("clearing the mounts of Sandbox {id}'s daemon of Store {store}: {error}"),
        )
    })?;
    // a namespaces Sandbox's are in its own mount namespace
    if !process && !points.is_empty() {
        clear_inside(host, (id, &directory), &points).map_err(|error| {
            refused(
                "Failed",
                format!(
                    "clearing the mounts of Sandbox {id}'s daemon of Store {store}: {}",
                    error.message
                ),
            )
        })?;
    }
    if let Some(value) = crate::record::discovery::daemon_record(&directory, store)? {
        crate::record::reopen::recorded_daemon(host, id, &value)?
            .stopped()
            .delete()
            .map_err(refusal::wire)?;
    }
    // Every record that names a mount this daemon lost goes: the Workspace
    // record and the unmount record beside it, so a path with no daemon left
    // to dial is not replayed as `Retained` by the next mount of the same
    // Store (#538).
    for path in records {
        let unmount = path.with_extension("unmount");
        let _ = std::fs::remove_file(&unmount);
        let _ = std::fs::remove_file(path);
    }
    crate::lifecycle::registry::forget_daemon(&directory, store)?;
    crate::record::discovery::forget_daemon(&directory, store)
}
