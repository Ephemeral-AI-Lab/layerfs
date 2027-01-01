//! The host Workspace operations, here or in a machine's worker
//! (`sandbox.host`): mount, Commit, unmount, exec, its cancel and the status
//! read; every
//! other operation is a Sandbox operation (`sandbox::dispatch`). Moved from
//! `sandbox/dispatch.rs` so Sandbox code never imports Workspace code
//! (layerfs-project#106). It matches on the one table of host operations
//! (`host::Call`, R1).
use crate::machine::serve as workspace;
use layerfs_home::reply::outcome::Outcome;
use layerfs_sandbox::route::machine::{Call, Host};

/// Runs one host operation once: a Workspace operation here, any other in
/// `sandbox::dispatch`, which checks a Commit `message` first.
pub fn call(host: Host, call: Call) -> Outcome {
    call_inner(host, call)
}

/// [`call`] for a native Sandbox close whose caller already owns `turn`.
#[doc(hidden)]
pub fn call_held(
    host: Host,
    call: Call,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    if let Call::Close { force, held } = call {
        layerfs_sandbox::route::machine::dispatch::checked(&host.message)?;
        let directory = layerfs_sandbox::record::discovery::sandbox_dir(&host)?;
        return layerfs_sandbox::lifecycle::serve::close_held(
            &host,
            force,
            held.as_deref().unwrap_or_default(),
            &crate::machine::drain::Drain,
            &directory,
            turn,
        );
    }
    call_inner(host, call)
}

fn call_inner(host: Host, call: Call) -> Outcome {
    match call {
        Call::Mount { .. } | Call::Commit { .. } | Call::Unmount { .. } | Call::Exec { .. } => {
            layerfs_sandbox::route::machine::dispatch::checked(&host.message)?;
        }
        Call::Status { .. } | Call::ExecCancel { .. } => {}
        _ => {
            return layerfs_sandbox::route::machine::dispatch::call(
                host,
                call,
                &crate::machine::drain::Drain,
            )
        }
    }
    // Only an explicit Workspace id may read a terminal receipt. A new
    // request by name belongs to the current occupant, if any.
    if let Call::Unmount { path: Some(id) } = &call {
        if layerfs_home::names::is_workspace_id(id) {
            let directory = layerfs_sandbox::record::discovery::sandbox_dir(&host)?;
            if let Some((record, receipt)) =
                layerfs_sandbox::record::unmount_guard::completed(&directory, id)?
            {
                let host = workspace::on_workspace(&host, Some(&record))?;
                return layerfs_sandbox::record::unmount_guard::repeat_completed(
                    &host, &record, &receipt,
                );
            }
        }
    }
    let (path, record) = match call.path() {
        Some(path) => {
            let (path, record) = workspace::recorded(&host, path)?;
            (Some(path), record)
        }
        None => (None, None),
    };
    layerfs_home::log::trace::step("by_name");
    // a call its own daemon answers opens no Store and reads no Store's record
    let own = || workspace::on_daemon(&host, path.as_deref(), record.as_ref());
    match call {
        Call::Mount {
            branch,
            name,
            writeback,
            allow_other,
            workspaces,
            target,
            force,
            caller,
        } => {
            let _host_lease =
                if layerfs_store::admin::open::host::is_host_worker() && !host.store.is_empty() {
                    Some(layerfs_store::admin::open::lease::hold_host(
                        &host.home,
                        &host.store,
                    )?)
                } else {
                    None
                };
            workspace::mount(
                &host,
                branch.as_deref(),
                name.as_deref(),
                (
                    (writeback, allow_other),
                    force,
                    workspaces,
                    target.as_deref(),
                ),
                caller.as_deref(),
            )
        }
        Call::Commit {
            force,
            ref expected,
            attempt,
            ref caller,
            detail,
            ..
        } => {
            let force = force.unwrap_or(false);
            let commit = (force, expected.as_deref(), caller.as_deref(), detail);
            let (host, record) = own()?;
            workspace::commit(&host, record, commit, attempt)
        }
        Call::Unmount { .. } => workspace::unmount(
            &workspace::on_workspace(&host, record.as_ref())?,
            path.as_deref(),
            record.as_ref().and_then(|record| record.id()),
        ),
        Call::Status {
            ref under,
            ref after,
            limit,
            ..
        } => {
            let listing = workspace::Listing {
                under: under.as_deref(),
                after: after.as_deref(),
                limit,
            };
            let (host, record) = own()?;
            workspace::status(&host, record, listing)
        }
        Call::Exec {
            command,
            cwd,
            env,
            stdin,
            exec_id,
            tag,
            caller,
            ..
        } => {
            let (host, record) = own()?;
            let exec = crate::exec::run::Exec {
                record,
                command: command.as_deref(),
                cwd: cwd.as_deref(),
                env: &env,
                stdin: stdin.as_deref(),
                exec_id: exec_id.as_deref(),
                tag: tag.as_deref(),
                caller: caller.as_deref(),
            };
            crate::exec::run::exec(&host, &exec)
        }
        Call::ExecCancel {
            exec_id, grace_ms, ..
        } => {
            let (host, record) = own()?;
            crate::exec::cancel::call(&host, record, (exec_id.as_deref(), grace_ms))
        }
        _ => layerfs_sandbox::route::machine::dispatch::call(
            host,
            call,
            &crate::machine::drain::Drain,
        ),
    }
}
