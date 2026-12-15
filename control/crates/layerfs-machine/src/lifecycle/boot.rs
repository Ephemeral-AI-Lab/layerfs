//! `machine.start` (#535 D11: the only call that starts a machine): it
//! dials the worker its `worker.json` records; when that worker answers its
//! secret and is this build's, nothing is touched there (`start.rs` then
//! closes only the home's records of the Sandboxes it no longer holds,
//! `Reach::Lost`). Otherwise (none
//! recorded, the machine stopped, its worker silent or of another build,
//! the VM or Docker restarted) it closes every Sandbox on the machine
//! (one root, one build, 2026-12-09: Sandboxes are ephemeral), starts the
//! machine and its worker from the bundle, waits until it is ready (a
//! readiness wait, not a retry) and replaces `worker.json`. Two processes
//! starting the same machine take turns on its `start.lock`.
//!
//! A start that has something to do records its `op` in the machine's
//! record before its first effect (call surface 2.0), moves its phase as
//! it goes (`bundle`, `image` on docker, `boot`, `worker`) and drops it
//! with the record write that ends it: `running`; broken `outdated` or
//! `not_answering` when the worker it started is not one this build may
//! use; broken `failed` when its provider refused. A lost reply keeps the
//! `op`, uncertain (unowned), and the next machine write settles it into
//! `last_op` (`machine get <m> --with live` preserves `op`). Only
//! `machine.start` starts a machine or replaces its worker; any other call
//! that needs the worker ([`running`]) is refused `Unavailable`, naming
//! that start, when the machine is stopped, its worker is not recorded,
//! does not answer, or is of another build (one-root §3.3; reads never
//! start machines, #535 P4).
use super::progress::Phases;
use super::stop::CHECK;
use crate::platform::{self as adapters, Code, HostOs, Platform, Route};
use crate::record::adapter_spec::{
    self as record, machine_of, refusal, save_running, save_unready,
};
use crate::record::machine::{MachineRecord, START};
use crate::route::{self, Endpoint};
use crate::status::state::start_fix;
use crate::{Closed, Reach, Related};
use layerfs_home::lock::home;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, shell_word, with_fix};
use layerfs_home::reply::state::{Reason, State};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// How long a call waits for another process starting the same machine.
const START_WAIT: Duration = Duration::from_secs(600);

/// The phases of a start, and of the docker machine's when it loads the
/// bundle's image for its worker container.
const PHASES: [&str; 3] = ["bundle", "boot", "worker"];
const DOCKER_PHASES: [&str; 4] = ["bundle", "image", "boot", "worker"];

/// The worker of machine `name`, when it answers its secret and is this
/// build's; `None` when the machine's calls run in this process (`native`
/// on macOS and Linux). What a call that needs the machine's worker asks
/// before it sends one. It never starts a machine (one-root §3.3): with no
/// worker recorded, or one that does not answer on a machine its provider
/// reports not running, the call is refused `Unavailable` with the fix
/// `layerfs machine start M`; a worker that runs and does not answer, or
/// answers and is of another build, is refused the same way (only
/// `machine.start` replaces it, closing the Sandboxes on the machine).
pub fn running(home: &Path, name: &str, related: Related) -> Result<Option<Endpoint>> {
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    super::settle::touch_with(home, name, Some((&mut events, "bundle")))?;
    let record = machine_of(home, name)?;
    if record.platform()?.route(HostOs::current()) == Route::InProcess {
        return Ok(None);
    }
    match answers(home, name, &record)? {
        Answer::Ready => {}
        Answer::Outdated(mismatch, noted) => {
            return Err(outdated(home, name, mismatch, related, noted))
        }
        Answer::Silent(silent) => {
            let why = silent.message.clone();
            not_running(home, name, &record, related, silent, &mut events)?;
            return Err(stopped(name, Some(&why)));
        }
        Answer::Unrecorded => return Err(stopped(name, None)),
    }
    Ok(record::worker(home, name)?.map(|endpoint| endpoint_of(&endpoint)))
}

/// A call that needs machine `name`'s worker while the machine is not
/// running (no worker recorded, or one that does not answer, `silent`, on
/// a machine its provider reports not running): `Unavailable`, the fix
/// `layerfs machine start M` (one-root §3.3: only that call starts a
/// machine; reads never do).
fn stopped(name: &str, silent: Option<&str>) -> SdkRefusal {
    let said = match silent {
        Some(why) => format!("its worker does not answer ({why})"),
        None => "no worker of it is recorded".to_owned(),
    };
    let message = format!(
        "machine {name} is not running: {said}; `layerfs machine start {}` starts it",
        shell_word(name)
    );
    with_fix(refused("Unavailable", message), start_fix(name))
}

/// Makes machine `name`'s worker answer its secret and be this build's:
/// `None` when it already did (or the machine's calls run in this
/// process), else what closing the Sandboxes on the machine did once the
/// machine and its worker were started from the bundle. With `replace`
/// (`machine.start`) a worker of another build, or one that runs and does
/// not answer, is replaced too; without it that is refused, naming the
/// start.
pub(super) fn bring_up(
    home: &Path,
    name: &str,
    related: Related,
    replace: bool,
    events: &mut Events<'_>,
) -> Result<Option<Closed>> {
    super::settle::touch_with(home, name, Some((events, "bundle")))?;
    let record = machine_of(home, name)?;
    let kind = record.platform()?;
    if kind.route(HostOs::current()) == Route::InProcess {
        return Ok(None);
    }
    match answers(home, name, &record)? {
        Answer::Ready => return Ok(None),
        Answer::Outdated(mismatch, noted) if !replace => {
            return Err(outdated(home, name, mismatch, related, noted))
        }
        _ => {}
    }
    let _start = start_lock(home, name)?;
    super::settle::touch_with(home, name, Some((events, "bundle")))?;
    // another process may have started it, or removed it, meanwhile
    let record = machine_of(home, name)?;
    match answers(home, name, &record)? {
        Answer::Ready => return Ok(None),
        Answer::Silent(silent) if !replace => {
            not_running(home, name, &record, related, silent, events)?
        }
        Answer::Outdated(mismatch, noted) if !replace => {
            return Err(outdated(home, name, mismatch, related, noted))
        }
        Answer::Silent(_) | Answer::Outdated(..) | Answer::Unrecorded => {}
    }
    start(home, name, &record, related, events)
}

/// What the recorded worker said to one hello.
enum Answer {
    /// It answered its secret and is this build's.
    Ready,
    /// No worker is recorded for the machine.
    Unrecorded,
    /// One is recorded and its hello failed: why.
    Silent(SdkRefusal),
    /// It answered and is of another build: why (a [`route::Hello::mismatch`]),
    /// and why recording that verdict failed, if it did.
    Outdated(SdkRefusal, Option<SdkRefusal>),
}

/// Whether the recorded worker answers its secret and is this build's; a
/// record that says otherwise then is put right. A worker of another build
/// is recorded broken `outdated` ([`MachineRecord::broken_as`]) and
/// answered as such: only `machine.start` replaces it.
fn answers(home: &Path, name: &str, record: &MachineRecord) -> Result<Answer> {
    let Some(recorded) = record::worker(home, name)? else {
        return Ok(Answer::Unrecorded);
    };
    let endpoint = endpoint_of(&recorded);
    let hello = match route::hello(&endpoint) {
        Ok(hello) => hello,
        Err(silent) => return Ok(Answer::Silent(silent)),
    };
    if let Some(mismatch) = hello.mismatch(&endpoint.address.to_string()) {
        let noted = {
            let _lock = home::take(home)?;
            record::update(home, name, |record| match record.reason() {
                Some(Reason::Outdated) => record,
                _ => record.broken_as(Reason::Outdated, &mismatch.message),
            })
        };
        return Ok(Answer::Outdated(mismatch, noted.err()));
    }
    if record.recorded(0) != State::Ready || record.reason().is_some() {
        let _lock = home::take(home)?;
        record::update(home, name, |record| {
            record.with("state", SdkValue::text("running")).mended()
        })?;
    }
    Ok(Answer::Ready)
}

/// A recorded worker whose hello failed (`silent`), for a call other than
/// `machine.start`: replacing it while its machine runs would close every
/// Sandbox on it, which only `machine.start` (or `machine.stop`) does. The
/// provider is asked once, of the VM alone, within [`CHECK`]: a machine it
/// reports running is recorded `broken` `not_answering` and refused
/// `Unavailable`, the fix `machine start` and the message naming how many
/// Sandboxes are on it; one it cannot say of is refused too, its doctor as
/// the fix. For a stopped, failed or missing one it answers `Ok`, and the
/// caller refuses the call as for a stopped machine (or, for a create's
/// rerun, starts it).
fn not_running(
    home: &Path,
    name: &str,
    record: &MachineRecord,
    related: Related,
    silent: SdkRefusal,
    events: &mut Events<'_>,
) -> Result<()> {
    let spec =
        record::provider_spec(home, record).map_err(|r| related.nameless_fix(home, name, r))?;
    let said = match events.run_alive("bundle", || {
        adapters::provider_within(&spec, Instant::now() + CHECK)
    })? {
        Ok(status) if status.state != adapters::State::Running => return Ok(()),
        Ok(_) => format!("it runs and its worker does not answer: {}", silent.message),
        Err(error) => {
            let message = format!(
                "machine {name}'s worker does not answer ({}) and its provider could not say \
                 whether it runs, so it is not started over it: {}",
                silent.message, error.message
            );
            let doctor = format!("layerfs machine doctor {}", shell_word(name));
            return Err(with_fix(refused("Unavailable", message), doctor));
        }
    };
    let noted = {
        let _lock = home::take(home)?;
        record::update(home, name, |record| {
            record.broken_as(Reason::NotAnswering, &said)
        })
    };
    let sandboxes = (related.sandboxes_on)(home, name).map_or(0, |on| on.len());
    let mut message = format!(
        "machine {name} {said}; `layerfs machine start {}` replaces that worker and closes every \
         Sandbox on it",
        shell_word(name)
    );
    if sandboxes > 0 {
        message.push_str(&format!("; {}", crate::status::state::count(sandboxes)));
    }
    if let Some(why) = noted.err() {
        message.push_str(&format!(
            "; its record could not be written: {}",
            why.message
        ));
    }
    message.push_str(&format!(
        "; `layerfs machine doctor {}` says why",
        shell_word(name)
    ));
    // no runnable `fix` (review F5): the message names the start
    Err(refused("Unavailable", message))
}

/// `mismatch` (a worker of another build) as a call that needs the worker
/// refuses it ([`route::other_build`]): its message names `machine start`
/// with the CLI meant, which replaces the worker and closes the Sandboxes
/// on the machine; it carries no runnable `fix` (review F5).
fn outdated(
    _home: &Path,
    name: &str,
    mismatch: SdkRefusal,
    _related: Related,
    unrecorded: Option<SdkRefusal>,
) -> SdkRefusal {
    let mut refusal = route::other_build(name, mismatch);
    if let Some(why) = unrecorded {
        refusal.message.push_str(&format!(
            "; its record could not be written: {}",
            why.message
        ));
    }
    // no runnable `fix` (review F5): the message names the start
    refusal
}

/// The record of machine `name` with `op` at `phase`, written; the phase
/// begins on the caller's stream.
pub(super) fn enter(
    home: &Path,
    name: &str,
    op: Op,
    phase: &str,
    phases: &mut Phases<'_, '_>,
) -> Result<Op> {
    let op = op.at(phase);
    {
        let _lock = home::take(home)?;
        record::update(home, name, |record| record.with_op(&op))?;
    }
    phases.begin(phase);
    Ok(op)
}

/// How a start ended short of a ready worker.
enum Ended {
    /// Before its provider was asked: the machine is as it was.
    Before(SdkRefusal),
    /// Its provider refused or failed.
    Provider(adapters::MachineError),
    /// It runs, and its worker is not one this build may use.
    Unready(Box<adapters::Running>, Reason, SdkRefusal),
}

/// Starts machine `name` (its `record`) and records its worker; under its
/// start lock. Once the old worker is confirmed stopped, and before the new
/// one is minted, the Sandboxes on the machine are closed by their records
/// ([`Reach::Ended`]: what ran there ended with that worker, and the new
/// worker's start sweeps its own records of them). Answers what that close
/// did; `None` when the start was stopped before its provider was asked.
pub(super) fn start(
    home: &Path,
    name: &str,
    machine: &MachineRecord,
    related: Related,
    events: &mut Events<'_>,
) -> Result<Option<Closed>> {
    machine
        .vm_present()
        .map_err(|r| related.nameless_fix(home, name, r))?;
    let mut spec = record::spec(home, machine).map_err(|r| related.nameless_fix(home, name, r))?;
    // the docker worker's container runs the bundle's image when the
    // machine names none (P5)
    let loads = spec.kind == Platform::Docker && spec.os_image.is_none();
    let mut phases = match loads {
        true => Phases::new(events, &DOCKER_PHASES),
        false => Phases::new(events, &PHASES),
    };
    let mut op = Op::begin(START, "bundle", SdkValue::Null)?;
    op = enter(home, name, op, "bundle", &mut phases)?;
    let mut closed = Closed::default();
    let mut run = || -> std::result::Result<Option<adapters::Running>, Ended> {
        let bundle = crate::setup::bundle::bundle().map_err(Ended::Before)?;
        // the first start pins its Engine before anything is made in it (an
        // image loaded, a volume or container made); an Engine that does not
        // answer gets nothing, so a start that cannot reach it pins nothing
        let socket = spec.tools.docker_socket.clone();
        if spec.kind == Platform::Docker
            && adapters::socket_state(&socket, adapters::SOCKET_ANSWER)
                == adapters::SocketState::Answering
        {
            let _lock = home::take(home).map_err(Ended::Before)?;
            record_socket(home, name, &socket).map_err(Ended::Before)?;
        }
        phases.checkpoint("bundle", name).map_err(Ended::Before)?;
        if loads {
            op = enter(home, name, op.clone(), "image", &mut phases).map_err(Ended::Before)?;
            let image = crate::setup::default_image::docker_default(home).map_err(Ended::Before)?;
            spec.os_image = Some(image);
            phases.checkpoint("image", name).map_err(Ended::Before)?;
        }
        // A new worker must replace a stopped one: its fresh incarnation
        // would mark every intent the old worker still serves dead. Stop it
        // and confirm the provider and its endpoint are gone; a start that
        // cannot confirm mints no token, settles nothing and closes nothing.
        stop_old(home, name, &spec).map_err(Ended::Before)?;
        // what ran on the old worker ended with it: the home's records of
        // the Sandboxes on the machine go before the new worker serves
        closed =
            (related.close_on)(home, name, Reach::Ended, phases.events()).map_err(Ended::Before)?;
        let pre_boot = if loads { "image" } else { "bundle" };
        phases.checkpoint(pre_boot, name).map_err(Ended::Before)?;
        // Persist the ordered token before the worker exists, so the worker
        // serves with a value that is already durable in the home record.
        let incarnation = mint_incarnation(home, name).map_err(Ended::Before)?;
        spec.incarnation = Some(incarnation);
        op = enter(home, name, op.clone(), "boot", &mut phases).map_err(Ended::Before)?;
        let Some(running) = phases
            .run_alive("boot", || adapters::start(&spec, &bundle))
            .map_err(Ended::Before)?
            .map_err(Ended::Provider)?
        else {
            return Ok(None);
        };
        let unready = |reason, refusal| Ended::Unready(Box::new(running.clone()), reason, refusal);
        let entered = enter(home, name, op.clone(), "worker", &mut phases);
        op = entered.map_err(|refusal| unready(Reason::Failed, refusal))?;
        let endpoint = endpoint_of(&running.endpoint);
        let hello = route::hello(&endpoint)
            .map_err(|unanswered| unready(Reason::NotAnswering, unanswered))?;
        // a worker of another build just started means the bundle is older
        // than this build: a stop and start would start it again
        let address = endpoint.address.to_string();
        match hello.stale_bundle(name, &bundle.dir, &address) {
            Some(stale) => Err(unready(Reason::Outdated, stale)),
            None => Ok(Some(running)),
        }
    };
    let outcome = run();
    let _lock = home::take(home)?;
    let pin = |home: &Path| match spec.kind {
        Platform::Docker => record_socket(home, name, &spec.tools.docker_socket),
        _ => Ok(()),
    };
    match outcome {
        Ok(Some(running)) => {
            save_running(home, name, &running)?;
            pin(home)?;
            phases.end();
            Ok(Some(closed))
        }
        Ok(None) => {
            record::update(home, name, MachineRecord::without_op)?;
            Ok(None)
        }
        Err(Ended::Before(refusal)) => {
            record::update(home, name, |record| {
                if refusal.code == "Stopped" {
                    record.with_last_op(&op, "stopped", layerfs_home::disk::now_ms())
                } else {
                    record.without_op()
                }
            })?;
            Err(refusal)
        }
        Err(Ended::Unready(running, reason, refusal)) => {
            save_unready(home, name, &running, reason, &refusal.message)?;
            pin(home)?;
            // a stale bundle's message says to rebuild it before the start;
            // no command alone fixes it, so it has no `fix`
            Err(refusal)
        }
        // a lost reply: what the provider did is not known
        Err(Ended::Provider(error)) if error.code == Code::Unknown => {
            let op = op.as_uncertain().unowned();
            record::update(home, name, |record| {
                (record.with_op(&op)).with("error", SdkValue::text(&error.message))
            })?;
            op.log_uncertain(home, "machine", name, &error.message);
            Err(with_fix(
                refusal(error),
                format!("layerfs machine start {}", shell_word(name)),
            ))
        }
        Err(Ended::Provider(error)) => {
            let reason = match error.code {
                Code::Unsupported => Reason::Unsupported,
                _ => Reason::Failed,
            };
            record::update(home, name, |record| {
                record.broken_as(reason, &error.message).without_op()
            })?;
            Err(refusal(error))
        }
    }
}

/// Stops the machine's worker (and VM where it has one) and confirms it no
/// longer runs before a new ordered incarnation is minted. The provider state
/// and the recorded endpoint must both say the old worker is gone; a stop that
/// cannot confirm one of them aborts the start, so no live mount is settled
/// by a token minted over its owner.
fn stop_old(home: &Path, name: &str, spec: &adapters::Spec) -> Result<()> {
    adapters::stop(spec).map_err(refusal)?;
    let state = adapters::provider_state(spec).map_err(refusal)?;
    // A running provider is never replaced. A broken one is not replaced
    // either, except on `docker`, where the start itself `docker rm -f`s the
    // container before making the new one; its endpoint still has to say the
    // old worker is gone below.
    if state == adapters::State::Running
        || (state == adapters::State::Failed && spec.kind != Platform::Docker)
    {
        return Err(refused(
            "Failed",
            format!(
                "the old worker of machine {name} did not stop (provider state {}); no new incarnation is minted and no intent is settled",
                state.as_str()
            ),
        ));
    }
    if let Some(endpoint) = recorded(home, name)? {
        if crate::route::hello(&endpoint).is_ok() {
            return Err(refused(
                "Failed",
                format!(
                    "the old worker of machine {name} still answers after it was stopped; no new incarnation is minted and no intent is settled"
                ),
            ));
        }
    }
    Ok(())
}

/// Mints the ordered incarnation for the worker this start launches and
/// records it in the home `MachineRecord` before the provider starts. It is
/// this home's value and is minted past the previous incarnation, so a clock
/// stepped backwards never makes the new start look older. The write is read
/// back: a start that cannot make its token durable never serves, rather than
/// mixing this start's intents with the previous one's.
fn mint_incarnation(home: &Path, name: &str) -> Result<String> {
    let id = layerfs_home::disk::opened(home)?.id;
    let _lock = layerfs_home::lock::home::take(home)?;
    let record = MachineRecord::of(home, name)?;
    let previous = record.incarnation().unwrap_or_default();
    let incarnation = layerfs_home::record::token::ordered_token(&id, "worker", &[previous]);
    record.with_incarnation(&incarnation).write(home)?;
    let saved = MachineRecord::of(home, name)?;
    if saved.incarnation() != Some(incarnation.as_str()) {
        return Err(refused(
            "Failed",
            format!("machine {name}'s ordered incarnation could not be recorded; the worker did not start"),
        ));
    }
    Ok(incarnation)
}

/// The docker machine's first start records the socket it starts on: once
/// the Engine answers, before anything is made in it, and again once the
/// provider started (a start that reached it without a ping), so it never
/// moves to another Engine (its data volume and loaded image are in that
/// one) until `machine update docker --docker ""` clears it. A socket
/// recorded meanwhile is kept.
fn record_socket(home: &Path, name: &str, socket: &Path) -> Result<()> {
    record::update(home, name, |record| match record.docker() {
        Some(_) => record,
        None => record.with("docker", SdkValue::text(socket.display().to_string())),
    })
}

/// Machine `name`'s `start.lock`, held until dropped. Starting, stopping,
/// creating and removing a machine take it, always before the home lock,
/// so a start never runs beside a create, a stop or a remove of the same
/// VM. A wait for it, at most [`START_WAIT`], is not a retry.
pub type StartLock = layerfs_home::lock::entity::EntityLock;

fn held(name: &str) -> String {
    format!("machine {name} was being started, made or removed by another process")
}

/// Take the machine lifecycle lock before a start, stop or remove.
pub fn start_lock(home: &Path, name: &str) -> Result<StartLock> {
    let path = layerfs_home::disk::paths::machine_dir(home, name).join("start.lock");
    layerfs_home::lock::entity::take(&path, START_WAIT, &held(name))
}

/// [`start_lock`] for a create, whose name may have no folder yet: the
/// folder is made (0700, as a record write makes it) before each open, and
/// the lock is held on the file the folder still links. A create that
/// failed before it recorded the machine removes the folder with its lock
/// while it holds it; a create waiting meanwhile, or finding the folder
/// gone, makes it again and takes the new file, within [`START_WAIT`]
/// ([`layerfs_home::lock::entity::take_current_making`]). A folder that
/// holds only `start.lock` is no machine: a machine is its `record.json`.
pub(super) fn new_start_lock(home: &Path, name: &str) -> Result<StartLock> {
    let path = layerfs_home::disk::paths::machine_dir(home, name).join("start.lock");
    layerfs_home::lock::entity::take_current_making(&path, START_WAIT, &held(name))
}

/// Whether machine `name`'s recorded worker answers its secret and is this
/// build's: what a stop asks before it closes the Sandboxes on the machine
/// through it. One hello, never a start.
pub(super) fn this_builds(home: &Path, name: &str) -> Result<bool> {
    let Some(endpoint) = recorded(home, name)? else {
        return Ok(false);
    };
    Ok(route::hello(&endpoint)
        .is_ok_and(|hello| hello.mismatch(&endpoint.address.to_string()).is_none()))
}

/// The worker endpoint `machine/<name>/worker.json` records, as the client
/// dials it: the recorded address and secret, never a start and never a
/// dial. `None` when the machine records none.
pub fn recorded(home: &Path, name: &str) -> Result<Option<Endpoint>> {
    match record::worker(home, name)? {
        Some(endpoint) => Ok(Some(endpoint_of(&endpoint))),
        None => Ok(None),
    }
}

pub(super) fn endpoint_of(endpoint: &adapters::Endpoint) -> Endpoint {
    Endpoint {
        address: endpoint.address,
        secret: endpoint.secret.clone(),
    }
}
