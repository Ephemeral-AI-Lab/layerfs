//! `sandbox.create` with `revive` (2026-12-09), on the side that runs the
//! Sandbox: a Sandbox whose environment ended with its machine's previous
//! worker (one of another build that `machine start` replaced, keeping its
//! Sandboxes: `layerfs_machine` `lifecycle::upgrade`) starts again in the
//! run folder it had, its root's writable layer, its home and its daemons'
//! folders kept, under its folder's guard. Its worker record names the same
//! machine and generation the caller's home record does (`place`), or it is
//! `Exists` as for any create.
//!
//! An environment whose recorded process still runs is left as it is and
//! answered as the create's takeover answers it (`existing`); one that
//! cannot be told is refused, so two environments never share one root.
//! Only a namespaces Sandbox starts again this way. Its new runtime is
//! recorded in the worker's record ([`crate::record::discovery::save_environment`]),
//! its daemons, which ended with it, are reclaimed as a mount reclaims a
//! crashed one (`serve::reclaim_daemon`), and the folder's [`CARRIED`]
//! marker goes: from then on its records are
//! the worker's as any started Sandbox's are. A start that fails is stopped,
//! never deleted, and the marker stays, so the next `machine start` tries it
//! once more and no worker start sweeps it meanwhile.
use crate::record::sweep::CARRIED;
use crate::record::DaemonRecord;
use crate::route::machine::Host;
use crate::Sandbox;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;
use std::sync::Arc;

/// Starts again the ended environment `environment` of the Sandbox the
/// call names, recorded in its folder `directory` (whose guard the caller
/// holds): the new runtime, or `None` when its recorded process still runs.
pub fn revive(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    environment: &DaemonRecord,
) -> Result<Option<Arc<Sandbox>>, SdkRefusal> {
    let id = host.sandbox()?;
    if environment.runtime() != Some("namespaces") {
        return Err(refused(
            "Unsupported",
            format!("Sandbox {id} is no namespaces Sandbox; only one of those starts again"),
        ));
    }
    match crate::record::reopen::recorded_process(environment).map(|process| process.alive()) {
        Ok(false) => {}
        Ok(true) => {
            unmark(directory);
            return Ok(None);
        }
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

/// [`revive`] of an environment that ended.
#[cfg(target_os = "linux")]
fn started(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    environment: &DaemonRecord,
) -> Result<Arc<Sandbox>, SdkRefusal> {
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
        let stopped = match runtime.stop(1) {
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
    // its daemons ended with its environment: each is reclaimed as a mount
    // reclaims a crashed one, so a read finds none rather than one gone and
    // the Sandbox lost; one that is not (a Workspace keeps changes in its
    // overlay) is left for its next mount, which names the fix
    for store in crate::record::discovery::daemon_stores(directory).unwrap_or_default() {
        let _ = crate::lifecycle::serve::reclaim_daemon(&host, &store);
    }
    unmark(directory);
    Ok(runtime)
}

/// Elsewhere no namespaces Sandbox runs.
#[cfg(not(target_os = "linux"))]
fn started(
    (host, _, _): (&Host, &str, Option<&(String, String)>),
    _: &Path,
    _: &DaemonRecord,
) -> Result<Arc<Sandbox>, SdkRefusal> {
    Err(refused(
        "Unsupported",
        format!("Sandbox {} starts again only on Linux", host.sandbox()?),
    ))
}

/// Drops the [`CARRIED`] marker of Sandbox folder `directory`, best
/// effort: one left behind keeps a running Sandbox's records, as they are
/// kept anyway.
fn unmark(directory: &Path) {
    let _ = std::fs::remove_file(directory.join(CARRIED));
}
