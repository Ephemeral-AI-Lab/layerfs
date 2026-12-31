//! `workspace.cancel` (compute-plane 2.0 §5.1): the call on the side that
//! runs the Workspace ([`call`]) and the cancel of one or every command
//! recorded for a Workspace ([`every`]). One command's cancel, a stale
//! record's end and what close and unmount do with running commands are
//! the Sandbox's (`layerfs_sandbox::exec::settle`).
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::settle::{cancel, grace, Outcome, GRACE_MS};
use layerfs_sandbox::record::exec;
use std::path::Path;
use std::time::Duration;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// `workspace.cancel(ws, { exec })` on the side that runs the Workspace at
/// `path`: the command `exec_id` names, or with none every command recorded for the
/// Workspace, is cancelled, and the answer is `{ commands: [{ exec,
/// outcome, signal }] }`. A Workspace that is not mounted is refused
/// `NotMounted`.
pub fn call(
    host: &layerfs_sandbox::route::machine::Host,
    path: Option<&str>,
    (exec_id, grace_ms): (Option<&str>, Option<i64>),
) -> layerfs_home::reply::outcome::Outcome {
    call_recorded(host, path, None, (exec_id, grace_ms))
}

/// [`call`] with the already-read Workspace record, avoiding a second scan.
pub fn call_recorded(
    host: &layerfs_sandbox::route::machine::Host,
    path: Option<&str>,
    record: Option<&layerfs_sandbox::record::WorkspaceRecord>,
    (exec_id, grace_ms): (Option<&str>, Option<i64>),
) -> layerfs_home::reply::outcome::Outcome {
    let id = exec_id.map(ExecId::parse).transpose()?;
    grace(grace_ms)?;
    let state = layerfs_sandbox::lifecycle::registry::sandbox(host)?;
    let path = layerfs_home::reply::values::required(path, "path")?;
    let token = match record {
        Some(record) => state.token_of_record(record)?,
        None => state.token(path)?,
    };
    let workspace = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let commands = every(&state.directory, &state.id, &workspace, id.as_ref())?;
    Ok(listed_answer(&commands))
}

/// Cancels, in Sandbox `sandbox`'s folder `dir`, command `id` of Workspace
/// `workspace` or with none every command recorded for it, each once with
/// the default grace: each command's id and outcome, in record order.
pub fn every(
    dir: &Path,
    sandbox: &str,
    workspace: &str,
    id: Option<&ExecId>,
) -> Result<Vec<(String, Outcome)>> {
    let grace = Duration::from_millis(GRACE_MS as u64);
    if let Some(id) = id {
        let file = exec::file(dir, workspace, id.as_str());
        let outcome = cancel(dir, sandbox, &file, grace)?;
        return Ok(vec![(id.to_string(), outcome)]);
    }
    let mut commands = Vec::new();
    for (file, found) in exec::listed(dir, Some(workspace))? {
        commands.push((found.id.clone(), cancel(dir, sandbox, &file, grace)?));
    }
    Ok(commands)
}

/// `{ commands: [{ exec, outcome, signal }] }`.
pub fn listed_answer(commands: &[(String, Outcome)]) -> SdkValue {
    let rows = (commands.iter())
        .map(|(id, outcome)| {
            SdkValue::map([
                ("exec", SdkValue::text(id)),
                ("outcome", SdkValue::text(outcome.word())),
                ("signal", SdkValue::opt_text(outcome.signal())),
            ])
        })
        .collect();
    SdkValue::map([("commands", SdkValue::List(rows))])
}
