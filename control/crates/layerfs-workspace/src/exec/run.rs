//! Commands in a mounted Workspace, run by the Sandbox runtime owner.
//!
//! `exec` runs `bash -c <command>` as the Sandbox's command identity in the
//! Workspace directory and returns the exit code and output when it ends; the
//! daemon is consulted at admission only. A local Sandbox
//! (`layerfs_sandbox::Sandbox::Process`) runs the same commands as
//! processes of this kernel. Each command has an exec id, a stop handle and,
//! on the side that keeps its Workspace's record, a record while it runs
//! (`super::record`), through which another process cancels it.
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::output::{Place, Spool};
use layerfs_sandbox::lifecycle::registry::{sandbox, SandboxState, SESSION_END};
use layerfs_sandbox::record::exec::{ExecRecord, Running};
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::{ExecExit, ExecSlot, Stop};

/// One exec as a host operation carries it.
#[derive(Clone, Debug, Default)]
pub struct Exec<'a> {
    /// The Workspace's path (or name).
    pub path: Option<&'a str>,
    /// The name its record gives it, for the command's record.
    pub name: Option<&'a str>,
    /// Its already-read Workspace record, avoiding a second directory scan.
    pub record: Option<&'a layerfs_sandbox::record::WorkspaceRecord>,
    /// The bash command.
    pub command: Option<&'a str>,
    /// The folder it starts in, as a path from the Workspace's root.
    pub cwd: Option<&'a str>,
    /// Its environment variables, `K=V` each.
    pub env: &'a [String],
    /// Its whole standard input; `None`: it reads `/dev/null`.
    pub stdin: Option<&'a [u8]>,
    /// Its exec id (control makes one when a caller sends none).
    pub exec_id: Option<&'a str>,
    /// The log tag of the call that asked for it, for the command's record.
    pub tag: Option<&'a str>,
    /// The caller of the call that asked for it, for the command's record.
    pub caller: Option<&'a str>,
}

/// One command to its end: exit code, stdout, stderr and its stop
/// handle's form. A stream past the inline window spills to its file at
/// `place`. Its home is the Sandbox's scratch directory, since the command
/// identity has no account there, named as the command sees it; the caller's variables come after it,
/// so a `HOME` of theirs wins. While this thread's steps are timed, so are
/// the runtime's (`layerfs_sandbox::trace`), and `command` is the
/// whole run.
fn run(
    state: &SandboxState,
    (directory, place): (&str, Option<&Place>),
    (arguments, env, stdin): (Vec<String>, &[String], Option<&[u8]>),
    slot: ExecSlot<'_>,
) -> Result<(ExecExit, Spool, Spool), SdkRefusal> {
    let runtime = state.runtime()?;
    let stepped = layerfs_home::log::trace::stepping();
    if stepped {
        layerfs_sandbox::trace::begin();
    }
    let mut environment = vec![format!(
        "HOME={}",
        layerfs_sandbox::backend::select::home(runtime)
    )];
    environment.extend(env.iter().cloned());
    let ran = layerfs_sandbox::backend::select::run(
        (&state.id, runtime),
        state.identity,
        (arguments, environment, stdin.map(<[u8]>::to_vec)),
        (directory, place),
        slot,
    );
    if stepped {
        for (name, took) in layerfs_sandbox::trace::take() {
            layerfs_home::log::trace::step_of(name, took);
        }
    }
    layerfs_home::log::trace::step("command");
    ran
}

/// The folder a command starts in: Workspace directory `root`, or its
/// folder `cwd` (a path from the root; a leading `/` is the root's).
/// Refused `InvalidInput` for a `..`, `.` or empty component, or a NUL.
pub fn start_folder(root: &str, cwd: Option<&str>) -> Result<String, SdkRefusal> {
    let Some(cwd) = cwd else {
        return Ok(root.to_owned());
    };
    let inside = cwd.trim_start_matches('/').trim_end_matches('/');
    if inside.is_empty() {
        return Ok(root.to_owned());
    }
    if cwd.contains('\0')
        || inside
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(refused(
            "InvalidInput",
            format!("cwd is a folder of the Workspace as a path from its root, not {cwd:?}"),
        ));
    }
    Ok(format!("{}/{inside}", root.trim_end_matches('/')))
}

/// Refused `InvalidInput` unless every entry of `env` is `K=V`: a name of
/// letters, digits and `_`, not starting with a digit, and no NUL.
pub fn checked_env(env: &[String]) -> Result<(), SdkRefusal> {
    for entry in env {
        let good = entry.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }) && !entry.contains('\0');
        if !good {
            return Err(refused(
                "InvalidInput",
                format!("env is K=V with K a variable name, not {entry:?}"),
            ));
        }
    }
    Ok(())
}

/// `workspace.exec(ws, command, { cwd, env, stdin })` on the Workspace at
/// `path`.
///
/// Its result is `exit_code`, `cancelled` (a cancel ended it: exit code
/// 128 + the signal), `output_held` (a descendant still held stdout or stderr
/// past the post-exit drain limit), the streams (`crate::output::fields`: each inline,
/// or null with its tail and file once past 1 MiB, both sizes), then
/// `exec`, `stop` (`cgroup` or `group`, how a cancel ends it) and
/// `duration_ms`.
pub fn exec(host: &Host, exec: &Exec<'_>) -> Outcome {
    let begun = std::time::Instant::now();
    let state = sandbox(host)?;
    layerfs_home::log::trace::step("registry");
    let path = required(exec.path, "path")?;
    let command = required(exec.command, "command")?;
    checked_env(exec.env)?;
    let id = match exec.exec_id {
        Some(id) => ExecId::parse(id)?,
        None => ExecId::mint()?,
    };
    let token = match exec.record {
        Some(record) => state.token_of_record(record)?,
        None => state.token(path)?,
    };
    let workspace = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    // One observation of this Workspace only, never probing other Workspaces
    // and never draining a writeback mount. Keep this observation valid until
    // Running::start. A revoke must either precede the probe or see the
    // registered command.
    let binding = layerfs_sandbox::record::discovery::workspace_file(&state, token);
    let admission = layerfs_home::lock::entity::try_existing(&binding, false)?
        .ok_or_else(|| refused("Busy", "Workspace binding unavailable"))?;
    let status = layerfs_sandbox::internal::workspace(&mut *state.controls.lend()?)
        .status(token)
        .map_err(|failure| {
            if matches!(
                &failure.cause,
                layerfs_sandbox::OperationCause::Remote(r)
                    if r.code == layerfs_protocol::daemon::ControlCode::Missing
            ) {
                refused("NotMounted", format!("{}:{path} is not mounted", state.id))
            } else {
                layerfs_sandbox::route::daemon::refusal::failure(failure)
            }
        })?;
    let Some(ready) = status.kernel.and_then(|k| k.ready) else {
        return Err(refused(
            "NotMounted",
            format!("{}:{path} is not mounted", state.id),
        ));
    };
    if ready.directory != path {
        return Err(refused("StaleSandbox", "mount path mismatch"));
    }
    let directory = ready.directory;
    if let Some(cause) = status.broken {
        return Err(SdkRefusal {
            code: "Failed".to_owned(),
            message: format!("Workspace broken: {cause}"),
            detail: SdkValue::map([
                (
                    "phase",
                    SdkValue::text(layerfs_sandbox::route::daemon::refusal::BROKEN),
                ),
                ("broken", SdkValue::Bool(true)),
                ("cause", SdkValue::text(cause)),
            ]),
        });
    }
    let start = start_folder(&directory, exec.cwd)?;
    // a Sandbox with no runtime is refused before any record is made
    let runtime = state.runtime()?;
    // Reopening the Sandbox may leave an idle connection in this CLI's
    // pool. Release it before spawn so commands waiting for each other
    // cannot occupy every daemon slot. Workers keep their shared pool.
    if layerfs_store::admin::open::cache::is_one_shot() {
        let deadline = std::time::Instant::now() + SESSION_END;
        state.controls.end_idle(deadline);
    }
    let place = layerfs_sandbox::exec::output::folder(
        &layerfs_sandbox::backend::select::scratch(runtime),
        &workspace,
    )
    .map(|folder| Place {
        folder,
        exec: id.to_string(),
    });
    // its stop handle is recorded once the command runs in it
    let record = ExecRecord::new(&id, &workspace, (&directory, exec.name)).started_by(
        exec.tag,
        exec.caller,
        command,
    );
    let running = {
        // Check the closed mark, binding liveness and unmount guard under the
        // short Sandbox record lock only — never the Sandbox folder lock that
        // mounts hold. Every closing path writes the closed mark under this
        // same lock before stopping commands.
        use layerfs_sandbox::record::unmount_guard;
        Running::start_checked(&state.directory, &state.id, &record, || {
            if !admission.is_current(&binding)? {
                return Err(refused("NotMounted", path));
            }
            unmount_guard::check_token(&state, token)?;
            Ok(())
        })?
    };
    drop(admission);
    let mut handle: Option<Stop> = None;
    let mut spawned = |stop: &Stop| {
        handle = Some(stop.clone());
        running.spawned(stop)
    };
    let slot = ExecSlot {
        workspace: &workspace,
        exec: id.as_str(),
        spawned: &mut spawned,
    };
    let arguments = vec!["bash".into(), "-c".into(), command.into()];
    layerfs_home::log::trace::step("exec_record");
    let ran = run(
        &state,
        (&start, place.as_ref()),
        (arguments, exec.env, exec.stdin),
        slot,
    );
    let output_held = ran.as_ref().is_ok_and(|(exit, _, _)| exit.output_held);
    let live_descendants = handle
        .as_ref()
        .is_some_and(|stop| layerfs_sandbox::cancel::running(stop).unwrap_or(true));
    let detached = output_held || live_descendants;
    let cancelled = running.finish(detached)?;
    layerfs_home::log::trace::step("exec_record_end");
    let (exit, stdout, stderr) = ran?;
    let code = exit.code;
    let mut result = vec![
        ("exit_code", SdkValue::Int(i64::from(code))),
        ("cancelled", SdkValue::Bool(cancelled && code > 128)),
        ("output_held", SdkValue::Bool(exit.output_held)),
    ];
    if detached {
        result.push(("detached", SdkValue::Bool(true)));
    }
    result.extend(layerfs_sandbox::exec::output::fields(stdout, stderr)?);
    result.push(("exec", SdkValue::text(id.as_str())));
    result.push((
        "stop",
        SdkValue::opt_text(handle.as_ref().map(|stop| stop.form().to_owned())),
    ));
    let took = i64::try_from(begun.elapsed().as_millis()).unwrap_or(i64::MAX);
    result.push(("duration_ms", SdkValue::Int(took)));
    Ok(SdkValue::Map(
        result
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ))
}
