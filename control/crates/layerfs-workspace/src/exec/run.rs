//! Commands in a mounted Workspace, run by the Sandbox runtime owner.
//!
//! `exec` runs `bash -c <command>` as the Sandbox's command identity in the
//! Workspace directory and returns the exit code and output when it ends; the
//! daemon is not involved. A local Sandbox
//! (`layerfs_sandbox::Sandbox::Process`) runs the same commands as
//! processes of this kernel. Each command has an exec id, a stop handle and,
//! on the side that keeps its Workspace's record, a record while it runs
//! (`super::record`), through which another process cancels it.
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::live::{Queue, Tee};
use layerfs_sandbox::exec::output::{Place, Spool};
use layerfs_sandbox::lifecycle::registry::{sandbox, SandboxState};
use layerfs_sandbox::record::exec::{ExecRecord, Running};
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::{ExecExit, ExecSlot, Stop};

/// One exec as a host operation carries it.
#[derive(Clone, Debug, Default)]
pub struct Exec<'a> {
    /// The Workspace's path (or name).
    pub path: Option<&'a str>,
    /// The directory a caller that keeps the Workspace's record checked
    /// (#535 G4).
    pub directory: Option<&'a str>,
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
    /// The Workspace's id, from a caller that keeps its record and the
    /// command's (#535 G4): no record is kept on this side.
    pub workspace: Option<&'a str>,
    /// The log tag of the call that asked for it, for the command's record.
    pub tag: Option<&'a str>,
    /// The caller of the call that asked for it, for the command's record.
    pub caller: Option<&'a str>,
    /// Whether its output goes to its caller while it runs (#1193): the
    /// call asked for `stream` or gave a front end's output functions.
    pub live: bool,
}

/// One command to its end: exit code, and stdout and stderr each in its
/// spool behind its tee. A stream past the inline window spills to its
/// file at `place`; with `live`, the queue a live exec's output goes to
/// its caller by, each stream is passed on there too while it runs
/// (`layerfs_sandbox::exec::live`). Its home is the Sandbox's scratch
/// directory, since the command identity has no account there, named as
/// the command sees it; the caller's variables come after it, so a `HOME`
/// of theirs wins. While this thread's steps are timed, so are the
/// runtime's (`layerfs_sandbox::trace`), and `command` is the whole run.
fn run(
    state: &SandboxState,
    (directory, place): (&str, Option<&Place>),
    (arguments, env, stdin): (Vec<String>, &[String], Option<&[u8]>),
    slot: ExecSlot<'_>,
    live: Option<Queue>,
) -> Result<(ExecExit, Tee, Tee), SdkRefusal> {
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
    let mut stdout = Tee::new(Spool::at(place, "stdout"), "stdout", live.clone());
    let mut stderr = Tee::new(Spool::at(place, "stderr"), "stderr", live);
    let ran = layerfs_sandbox::backend::select::run(
        (&state.id, runtime),
        state.identity,
        (arguments, environment, stdin.map(<[u8]>::to_vec)),
        directory,
        slot,
        (&mut stdout, &mut stderr),
    );
    if stepped {
        for (name, took) in layerfs_sandbox::trace::take() {
            layerfs_home::log::trace::step_of(name, took);
        }
    }
    layerfs_home::log::trace::step("command");
    Ok((ran?, stdout, stderr))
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
/// `path` (a `directory` a caller checked, and the `command`).
///
/// Its result is `exit_code`, `cancelled` (a cancel ended it: exit code
/// 128 + the signal), `output_held` (a descendant still held stdout or stderr
/// past the post-exit drain limit), the streams (`crate::output::fields`: each inline,
/// or null with its tail and file once past 1 MiB, both sizes), then
/// `exec`, `stop` (`cgroup` or `group`, how a cancel ends it) and
/// `duration_ms`. A `directory` from a caller that keeps the Workspace's
/// record (#535 G4) is the one the command runs in; that caller keeps the
/// command's record too. A live exec whose request carries its relay's
/// queue (`Host::started`) sends its output there as `{ stream, bytes }`
/// events while it runs and the rest once the record ended, and says so
/// with `live: true`, which no answer shows: nothing is sent again after it.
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
    // a caller that reaches the Sandbox's daemon directly keeps its
    // Workspace records and sends the directory it checked there (#535 G4)
    let (directory, workspace) = match (exec.directory, exec.workspace) {
        (Some(directory), Some(workspace)) => (directory.to_owned(), workspace.to_owned()),
        _ => (
            state.directory(path)?,
            layerfs_protocol::sdk::hex(&state.token(path)?.workspace.to_bytes()),
        ),
    };
    let start = start_folder(&directory, exec.cwd)?;
    // a Sandbox with no runtime is refused before any record is made
    let runtime = state.runtime()?;
    let place = layerfs_sandbox::exec::output::folder(
        &layerfs_sandbox::backend::select::scratch(runtime),
        &workspace,
    )
    .map(|folder| Place {
        folder,
        exec: id.to_string(),
    });
    let running = match exec.workspace {
        Some(_) => None,
        None => {
            let named = layerfs_sandbox::record::discovery::workspaces(&state.directory)?
                .into_iter()
                .find(|(_, record)| record.path() == Some(directory.as_str()))
                .and_then(|(_, record)| record.name().map(str::to_owned));
            // its stop handle is recorded once the command runs in it
            let record = ExecRecord::new(&id, &workspace, (&directory, named.as_deref()))
                .started_by(exec.tag, exec.caller, command);
            let unreached = &mut layerfs_sandbox::exec::settle::unreached;
            Some(Running::start(
                &state.directory,
                &state.id,
                &record,
                unreached,
            )?)
        }
    };
    let mut handle: Option<Stop> = None;
    let started = host.started.clone();
    let live = started.clone().filter(|_| exec.live);
    let mut spawned = |stop: &Stop| {
        handle = Some(stop.clone());
        // a caller that keeps the record records the handle now
        if let (Some(started), Some(_)) = (&started, exec.workspace) {
            let stop = layerfs_sandbox::record::exec::stop_value(stop);
            let _ = started.send(SdkValue::map([(
                "exec_started",
                SdkValue::map([("stop", stop)]),
            )]));
        }
        running
            .as_ref()
            .map_or(Ok(()), |running| running.spawned(stop))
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
        live,
    );
    let output_held = ran.as_ref().is_ok_and(|(exit, _, _)| exit.output_held);
    let live_descendants = handle
        .as_ref()
        .is_some_and(|stop| layerfs_sandbox::cancel::running(stop).unwrap_or(true));
    let detached = output_held || live_descendants;
    let cancelled = match running {
        Some(running) => running.finish(detached)?,
        None => false,
    };
    layerfs_home::log::trace::step("exec_record_end");
    let (exit, stdout, stderr) = ran?;
    let took = i64::try_from(begun.elapsed().as_millis()).unwrap_or(i64::MAX);
    // a live exec's output that did not go out while it ran goes now, each
    // stream in order after its live pieces
    let live = stdout.live() && stderr.live();
    let stdout = stdout.finish().map_err(failed)?;
    let stderr = stderr.finish().map_err(failed)?;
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
    result.push(("duration_ms", SdkValue::Int(took)));
    if live {
        result.push(("live", SdkValue::Bool(true)));
    }
    Ok(SdkValue::Map(
        result
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ))
}
