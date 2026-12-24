//! `workspace.mount` and its in-flight concurrency guards.
use super::serve::platform_of;
use super::values;
use layerfs_history::WorkspaceId;
use layerfs_home::lock::mutex::lock;
use layerfs_home::names::WorkspaceName;
use layerfs_home::record::token::random;
use layerfs_home::reply::outcome::{failed, shell_word, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::internal::workspace;
use layerfs_sandbox::lifecycle::registry::Mount;
use layerfs_sandbox::lifecycle::serve::WORKSPACES;
use layerfs_sandbox::record::mount_guard::{reap_and_list, reap_dead, write_new, MountingRecord};
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::route::place::PLACED;

/// A mount's `NoSuchSandbox`: `refusal` (its detail kept) with the next
/// step in its message, which agents read.
fn no_sandbox(mut refusal: SdkRefusal) -> SdkRefusal {
    refusal.message.push_str(
        ". Create a Sandbox with `layerfs sandbox create <sandbox>` and mount there: `layerfs workspace mount <project> <branch> --sandbox <sandbox>`",
    );
    refusal
}

/// A refusal of a mount after its placement: its detail says a daemon of
/// its Store runs in the Sandbox (`daemon: true`), which the caller records
/// as started (D6), and that it dials what this mount carried ([`PLACED`]).
fn placed(refusal: SdkRefusal) -> SdkRefusal {
    use layerfs_home::disk::with_field;
    let detail = with_field(refusal.detail, "daemon", SdkValue::Bool(true));
    SdkRefusal {
        detail: with_field(detail, PLACED, SdkValue::Bool(true)),
        ..refusal
    }
}

fn capacity_refusal(sandbox: &str, store: &str, k: u32) -> SdkRefusal {
    let (message, fix) = if layerfs_sandbox::record::built_ins::is_host(sandbox) {
        let machine = layerfs_home::names::HOST_MACHINE;
        (
            format!(
                "this host's daemon of Store {store} already holds {k} Workspaces: unmount the ones you are done with (`layerfs workspace list --sandbox host`), or raise the host's limit with `layerfs machine update {machine} --workspaces <k>`, which the next daemon started reads",
            ),
            format!(
                "layerfs machine update {machine} --workspaces {}",
                k.saturating_mul(2)
                    .min(layerfs_sandbox::lifecycle::serve::MAX_WORKSPACES)
            ),
        )
    } else {
        (
            format!(
                "Sandbox {sandbox}'s daemon of Store {store} already holds {k} Workspaces. Create a new Sandbox with `layerfs sandbox create` and mount there, or list this one's Workspaces with `layerfs workspace list --sandbox {sandbox}` and unmount the ones you are done with (`layerfs workspace unmount <workspace>`)",
            ),
            format!("layerfs workspace list --sandbox {}", shell_word(sandbox)),
        )
    };
    placed(layerfs_home::reply::outcome::with_fix(
        layerfs_home::reply::outcome::refused("Capacity", message),
        fix,
    ))
}

/// `workspace.mount(project, branch, { sandbox, name, writeback, force })`: a new
/// Workspace of `branch` of the call's project (`host.project` in
/// `host.store`) in Sandbox `sandbox`, which must be running; its
/// `sandbox`, `path`, `name`, `image`, `platform` and `runtime`. The daemon
/// of the project's Store in that Sandbox is placed first
/// (`layerfs_sandbox::route::place`: started there, holding at most
/// `workspaces` (K, default [`WORKSPACES`]), when none runs). Refused
/// `NoSuchSandbox` (no such Sandbox, or it ended), `Exists` (a Workspace of
/// that name is mounted in the Sandbox, by any daemon) and `Capacity` (the
/// Store's daemon holds K), each naming the calls to make instead. Only the
/// Sandbox's own guard is taken for short reservation, admission and final
/// recording; daemon placement, bind and kernel mount run without holding it.
/// The daemon finds the Branch by its project's name on its own Store
/// reader (#64): this process reads no Store, and a missing project or
/// Branch is the daemon's `NoSuchProject` or `NoSuchBranch`. `writeback`
/// asks the daemon for the kernel's writeback cache, and `allow_other`
/// (#1207) for a host mount other identities enter; its `Unsupported`
/// refusal of either is the call's answer. An attach the daemon definitely
/// refuses leaves the Workspace the call just bound never mounted: the call
/// releases it with one discarding unmount and answers the refusal without
/// it, unless that unmount fails or the attach's outcome is not known; the
/// refusal then names the Workspace that stays bound (`mount_failure`).
/// `force` lets the placement end a daemon that gave no answer in time
/// (one-root §3.4a), one started with another address or login of its
/// PostgreSQL Store (#1277), or a host daemon of another build that serves
/// Workspaces, closing them (§3.4). A refusal after the placement says a
/// daemon runs (`daemon: true`) and that it dials what this mount carried
/// (`placed: true`). A host mount's `target` (`--path`) is the existing
/// empty folder its caller checked: the daemon mounts there instead of in
/// the environment's mount home, and the Workspace's record keeps that path.
pub fn mount(
    host: &Host,
    branch: Option<&str>,
    name: Option<&str>,
    ((writeback, allow_other), force, workspaces, target): (
        (bool, bool),
        bool,
        Option<u32>,
        Option<&str>,
    ),
    caller: Option<&str>,
) -> Outcome {
    let branch = required(branch, "branch")?;
    let sandbox = match host.sandbox.as_deref() {
        Some(id) if !id.is_empty() => id,
        _ => {
            return Err(layerfs_home::reply::outcome::refused(
                "InvalidInput",
                "workspace.mount names its Sandbox: `layerfs workspace mount <project> <branch> --sandbox <sandbox>`, with a Sandbox from `layerfs sandbox create` or `layerfs sandbox list`",
            ))
        }
    };
    if branch == "main" {
        // main is the project's line of Layers, not a Branch (#535 terminal pass)
        return Err(layerfs_home::reply::outcome::refused(
            "InvalidInput",
            "main is the project's published line, not a Branch, and is not mounted: fork a Branch from it with `layerfs branch fork <project> <name>` and mount that",
        ));
    }
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(host)?;
    let missing = || {
        no_sandbox(layerfs_home::reply::outcome::refused(
            "NoSuchSandbox",
            format!("no Sandbox {sandbox} runs on this machine"),
        ))
    };
    if layerfs_sandbox::record::discovery::started(&directory)?.is_none() {
        return Err(missing());
    }
    let name = name.map(WorkspaceName::parse).transpose()?;
    let id = WorkspaceId::from_authority(random()?).map_err(failed)?;
    let id_hex = layerfs_protocol::sdk::hex(id.as_slice());
    reap_dead(host, &directory, Some(&host.store))?;
    let (saved, mut mounting, mount_hold) = {
        let _guard = super::turn::turn(host, &directory)?;
        // Under a short guard: reap dead-owner placeholders, check Sandbox state
        // and duplicate names across mounted and mounting Workspaces, then reserve.
        let Some(saved) = layerfs_sandbox::record::discovery::started(&directory)? else {
            return Err(missing());
        };
        let mountings = reap_and_list(&directory)?;
        if let Some(name) = name.as_ref() {
            let _ = super::unmount::reclaim_if_gone(host, &directory, |record| {
                record.name() == Some(name.as_str())
            })?;
        }
        let workspaces_now = layerfs_sandbox::record::discovery::workspaces(&directory)?;
        free(sandbox, &workspaces_now, &mountings, name.as_ref())?;
        let mounting = MountingRecord::new(
            id_hex.clone(),
            host.store.clone(),
            name.as_ref().map(|n| n.as_str().to_owned()),
            host.project.clone(),
            Some(branch.to_owned()),
        );
        let mount_hold = write_new(&directory, &mounting)?;
        (saved, mounting, mount_hold)
    };
    let k = workspaces.unwrap_or(WORKSPACES);
    let (state, _) = layerfs_sandbox::route::place::place_for_mount(host, k, force, Some(&id_hex))
        .map_err(|refusal| match refusal.code.as_str() {
            "NoSuchSandbox" => no_sandbox(refusal),
            _ => refusal,
        })?;
    reap_dead(host, &directory, Some(&host.store))?;
    {
        let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
        if !daemon_still_recorded(&directory, &host.store, &state)? {
            return Err(daemon_replaced(sandbox, &host.store));
        }
        // Re-check capacity against both finalized records and already-admitted mounts,
        // then release the guard before slow daemon bind and kernel mount.
        let mountings = reap_and_list(&directory)?;
        let workspaces_now = layerfs_sandbox::record::discovery::workspaces(&directory)?;
        let held_mounted = (workspaces_now.iter())
            .filter(|(_, record)| record.store() == Some(state.store.as_str()))
            .count();
        let held_mounting = (mountings.iter())
            .filter(|record| record.admitted && record.store == state.store)
            .count();
        if held_mounted + held_mounting >= state.workspaces as usize {
            return Err(capacity_refusal(sandbox, &state.store, state.workspaces));
        }
        mount_hold.mark_admitted(&mut mounting)?;
    }
    let project = host.project.as_str();
    let mounted = {
        let mut control = state.controls.lend().map_err(placed)?;
        // The place the mount records, from the records under the same home
        // the Store uses: this Sandbox's machine and generation and that
        // machine's current incarnation. The daemon that binds the mount
        // registers them beside its Workspace, so a later machine
        // incarnation or the Sandbox tombstone can prove the mount dead.
        let home = layerfs_store::data::project::record::discovery::home_of(Some(&host.home))?;
        let place = layerfs_sandbox::record::mount_place(&home, &directory, sandbox)?;
        let mut api = workspace(&mut control)
            .placed(place)
            .with_writeback(writeback)
            .with_allow_other(allow_other)
            .at_target(target.map(str::to_owned));
        api.mount_named(
            id,
            (project, branch),
            name.as_ref().map(WorkspaceName::as_str),
        )
        .map_err(|failure| {
            let place = (sandbox, host.store.as_str());
            super::mount_failure::finish_mount_failure(&mut api, place, failure)
        })
    };
    let mounted = mounted.map_err(placed)?;
    let mut value = values::mounted(&mounted, branch);
    if let SdkValue::Map(fields) = &mut value {
        fields.extend([
            ("sandbox".to_owned(), SdkValue::text(state.id.as_str())),
            ("container".to_owned(), SdkValue::text(state.name.as_str())),
            (
                "project".to_owned(),
                SdkValue::text(format!("{}/{project}", state.store)),
            ),
            (
                "image".to_owned(),
                SdkValue::text(saved.image().unwrap_or_default()),
            ),
            ("platform".to_owned(), platform_of(&saved)),
            (
                "runtime".to_owned(),
                SdkValue::text(layerfs_sandbox::backend::select::runtime_name(&saved)),
            ),
            (
                "name".to_owned(),
                SdkValue::opt_text(name.as_ref().map(ToString::to_string)),
            ),
        ]);
    }
    let name = name.as_ref().map(WorkspaceName::as_str);
    let stale_hold = {
        let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
        if daemon_still_recorded(&directory, &host.store, &state)? {
            layerfs_sandbox::record::discovery::save_workspace(
                &state,
                &mounted,
                (project, branch),
                name,
                caller,
            )
            .map_err(placed)?;
            mount_hold.remove();
            None
        } else {
            Some(mount_hold)
        }
    };
    if let Some(mount_hold) = stale_hold {
        // The daemon instance changed or was reclaimed while bind/attach ran:
        // never write an orphan workspace record. Release the Workspace bound on
        // the superseded daemon best-effort outside serve.lock, let `mount_hold`
        // clean up its `.mounting` placeholder, and report the refusal.
        if let Ok(mut control) = state.controls.lend() {
            let _ = workspace(&mut control).unmount(mounted.ready.token, false);
        }
        drop(mount_hold);
        return Err(daemon_replaced(sandbox, &host.store));
    }
    lock(&state.mounts)?.insert(
        mounted.ready.directory.clone(),
        Mount {
            workspace: mounted,
            branch: branch.to_owned(),
        },
    );
    Ok(value)
}

/// Whether `directory` still records the exact daemon incarnation `state`
/// placed for `store`: `false` when a concurrent reclaim or replacement
/// removed or replaced the daemon record while `serve.lock` was not held.
fn daemon_still_recorded(
    directory: &std::path::Path,
    store: &str,
    state: &layerfs_sandbox::lifecycle::registry::SandboxState,
) -> Result<bool, SdkRefusal> {
    let recorded = layerfs_sandbox::record::discovery::daemon_record(directory, store)
        .ok()
        .flatten();
    Ok(recorded.is_some()
        && layerfs_sandbox::record::discovery::recorded_instance(directory, store)
            == Some(state.controls.dial().instance))
}

fn daemon_replaced(sandbox: &str, store: &str) -> SdkRefusal {
    placed(layerfs_home::reply::outcome::refused(
        "Unavailable",
        format!(
            "Sandbox {sandbox}'s daemon of Store {store} was reclaimed or replaced while mounting; \
             nothing was recorded, retry the mount"
        ),
    ))
}

/// Refused `Exists` when one of Sandbox `sandbox`'s Workspace records or
/// in-flight mounts carries `name` (#536 C3).
fn free(
    sandbox: &str,
    records: &[(std::path::PathBuf, WorkspaceRecord)],
    mountings: &[MountingRecord],
    name: Option<&WorkspaceName>,
) -> Result<(), SdkRefusal> {
    let Some(name) = name else {
        return Ok(());
    };
    let taken = (records.iter()).any(|(_, record)| record.name() == Some(name.as_str()))
        || (mountings.iter()).any(|record| record.name.as_deref() == Some(name.as_str()));
    if taken {
        return Err(layerfs_home::reply::outcome::refused(
            "Exists",
            format!("Sandbox {sandbox} already has a Workspace named {name}: pick another name, or unmount `{sandbox}:{name}` first"),
        ));
    }
    Ok(())
}
