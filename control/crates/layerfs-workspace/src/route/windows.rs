//! Windows has no Unix machine or host worker. The control client owns the
//! connection to a native Windows daemon and every confirmed attachment.
#[path = "windows/authority.rs"]
mod authority;
#[path = "windows/custody.rs"]
mod custody;
pub use custody::WindowsCalls;
#[path = "windows/owner.rs"]
mod owner;
#[path = "windows/session.rs"]
mod session;
pub use super::request::{
    default_name, CommitRequest, MountRequest, Mounted, StatusRequest, UnmountRequest,
};
pub use session::WindowsNfsSession;

use self::authority::Controller;
use crate::machine::values;
use layerfs_history::{CommitAttempt, CommitOutcome};
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, with_next, Outcome};
use layerfs_protocol::daemon::{CommitControl, ControlCode, WindowsCommit, WindowsNfsStep};
use layerfs_protocol::sdk::{hex, SdkValue};
use layerfs_sandbox::route::daemon::refusal::failure;
use layerfs_sandbox::OperationCause;

/// Bind a named Branch once. The acknowledgement is only an export offer.
/// Keep the private path in the controller and off argv and logs.
pub fn mount(source: &str, project: &str, branch: &str, writable: bool) -> Outcome {
    let who = Controller::read(source)?;
    let project = ProjectRef::parse(project)?;
    who.unbound(project.store.as_str())?;
    if branch == "main" {
        return Err(refused(
            "InvalidInput",
            "mount an existing task Branch forked from the published main line",
        ));
    }
    who.run(|api| {
        let bound = api
            .bind_named(who.id, project.project.as_str(), branch)
            .map_err(|error| match &error.cause {
                OperationCause::Unexpected(layerfs_protocol::daemon::Reply::SdkRefused(why)) => {
                    why.clone()
                }
                _ => failure(error),
            })?;
        let token = bound.token;
        let read_only = !writable;
        let held = |problem| {
            let why = with_next(problem, "workspace", SdkValue::text(who.handle()));
            with_next(why, "namespace", SdkValue::Int(token.namespace))
        };
        let export = api
            .windows_nfs(token, WindowsNfsStep::Unc { read_only })
            .map_err(failure)
            .map_err(held)?;
        let invalid = || {
            held(refused(
                "Unavailable",
                "the bound Workspace returned an invalid UNC offer",
            ))
        };
        let root = export.unc_root().map_err(|_| invalid())?;
        let endpoint = export.endpoint.as_ref().ok_or_else(invalid)?;
        let snapshot = bound.binding;
        let base = hex(snapshot.branch.base_layer.as_slice());
        let head = snapshot
            .branch
            .head_commit
            .map(|id| hex(id.as_slice()))
            .unwrap_or_else(|| base.clone());
        Ok(SdkValue::map([
            ("workspace", SdkValue::text(who.handle())),
            ("id", SdkValue::text(hex(&who.id.to_bytes()))),
            ("namespace", SdkValue::Int(token.namespace)),
            ("mount", SdkValue::text(export.mount.to_string())),
            ("outcome", SdkValue::text("offered")),
            ("read_only", SdkValue::Bool(read_only)),
            ("branch", SdkValue::text(branch)),
            ("commit", SdkValue::text(head)),
            ("base_layer", SdkValue::text(base)),
            (
                "root",
                SdkValue::text(hex(snapshot.effective_root.as_bytes())),
            ),
            ("path", SdkValue::text(root)),
            ("port", SdkValue::Int(i64::from(endpoint.port))),
        ]))
    })
}

/// Observe the exact binding. Optional UMNT counts identify no particular
/// writer or file and cannot establish quiescence.
pub fn status(source: &str, ws: &str, observe_unc: bool) -> Outcome {
    let who = Controller::read(source)?;
    let token = who.binding(ws)?;
    let observe = observe_unc.then(|| who.mount()).transpose()?;
    who.run(|api| {
        let status = api.status(token).map_err(failure)?;
        let count = match observe {
            Some(id) => api
                .windows_nfs(token, WindowsNfsStep::ObserveUnc(id))
                .map_err(failure)?
                .unmount_replies
                .map(|n| n.to_string()),
            None => None,
        };
        let summary = values::status(&status, None);
        let value = |key| summary.get(key).cloned().unwrap_or_default();
        let branch = status.binding.branch;
        let head = branch
            .head_commit
            .map(|id| hex(id.as_slice()))
            .unwrap_or_else(|| hex(branch.base_layer.as_slice()));
        Ok(SdkValue::map([
            ("workspace", SdkValue::text(ws)),
            ("namespace", SdkValue::Int(token.namespace)),
            ("branch", SdkValue::text(branch.name.as_str())),
            ("commit", SdkValue::text(head)),
            ("activity", value("activity")),
            ("overlay", value("overlay")),
            ("umnt_replies", SdkValue::opt_text(count)),
        ]))
    })
}

/// Commit never declares client closure or detaches. An active UNC export
/// requires explicit preparation of every writer. Without that request the
/// daemon still refuses a live Commit with Busy.
pub fn commit(source: &str, ws: &str, message: Option<&str>, caller: Option<&str>) -> Outcome {
    commit_once(source, ws, message, caller, None)
}

/// Submit one Commit with the same attempt identity on both Windows paths.
/// A lost answer is a reason to query the Store, never to send again.
pub fn commit_attempt(
    events: &mut Events<'_>,
    source: &str,
    ws: &str,
    message: Option<&str>,
    caller: Option<&str>,
    attempt: Option<&str>,
) -> Outcome {
    let attempt = match attempt {
        Some(value) => layerfs_protocol::sdk::commit_attempt(value)
            .ok_or_else(|| refused("InvalidInput", "attempt must be 32 hexadecimal digits"))?,
        None => {
            let random = layerfs_home::record::token::random()?;
            CommitAttempt::from_slice(&random[..16]).expect("16 random bytes")
        }
    };
    let id = SdkValue::text(hex(attempt.as_slice()));
    events.phase("commit", None, None, vec![("attempt", id.clone())]);
    let result = commit_once(source, ws, message, caller, Some(attempt)).map_err(|mut why| {
        if why.code == "Unknown" || why.detail.get_bool("attempted") {
            why.detail = layerfs_home::disk::with_field(why.detail, "attempt", id.clone());
            why = with_next(why, "attempt", id.clone());
        }
        why
    })?;
    Ok(layerfs_home::disk::with_field(result, "attempt", id))
}

fn commit_once(
    source: &str,
    ws: &str,
    message: Option<&str>,
    caller: Option<&str>,
    attempt: Option<CommitAttempt>,
) -> Outcome {
    let (who, files) = Controller::for_commit(source)?;
    let token = who.binding(ws)?;
    who.run(|api| {
        let branch = api.status(token).map_err(failure)?.binding.branch;
        let control = CommitControl {
            token,
            force: false,
            expected: None,
            message: message.map(str::to_owned),
            caller: caller.map(str::to_owned),
        };
        let reply = match files {
            Some(files) => api.commit_unc(WindowsCommit {
                control,
                attempt,
                mount: who.mount()?,
                files,
            }),
            None => api
                .commit_attempt(control, attempt, None)
                .map(|(reply, _)| reply),
        }
        .map_err(|error| {
            let remote = match &error.cause {
                OperationCause::Remote(why) => Some((
                    why.code,
                    matches!(why.phase.as_str(), "resolve" | "admission"),
                    why.published.clone(),
                )),
                _ => None,
            };
            let mut why = failure(error);
            if let Some((code, prior, publication)) = remote {
                match code {
                    ControlCode::Invalid => why.code = "InvalidInput".into(),
                    ControlCode::Unknown => {
                        why = with_next(why, "outcome", SdkValue::text("unknown"))
                    }
                    _ => (),
                }
                if let Some(known) = publication {
                    let (outcome, id) = match known {
                        CommitOutcome::Committed { record, .. } => ("committed", Some(record.id)),
                        CommitOutcome::UpToDate { head, .. } => ("unchanged", head),
                    };
                    let (state, commit) = if prior {
                        ("previous_publication", "previous_commit")
                    } else {
                        ("publication", "commit")
                    };
                    why = with_next(why, state, SdkValue::text(outcome));
                    why = with_next(
                        why,
                        commit,
                        SdkValue::opt_text(id.map(|id| hex(id.as_slice()))),
                    );
                }
            }
            why
        })?;
        let answer = values::commit(&reply)?;
        let answer = layerfs_home::disk::with_field(
            answer,
            "baseLayer",
            SdkValue::text(hex(branch.base_layer.as_slice())),
        );
        Ok(layerfs_home::disk::with_field(
            answer,
            "branch",
            SdkValue::text(branch.name.as_str()),
        ))
    })
}

/// Confirming verified Windows closure drains just the named attachment.
/// Only a separate normal unmount of that closed generation destroys edits.
/// No Windows operation here deletes a backing file by its pathname.
pub fn unmount(source: &str, ws: &str, confirm_unc_closed: bool) -> Outcome {
    let who = Controller::read(source)?;
    let token = who.binding(ws)?;
    let id = who.mount()?;
    who.run(|api| {
        let step = if confirm_unc_closed {
            WindowsNfsStep::ClosedUnc(id)
        } else {
            WindowsNfsStep::UnmountUnc(id)
        };
        let ended = api
            .windows_nfs(token, step)
            .map_err(|error| match &error.cause {
                OperationCause::Remote(why)
                    if why.code == ControlCode::Busy && why.phase == "windows:dirty" =>
                {
                    refused(
                        "Dirty",
                        "uncommitted changes remain in this Windows Workspace",
                    )
                }
                OperationCause::Remote(why) if why.code == ControlCode::Invalid => {
                    let mut answer = failure(error);
                    answer.code = "InvalidInput".into();
                    answer
                }
                _ => failure(error),
            })?;
        if confirm_unc_closed {
            return Ok(SdkValue::map([
                ("outcome", SdkValue::text("export_closed")),
                ("unmounted", SdkValue::Bool(false)),
                ("cleanup", SdkValue::Null),
            ]));
        }
        Ok(SdkValue::map([
            ("outcome", SdkValue::text("unmounted")),
            ("unmounted", SdkValue::Bool(true)),
            (
                "cleanup",
                SdkValue::text(if ended.cleaned {
                    "CLEANED"
                } else {
                    "NOT_CLEANED"
                }),
            ),
        ]))
    })
}

/// One explicit same-directory rename under the authenticated Windows mount.
pub fn rename(source: &str, ws: &str, path: &str, name: &str) -> Outcome {
    let who = Controller::read(source)?;
    let token = who.binding(ws)?;
    let mount = who.mount()?;
    who.run(|api| {
        if path.as_bytes().get(1) == Some(&b':') {
            use std::path::Path;
            // Preserve the exact spelling, including invalid dot components.
            // Do not normalize a caller-selected path or expose a UNC root.
            let expanded;
            let to = match path.rsplit_once('\\') {
                Some((parent, _)) if !name.contains(['\\', '/', ':']) => {
                    expanded = format!("{parent}\\{name}");
                    &expanded
                }
                _ => name,
            };
            api.rename_unc_paths(token, mount, Path::new(path), Path::new(to))?;
        } else {
            api.rename_unc_sibling(token, mount, path, name)?;
        }
        Ok(SdkValue::map([("outcome", SdkValue::text("renamed"))]))
    })
}
