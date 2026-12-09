//! `sandbox.create` with `revive` (2026-12-09), on the side that runs the
//! Sandbox: a Sandbox whose environment ended with its machine's previous
//! worker (one of another build that `machine start` replaced, keeping its
//! Sandboxes: `layerfs_machine` `lifecycle::upgrade`) starts again in the
//! run folder it had, its root's writable layer, its home and its daemons'
//! folders kept, under its folder's guard. Its worker record names the same
//! machine and generation the caller's home record does (`place`), or it is
//! `Exists` as for any create.
//!
//! The record a `machine start` moved aside (`record::sweep::CARRIED`) is
//! put back first (`serve::create_as`), and aside again when the Sandbox
//! does not start, so no worker start sweeps its run folder before a later
//! `machine start` tries it once more. An environment whose recorded
//! process still runs is left as it is and answered as the create's
//! takeover answers it (`existing`); one that cannot be told is refused,
//! so two environments never share one root. Only a namespaces Sandbox
//! starts again this way. Its new runtime is recorded in the worker's
//! record ([`crate::record::discovery::save_environment`]), and its
//! daemons, which ended with it, are reclaimed as a mount reclaims a
//! crashed one (`serve::reclaim_daemon`). One that is not (a Workspace's
//! overlay still holds changes) is marked [`ENDED`], so a read lists it
//! ended rather than finding the Sandbox lost, and is a sentence of the
//! answer's `left`; its next mount reclaims it or names the fix. A start
//! that fails is stopped, never deleted, and its cgroup removed.
use crate::record::DaemonRecord;
use crate::route::machine::Host;
use crate::Sandbox;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;
use std::sync::Arc;

/// The marker, in a daemon's folder (`daemon/<store>/ended-with-worker`),
/// of a daemon that ended with its machine's previous worker and that the
/// Sandbox's start again could not reclaim. It goes with the folder.
pub const ENDED: &str = "ended-with-worker";

/// A Sandbox's new runtime and what its start again left undone (`left`).
pub type Restarted = (Arc<Sandbox>, Vec<String>);

/// Starts again the ended environment `environment` of the Sandbox the
/// call names, recorded in its folder `directory` (whose guard the caller
/// holds): the new runtime and what its start left undone (`left`), or
/// `None` when its recorded process still runs.
pub fn revive(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    environment: &DaemonRecord,
) -> Result<Option<Restarted>, SdkRefusal> {
    let id = host.sandbox()?;
    if environment.runtime() != Some("namespaces") {
        return Err(refused(
            "Unsupported",
            format!("Sandbox {id} is no namespaces Sandbox; only one of those starts again"),
        ));
    }
    match crate::record::reopen::recorded_process(environment).map(|process| process.alive()) {
        Ok(false) => {}
        Ok(true) => return Ok(None),
        Err(why) => {
            return Err(refused(
                "Failed",
                format!(
                    "Sandbox {id}'s recorded environment cannot be told running or ended ({}), \
                     so it is not started again over it",
                    why.message
                ),
            ))
        }
    }
    started((host, platform, place), directory, environment).map(Some)
}

/// Whether the daemon of Store `store` in Sandbox folder `directory` ended
/// with its machine's previous worker ([`ENDED`]) and its recorded process
/// is gone: a read lists it ended and asks it nothing.
pub fn ended_with_worker(directory: &Path, store: &str) -> bool {
    let folder = crate::record::discovery::daemon_dir(directory, store);
    if !folder.join(ENDED).is_file() {
        return false;
    }
    let Ok(Some(daemon)) = crate::record::discovery::daemon_record(directory, store) else {
        return false;
    };
    crate::record::reopen::recorded_process(&daemon).is_ok_and(|process| !process.alive())
}

/// [`revive`] of an environment that ended.
#[cfg(target_os = "linux")]
fn started(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    environment: &DaemonRecord,
) -> Result<Restarted, SdkRefusal> {
    let id = host.sandbox()?;
    // its root stays an overlay of the image it was made on, whatever
    // image this build's bundle names
    let mut host = host.clone();
    if let (Some(deploy), Some(image)) = (host.deploy.as_mut(), environment.image()) {
        deploy.image = Some(image.to_owned());
    }
    let name = crate::record::reopen::environment_name(&host, id, environment)?;
    let (mut runtime, identity) = crate::lifecycle::boot::restart(&host, directory, &name)?;
    let recorded = crate::record::discovery::save_environment(
        directory,
        &runtime,
        (id, &name, identity),
        (&host, platform, place),
    );
    if let Err(refusal) = recorded {
        let stopped = match runtime.stop(1).and_then(|()| runtime.release()) {
            Ok(()) => "it was stopped".to_owned(),
            Err(error) => format!("it could not be stopped: {error}"),
        };
        return Err(refused(
            "Failed",
            format!(
                "Sandbox {id} started again, but its record could not be written ({}); {stopped}, \
                 and its run folder is kept",
                refusal.message
            ),
        ));
    }
    let runtime = Arc::new(runtime);
    let mut environments =
        layerfs_home::lock::mutex::lock(&crate::lifecycle::registry::ENVIRONMENTS)?;
    environments.insert(directory.to_owned(), runtime.clone());
    drop(environments);
    let stores = crate::record::discovery::daemon_stores(directory).unwrap_or_default();
    let left = (stores.iter())
        .filter_map(|store| reclaimed(&host, directory, store).err())
        .collect();
    Ok((runtime, left))
}

/// Reclaims the daemon of Store `store` that ended with Sandbox folder
/// `directory`'s environment; one that is not is marked [`ENDED`] and
/// answered as a sentence of `left`.
#[cfg(target_os = "linux")]
fn reclaimed(host: &Host, directory: &Path, store: &str) -> Result<(), String> {
    let Err(why) = crate::lifecycle::serve::reclaim_daemon(host, store) else {
        return Ok(());
    };
    let marker = crate::record::discovery::daemon_dir(directory, store).join(ENDED);
    let marked = match std::fs::write(&marker, b"") {
        Ok(()) => String::new(),
        Err(error) => format!("; its marker could not be written ({error})"),
    };
    Err(format!(
        "its daemon of Store {store} ended with the worker and was not reclaimed ({}: {}){marked}; \
         it is listed ended, and its next mount reclaims it or names the fix",
        why.code, why.message
    ))
}

/// Elsewhere no namespaces Sandbox runs.
#[cfg(not(target_os = "linux"))]
fn started(
    (host, _, _): (&Host, &str, Option<&(String, String)>),
    _: &Path,
    _: &DaemonRecord,
) -> Result<Restarted, SdkRefusal> {
    Err(refused(
        "Unsupported",
        format!("Sandbox {} starts again only on Linux", host.sandbox()?),
    ))
}
