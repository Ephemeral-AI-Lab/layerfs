//! The Sandbox side of `machine stop --force` (Sandbox has no stop call):
//! the provider crash stop of a machine and this home's Sandboxes on it,
//! each recorded, run under the machine lock through
//! [`crate::users::MACHINE`]'s `force_stop` hook.
use crate::record::{discovery, reopen, SandboxRecord};
use crate::route::direct;
use crate::status::inventory;
use crate::users::MACHINE;
use layerfs_home::disk::{self, paths};
use layerfs_home::lock::home as lock;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_machine::MachineUsers;
use layerfs_machine::{force_record, machine_refusal as refusal, machine_spec, Phases};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// `machine stop --force` of machine `name`, its machine lock held: the
/// provider crash stop and this home's Sandboxes on it, each recorded.
pub(crate) fn force_stop(home: &Path, name: &str, mut phases: Phases<'_, '_>) -> Outcome {
    let intent = Op::begin(
        "machine.stop",
        "check",
        SdkValue::map([("force", SdkValue::Bool(true))]),
    )?;
    let (spec, hosted, sandboxes) = {
        let _home = lock::take(home)?;
        let machine = force_record(home, name)?;
        let hosted = if name == layerfs_home::names::HOST_MACHINE {
            Vec::new()
        } else {
            inventory::hosted_on(home, name)?
        };
        let sandboxes = inventory::sandboxes(home)?
            .into_iter()
            .filter(|sandbox| {
                sandbox.machine() == name || hosted.iter().any(|child| sandbox.machine() == child)
            })
            .collect::<Vec<_>>();
        for sandbox in &sandboxes {
            if sandbox
                .op()
                .is_some_and(|op| op.name() == "sandbox.create" && op.owner_alive())
            {
                return Err(refused(
                    "Busy",
                    format!(
                        "Sandbox {} is still being created; no machine stop was attempted",
                        sandbox.name()
                    ),
                ));
            }
        }
        let spec = machine_spec(home, &machine)
            .map_err(|r| MACHINE.related().nameless_fix(home, name, r))?;
        for child in &hosted {
            force_record(home, child)?;
        }
        for machine in std::iter::once(name).chain(hosted.iter().map(String::as_str)) {
            update(home, machine, |record| record.with_op(&intent))?;
        }
        (spec, hosted, sandboxes)
    };
    if let Err(stopped) = phases.checkpoint("check", name) {
        let _home = lock::take(home)?;
        let at = disk::now_ms();
        for machine in std::iter::once(name).chain(hosted.iter().map(String::as_str)) {
            update(home, machine, |record| {
                record.with_last_op(&intent, "stopped", at)
            })?;
        }
        return Err(stopped);
    }
    let intent = intent.at("stop");
    {
        let _home = lock::take(home)?;
        for machine in std::iter::once(name).chain(hosted.iter().map(String::as_str)) {
            update(home, machine, |record| record.with_op(&intent))?;
        }
    }
    phases.begin("stop");
    let mut unknown = Vec::new();
    let mut stopped = Vec::new();
    let mut skipped = Vec::new();
    let mut native_attempt = None;
    let mut provider_attempted = false;
    let attempted = (|| -> Result<()> {
        // no provider holds the machine (`native`): no VM to stop, so each
        // Sandbox's runtime on the host's own OS is stopped from here
        if !spec.kind.provided() {
            let mut first_refusal = None;
            for sandbox in &sandboxes {
                // A refusal before the signal leaves this runtime as it was,
                // so the stop goes on to the next Sandbox: only a sent stop
                // makes an outcome uncertain.
                let runtime = match native_runtime(home, sandbox) {
                    Ok(runtime) => runtime,
                    Err(refusal) => {
                        skipped.push(sandbox.name().to_owned());
                        first_refusal.get_or_insert(refusal);
                        continue;
                    }
                };
                match runtime {
                    // Nothing ever ran: nothing is stopped or recorded.
                    Native::NeverStarted => continue,
                    Native::Stopped => {}
                    Native::Stop(environment, daemons) => {
                        // its running commands are each marked and cancelled
                        // first (D-10), as a forced close does, so they answer
                        // `cancelled`, not the exit of the runtime's kill
                        if let Err(refusal) = settle(home, sandbox) {
                            skipped.push(sandbox.name().to_owned());
                            first_refusal.get_or_insert(refusal);
                            continue;
                        }
                        native_attempt = Some(sandbox);
                        // records layout 4: each Store's daemon, then the
                        // environment
                        for mut daemon in daemons {
                            daemon
                                .stop(0)
                                .map_err(crate::route::daemon::refusal::wire)?;
                        }
                        if let Some(mut environment) = environment {
                            environment
                                .stop(0)
                                .map_err(crate::route::daemon::refusal::wire)?;
                        }
                    }
                }
                mark(home, sandbox, true)?;
                native_attempt = None;
                stopped.push(sandbox.name().to_owned());
                unknown.extend(workspaces(home, sandbox)?);
            }
            if let Some(refusal) = first_refusal {
                return Err(refusal);
            }
        } else {
            let outcome =
                phases.run_alive("stop", || layerfs_machine::platform::stop_force(&spec))?;
            provider_attempted = true;
            outcome.map_err(refusal)?;
            for sandbox in &sandboxes {
                mark(home, sandbox, true)?;
                stopped.push(sandbox.name().to_owned());
                let observed = workspaces(home, sandbox)?;
                if observed.is_empty() {
                    unknown.push(format!("{}:*", sandbox.name()));
                } else {
                    unknown.extend(observed);
                }
            }
        }
        Ok(())
    })();
    if let Err(mut error) = attempted {
        // Native Sandboxes are recorded one by one as they stop, so only the
        // one being signalled is uncertain; a provider stop covers them all.
        let uncertain = match spec.kind.provided() {
            false => native_attempt.is_some(),
            true => (provider_attempted && error.code != "Unsupported") || !stopped.is_empty(),
        };
        // Recording the outcome must not replace the stop's own refusal: a
        // failure here is reported beside it.
        let mut custody = Vec::new();
        let mut keep = |result: Result<()>| {
            if let Err(failure) = result {
                custody.push(SdkValue::text(format!(
                    "{}: {}",
                    failure.code, failure.message
                )));
            }
        };
        keep((|| {
            let _home = lock::take(home)?;
            for machine in std::iter::once(name).chain(hosted.iter().map(String::as_str)) {
                update(home, machine, |record| {
                    if uncertain {
                        record.with_op(&intent.clone().as_uncertain().unowned())
                    } else {
                        record.without_op()
                    }
                })?;
            }
            Ok(())
        })());
        // A multi-container provider stop may have completed only part of its work.
        // Keep that uncertainty distinct from both a running or a confirmed gone runtime.
        if spec.kind.provided() && error.code != "Unsupported" {
            for sandbox in &sandboxes {
                if !stopped.iter().any(|name| name == sandbox.name()) {
                    keep(mark(home, sandbox, false));
                }
            }
        } else if let Some(sandbox) = native_attempt {
            if !stopped.iter().any(|name| name == sandbox.name()) {
                keep(mark(home, sandbox, false));
            }
        }
        for (key, list) in [
            ("stopped_sandboxes", stopped),
            ("refused_sandboxes", skipped),
        ] {
            error.detail = disk::with_field(
                error.detail,
                key,
                SdkValue::List(list.into_iter().map(SdkValue::Text).collect()),
            );
        }
        error.detail = disk::with_field(
            error.detail,
            "unknown",
            SdkValue::List(unknown.into_iter().map(SdkValue::Text).collect()),
        );
        if !custody.is_empty() {
            error.detail =
                disk::with_field(error.detail, "custody_errors", SdkValue::List(custody));
        }
        return Err(error);
    }
    {
        let _home = lock::take(home)?;
        for machine in std::iter::once(name).chain(hosted.iter().map(String::as_str)) {
            match std::fs::remove_file(paths::worker_record(home, machine)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(error)),
            }
            update(home, machine, |record| {
                // The recorded stop applies to local and provider machines.
                let state = "stopped";
                // a worker that was outdated or did not answer is gone with it
                (record.without_op().with("state", SdkValue::text(state))).mended()
            })?;
        }
    }
    // no probe: it could contact the worker just stopped
    phases.end();
    let done = layerfs_machine::done(name, Some("stopped"));
    Ok(layerfs_machine::with_stopped(
        done, true, &stopped, &unknown,
    ))
}

/// Record an observed terminal fact, retaining runtime files and exact identity.
fn mark(home: &Path, sandbox: &SandboxRecord, stopped: bool) -> Result<()> {
    let _home = lock::take(home)?;
    let _sandbox = crate::record::lock(home, sandbox.name())?;
    if let Some(now) = inventory::sandbox(home, sandbox.name())? {
        if now.to_record().get("runtime_id") != sandbox.to_record().get("runtime_id") {
            return Err(refused(
                "Unknown",
                "the Sandbox runtime identity changed during the stop; its new record was retained",
            ));
        }
        now.with_machine_stop(stopped).write(home)?;
    }
    if stopped {
        direct::release(home, sandbox);
    }
    Ok(())
}

/// What a forced stop finds for one Sandbox on a machine no provider holds
/// (`native`), whose Sandboxes run on the host's own OS: only this home's
/// recorded runtime processes stop.
enum Native {
    /// Its recorded environment (when still running) and Store daemons
    /// (records layout 4: those still running), each reopened by its exact
    /// recorded identity for the stop; nothing sent yet.
    Stop(Option<Box<crate::Sandbox>>, Vec<crate::Daemon>),
    /// Its runtime is already stopped.
    Stopped,
    /// It never started (no id and no runtime record).
    NeverStarted,
}

/// The Sandbox's recorded native runtime, reopened for a stop without sending
/// anything, or why there is nothing to stop.
fn native_runtime(home: &Path, sandbox: &SandboxRecord) -> Result<Native> {
    if sandbox.machine_stopped() {
        return Ok(Native::Stopped);
    }
    let host = crate::lifecycle::force_remove::local_host(home, sandbox.name())?;
    let Some(daemon) = discovery::started(&sandbox.dir(home))? else {
        if sandbox.id().is_some() {
            return Err(refused(
                "Unavailable",
                format!(
                    "Sandbox {} has no recorded native runtime; its stop cannot be confirmed",
                    sandbox.name()
                ),
            ));
        }
        if sandbox.op().is_some_and(|op| op.owner_alive()) {
            sandbox.free()?;
        }
        return Ok(Native::NeverStarted);
    };
    let environment = reopen::recorded(&host, sandbox.name(), &daemon)?.for_stop()?;
    // each daemon's identity is checked before anything is signalled: one
    // whose recorded process is another refuses this Sandbox's stop
    let directory = sandbox.dir(home);
    let mut daemons = Vec::new();
    for store in discovery::daemon_stores(&directory)? {
        let Some(recorded) = discovery::daemon_record(&directory, &store)? else {
            continue;
        };
        if let Some(live) = reopen::recorded_daemon(&host, sandbox.name(), &recorded)?.for_stop()? {
            daemons.push(live);
        }
    }
    Ok(match (environment, daemons.is_empty()) {
        (None, true) => Native::Stopped,
        (environment, _) => Native::Stop(environment, daemons),
    })
}

/// Cancels each running command of native Sandbox `sandbox` before its
/// runtime stops (`exec::cancel::settle` with `force`); stale records are
/// ended and logged. A refusal still precedes the stop's signal.
fn settle(home: &Path, sandbox: &SandboxRecord) -> Result<()> {
    let unreached = &mut crate::exec::settle::unreached;
    crate::exec::settle::settle(&sandbox.dir(home), sandbox.name(), None, true, unreached)
}

/// These are lost/unknown uncommitted frontiers, never manufactured commits.
fn workspaces(home: &Path, sandbox: &SandboxRecord) -> Result<Vec<String>> {
    let mut workspaces = Vec::new();
    for (path, record) in discovery::workspaces(&sandbox.dir(home))? {
        let fallback = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown");
        let value = record.name().or_else(|| record.path()).unwrap_or(fallback);
        workspaces.push(format!("{}:{value}", sandbox.name()));
    }
    Ok(workspaces)
}

fn update(
    home: &Path,
    name: &str,
    change: impl FnOnce(MachineRecord) -> MachineRecord,
) -> Result<()> {
    change(MachineRecord::of(home, name)?).write(home)
}

/// Settles `machine_stop_unknown` Sandboxes on machine `name` (and any hosted
/// child machines) on the next write call that reaches `name`, aligned with
/// `force_stop` settlement: provider `Stopped`/`Missing` (or ended native
/// processes) marks each unchanged-runtime Sandbox `machine_stopped: true`,
/// while a still-running machine leaves them as they are. The provider is
/// asked with no lock held, so the machine records are written only if
/// they did not change since they were read (else `Conflict`, nothing
/// written: a `machine start` that finished meanwhile stays `running`),
/// and the Sandboxes are marked only then (B2). A Sandbox whose `runtime_id`
/// changed since it was read (it was started again) is left as it is; a mark
/// that fails is the call's (S4).
pub(crate) fn settle_unknown(home: &Path, name: &str) -> Result<()> {
    use std::time::{Duration, Instant};
    const CHECK: Duration = Duration::from_secs(10);

    let hosted = if name == layerfs_home::names::HOST_MACHINE {
        Vec::new()
    } else {
        inventory::hosted_on(home, name)?
    };
    let matches = |machine: &str| machine == name || hosted.iter().any(|child| child == machine);
    let unknown: Vec<SandboxRecord> = inventory::sandboxes(home)?
        .into_iter()
        .filter(|sandbox| sandbox.machine_stop_unknown() && matches(sandbox.machine()))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let Some(machine) = MachineRecord::read(home, name)? else {
        return Ok(());
    };
    if machine.op().is_some_and(|op| op.owner_alive()) {
        return Ok(());
    }
    let targets: Vec<&str> = std::iter::once(name)
        .chain(hosted.iter().map(String::as_str))
        .collect();
    let mut probed = Vec::with_capacity(targets.len());
    for target in &targets {
        probed.push(MachineRecord::read(home, target)?.map(|record| record.to_record().clone()));
    }
    let Ok(spec) = machine_spec(home, &machine) else {
        return Ok(());
    };
    if !spec.kind.provided() {
        for sandbox in &unknown {
            if matches!(
                native_runtime(home, sandbox),
                Ok(Native::Stopped | Native::NeverStarted)
            ) && runtime_unchanged(home, sandbox)?
            {
                mark(home, sandbox, true)?;
            }
        }
        return Ok(());
    }
    let Ok(status) = layerfs_machine::platform::provider_within(&spec, Instant::now() + CHECK)
    else {
        return Ok(());
    };
    if !matches!(
        status.state,
        layerfs_machine::platform::State::Stopped | layerfs_machine::platform::State::Missing
    ) {
        return Ok(());
    }
    let _home = lock::take(home)?;
    for (target, probed) in targets.iter().zip(&probed) {
        let current = MachineRecord::read(home, target)?;
        if current.as_ref().map(|record| record.to_record()) != probed.as_ref() {
            return Err(refused(
                "Conflict",
                format!(
                    "machine {target} changed while its provider was asked; \
                     its Sandboxes keep their unknown machine stop"
                ),
            ));
        }
    }
    for target in &targets {
        if let Some(current) = MachineRecord::read(home, target)? {
            if current.op().is_some_and(|op| op.owner_alive()) {
                continue;
            }
            if current.recorded_state() == Some("running") {
                current
                    .with("state", SdkValue::text("stopped"))
                    .mended()
                    .write(home)?;
            }
        }
    }
    for sandbox in &unknown {
        if runtime_unchanged(home, sandbox)? {
            mark(home, sandbox, true)?;
        }
    }
    Ok(())
}

/// Whether `sandbox`'s record still names the runtime it was read with (a
/// gone record counts as unchanged: [`mark`] writes nothing for it).
fn runtime_unchanged(home: &Path, sandbox: &SandboxRecord) -> Result<bool> {
    Ok(inventory::sandbox(home, sandbox.name())?.is_none_or(|now| {
        now.to_record().get("runtime_id") == sandbox.to_record().get("runtime_id")
    }))
}
