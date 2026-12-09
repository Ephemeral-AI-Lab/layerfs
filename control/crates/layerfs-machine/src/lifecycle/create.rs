//! The machine calls (S §3.7, O11, O34). A create first takes the
//! machine's `start.lock`, making its folder for a new name, and holds it
//! to the end; a machine is its `record.json`, so a folder holding only
//! that lock is no machine, and a create that ends without a record removes
//! the folder. Record writes take the home lock;
//! a create holds it only to claim and to record, never while
//! the VM boots. The record it claims holds its `op` (#536 §7.1), which
//! keeps every other call off the machine meanwhile; the write that records
//! it running drops the `op`, and the worker host port its VM forwards
//! (`lasting.port`), picked before the VM is made. One attempt: a create
//! that fails before its VM exists removes what it made, one that fails
//! after keeps the VM as broken `failed`, and an `Unknown` outcome keeps
//! everything, its `op` unowned and uncertain, and is logged; dead `create`
//! ops read as `broken` `failed` and settle via the provider on the next
//! machine write. Either kept VM keeps its recorded port, so `machine start`
//! can start it. Its phases are `bundle`, `boot` (`commit`, emits heartbeats)
//! and `worker` (call surface 2.0), with cooperative stop before `boot`.
use super::boot::{endpoint_of, enter};
use super::progress::Phases;
use crate::platform::{self as adapters, Code, Platform};
use crate::record::adapter_spec::{self as record, home_id, machine_of, refusal, save_running};
use crate::record::adapter_spec::{save_unready, update as update_record};
use crate::record::machine::{MachineRecord, CREATE};
use crate::setup::bundle::bundle;
use crate::status::list::changed;
use crate::Related;
use layerfs_home::disk::{self, paths};
use layerfs_home::lock::home as lock;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused, shell_word, with_fix, Outcome};
use layerfs_home::reply::state::Reason;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The longest name `machine.create` takes. A provider takes a VM name of
/// at most 63 characters (`platform/`'s plain-name rule, checked for
/// every platform but `native`), and `layerfs-<home id16>-` takes 25 of
/// them. Every platform `machine.create` makes is held to it; a machine
/// made earlier with a longer name keeps its recorded VM name.
const NEW_NAME_MAX: usize = 38;

/// A new machine's name: valid, not built in, short enough for its VM name
/// (and, where `kind`'s provider has a limit of its own on this host, for
/// that: [`provider_room`]) and not taken, here or at the provider. A VM name keeps no punctuation
/// (`a.b` and `a_b` both give `...-a-b`), so the second such machine is
/// refused `Exists`: the new machine's VM name, under today's formula or
/// the one before layerfs-project#180, must be no other machine's (its
/// recorded `vm_name`, else that earlier formula's). Checked under the
/// home lock, before any effect.
/// Validates the machine name rules independent of any existing record.
fn check_name_syntax(home: &Path, id: &str, kind: Platform, name: &str) -> Result<()> {
    let _ = home;
    layerfs_home::names::MachineName::parse(name)?;
    if layerfs_home::names::BUILT_IN.contains(&name) {
        return Err(refused(
            "InvalidInput",
            format!("{name} is a built-in machine"),
        ));
    }
    if name.len() > NEW_NAME_MAX {
        return Err(refused(
            "InvalidInput",
            format!(
                "machine name `{name}` has {} characters; a new machine's name is at most \
                 {NEW_NAME_MAX}: its VM name is at most 63 characters and its prefix \
                 `layerfs-<home id16>-` takes 25",
                name.len()
            ),
        ));
    }
    provider_room(kind, &record::vm_name(id, name), name)
}

/// A new machine's name: not already recorded (unless `takeover` replaces a
/// settled `Missing` record), and no punctuation collision with another machine.
/// A machine is its `record.json`: the folder alone, holding only the
/// `start.lock` this create took, is no machine.
fn check_name_free(home: &Path, id: &str, name: &str, takeover: bool) -> Result<()> {
    if !takeover && paths::machine_record(home, name).exists() {
        return Err(refused("Exists", format!("a machine named {name} exists")));
    }
    let wanted = record::vm_name(id, name);
    for other in paths::names(&home.join("machine")).map_err(failed)? {
        if other == name && takeover {
            continue;
        }
        let Some(theirs) = MachineRecord::read(home, &other)? else {
            continue;
        };
        let Ok(taken) = theirs.provider_name(id) else {
            continue;
        };
        if taken == wanted {
            return Err(refused(
                "Exists",
                format!(
                    "machine {other} (VM name {taken}) and {name} differ only in punctuation, \
                     which a VM name does not keep; choose another name"
                ),
            ));
        }
    }
    Ok(())
}

/// A create's hold on machine `name`: its `start.lock`, in a folder the
/// create makes when the name has none ([`super::boot::new_start_lock`]).
/// Dropped while that folder holds no `record.json` (the create stopped or
/// failed before it recorded the machine, or cleared what it recorded with
/// [`clear_but_lock`]), the folder goes too, under the home lock and while
/// the lock is still held, so a failed create leaves no folder; then the
/// lock is released. It is the only removal of the folder, and only of the
/// folder whose `start.lock` is the file it holds: a later create that
/// already made a new folder keeps it.
struct Claim<'a> {
    home: &'a Path,
    name: &'a str,
    _start: super::boot::StartLock,
}

impl<'a> Claim<'a> {
    fn take(home: &'a Path, name: &'a str) -> Result<Self> {
        let _start = super::boot::new_start_lock(home, name)?;
        Ok(Self { home, name, _start })
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let Ok(_lock) = lock::take(self.home) else {
            return;
        };
        let dir = paths::machine_dir(self.home, self.name);
        let ours = self._start.is_current(&dir.join("start.lock"));
        if ours.unwrap_or(false) && !paths::machine_record(self.home, self.name).exists() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Removes what machine `name`'s folder holds but the `start.lock` this
/// create holds: a takeover replaces the old record and everything beside
/// it, while a call waiting on the lock still waits on the same file.
fn clear_but_lock(home: &Path, name: &str) -> Result<()> {
    let entries = match std::fs::read_dir(paths::machine_dir(home, name)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(failed(err)),
    };
    for entry in entries {
        let entry = entry.map_err(failed)?;
        if entry.file_name() == "start.lock" {
            continue;
        }
        let gone = match entry.file_type().map_err(failed)?.is_dir() {
            true => std::fs::remove_dir_all(entry.path()),
            false => std::fs::remove_file(entry.path()),
        };
        match gone {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(failed(err)),
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Existing {
    TakeoverMissing,
    RetryStart,
    Conflict,
}

fn classify(home: &Path, name: &str, record: &MachineRecord) -> Existing {
    if record.reason() == Some(Reason::Missing)
        && matches!(
            record.last_op_name(),
            Some(CREATE | crate::record::machine::REMOVE)
        )
    {
        return Existing::TakeoverMissing;
    }
    if record.reason() == Some(Reason::Failed)
        && record.recorded_state() == Some("failed")
        && record.last_op_name() == Some(CREATE)
        && !paths::worker_record(home, name).exists()
    {
        return Existing::RetryStart;
    }
    Existing::Conflict
}

fn resolved_os_image(
    kind: Platform,
    request: &MachineCreate,
    bundle: &adapters::Bundle,
) -> Result<Option<String>> {
    Ok(match request.os_image.as_deref() {
        Some(STOCK) => None,
        Some(image) => Some(image.to_owned()),
        None => crate::setup::bundle::prepared_os_image(kind, bundle)?,
    })
}

fn param_diffs(
    request: &MachineCreate,
    kind: Platform,
    os_image: Option<&str>,
    existing: &MachineRecord,
) -> Vec<&'static str> {
    let mut diffs = Vec::new();
    if existing.platform_name() != Some(kind.name()) {
        diffs.push("platform");
    }
    let cpus = request.cpus.unwrap_or(record::DEFAULT_CPUS);
    if existing.int("cpus").unwrap_or(record::DEFAULT_CPUS) != cpus {
        diffs.push("cpus");
    }
    let memory = request.memory.unwrap_or(record::DEFAULT_MEMORY);
    if existing.int("memory").unwrap_or(record::DEFAULT_MEMORY) != memory {
        diffs.push("memory");
    }
    let disk = request.disk.unwrap_or(record::DEFAULT_DISK);
    if existing.int("disk").unwrap_or(record::DEFAULT_DISK) != disk {
        diffs.push("disk");
    }
    if existing.image() != request.image.as_deref() {
        diffs.push("image");
    }
    if existing.text("os_image") != os_image {
        diffs.push("os_image");
    }
    diffs
}

fn different_params(name: &str, diffs: &[&str]) -> SdkRefusal {
    let word = shell_word(name);
    let message = format!(
        "machine {name} exists from a stopped create with different {}; run `layerfs machine start {word}` to start it or `layerfs machine remove {word}` to delete it",
        diffs.join(", ")
    );
    with_fix(
        refused("Exists", message),
        format!("layerfs machine start {word}"),
    )
}

/// Refuses a name whose VM name `vm` is longer than `kind`'s provider takes
/// on this host (layerfs-project#180): Lima's socket paths under its home
/// make the longest `lima` name shorter than [`NEW_NAME_MAX`] on most
/// hosts. The message states the longest name that fits here and why.
fn provider_room(kind: Platform, vm: &str, name: &str) -> Result<()> {
    let Some(limit) = adapters::name_limit(kind) else {
        return Ok(());
    };
    if vm.len() <= limit.longest {
        return Ok(());
    }
    let prefix = vm.len().saturating_sub(name.len());
    let fits = match limit.longest.saturating_sub(prefix) {
        0 => format!("no {} machine name fits on this host", kind.name()),
        room => format!(
            "on this host a {} machine's name is at most {room}",
            kind.name()
        ),
    };
    Err(refused(
        "InvalidInput",
        format!(
            "machine name `{name}` has {} characters; {fits}: {}, and its VM name's prefix \
             `layerfs-<home id16>-` takes {prefix}",
            name.len(),
            limit.why
        ),
    ))
}

/// The phases of a create.
const PHASES: [&str; 3] = ["bundle", "boot", "worker"];

/// What a create answers beside `ok` and `outcome`.
const ANSWER: [&str; 9] = [
    "machine",
    "platform",
    "backend",
    "cpus",
    "memory_bytes",
    "disk_bytes",
    "image",
    "os_image",
    "created_at",
];

/// The `os_image` that asks for the provider's stock image: the machine
/// records none, as one created before prepared images existed.
pub const STOCK: &str = "stock";

/// A `machine.create` request. The name stays text: it is checked under the
/// home lock, after the platform and the host's tools.
pub struct MachineCreate {
    /// The new machine's name.
    pub name: String,
    /// Its platform's name.
    pub platform: String,
    /// Its CPUs; absent, the default.
    pub cpus: Option<i64>,
    /// Its memory in bytes; absent, the default.
    pub memory: Option<i64>,
    /// Its disk in bytes; absent, the default.
    pub disk: Option<i64>,
    /// Its image.
    pub image: Option<String>,
    /// The VM OS image or prepared machine image, separate from its Sandbox
    /// image; [`STOCK`] for the provider's own, absent for the prepared one
    /// when there is one.
    pub os_image: Option<String>,
}

/// `machine.create(name, platform, { cpus, memory, disk, image })`.
pub fn create(
    home: &Path,
    events: &mut Events<'_>,
    request: &MachineCreate,
    related: Related,
) -> Outcome {
    let home = home.to_path_buf();
    let name = request.name.as_str();
    let platform = request.platform.as_str();
    let kind = Platform::parse(platform)
        .ok_or_else(|| refused("InvalidInput", format!("no platform named {platform}")))?;
    if !kind.created() {
        return Err(refused(
            "InvalidInput",
            format!("a {platform} machine is built in"),
        ));
    }
    let host = adapters::HostOs::current();
    if let Err(reason) = adapters::sandbox_allowed(kind, host, adapters::StoreKind::Sqlite) {
        return Err(refused("Unsupported", reason));
    }
    let probe = adapters::probe(kind, &record::tools(&home)?);
    if !probe.ready {
        return Err(refusal(adapters::MachineError::missing(
            format!("{platform} cannot be created on this host"),
            probe.missing,
        )));
    }
    let id = home_id(&home)?;
    check_name_syntax(&home, &id, kind, name)?;
    if let Some(existing) = super::settle::touch_with(&home, name, Some((events, "bundle")))? {
        existing.not_running()?;
        match classify(&home, name, &existing) {
            Existing::RetryStart => {
                let bundle = bundle()?;
                let os_image = resolved_os_image(kind, request, &bundle)?;
                let diffs = param_diffs(request, kind, os_image.as_deref(), &existing);
                if !diffs.is_empty() {
                    return Err(different_params(name, &diffs));
                }
                super::boot::bring_up(&home, name, related, false, events)?;
                return changed(&machine_of(&home, name)?, "created", &ANSWER);
            }
            Existing::TakeoverMissing => {}
            Existing::Conflict => {
                return Err(refused("Exists", format!("a machine named {name} exists")));
            }
        }
    }
    let mut phases = Phases::new(events, &PHASES);
    phases.begin("bundle");
    let bundle = bundle()?;
    // `stock` is the provider's own image even when a prepared one exists;
    // absent, the prepared image when there is one, else the stock one
    let os_image = resolved_os_image(kind, request, &bundle)?;
    phases.checkpoint("bundle", name)?;
    // the worker port the VM forwards is recorded with the claim, before
    // the VM is made: a VM a failed create keeps is started on it
    let port = adapters::worker_port().map_err(refusal)?;
    let mut fields = vec![
        ("name", SdkValue::text(name)),
        ("platform", SdkValue::text(kind.name())),
        (
            "cpus",
            SdkValue::Int(request.cpus.unwrap_or(record::DEFAULT_CPUS)),
        ),
        (
            "memory",
            SdkValue::Int(request.memory.unwrap_or(record::DEFAULT_MEMORY)),
        ),
        (
            "disk",
            SdkValue::Int(request.disk.unwrap_or(record::DEFAULT_DISK)),
        ),
        ("vm_name", SdkValue::text(record::vm_name(&id, name))),
        // the whole home id, so a home that lost its `layerfs.json` is
        // adopted with its own id, never a prefix and a guess (c6)
        (crate::record::machine::HOME_ID, SdkValue::text(&id)),
        ("created", SdkValue::Int(disk::now_ms())),
        (
            "lasting",
            SdkValue::map([("port", SdkValue::Int(i64::from(port)))]),
        ),
    ];
    if let Some(image) = &request.image {
        fields.push(("image", SdkValue::text(image)));
    }
    if let Some(image) = os_image.as_deref() {
        fields.push(("os_image", SdkValue::text(image)));
    }
    let fields = fields.into_iter().map(|(n, v)| (n.to_owned(), v));
    let op = Op::begin(CREATE, "bundle", SdkValue::Null)?;
    let record = MachineRecord::from_record(name, SdkValue::Map(fields.collect())).with_op(&op);
    let claim = Claim::take(&home, name)?;
    let takeover = if let Some(existing) =
        super::settle::touch_with(&home, name, Some((phases.events(), "bundle")))?
    {
        existing.not_running()?;
        match classify(&home, name, &existing) {
            Existing::RetryStart => {
                let diffs = param_diffs(request, kind, os_image.as_deref(), &existing);
                if !diffs.is_empty() {
                    return Err(different_params(name, &diffs));
                }
                drop(claim);
                super::boot::bring_up(&home, name, related, false, events)?;
                return changed(&machine_of(&home, name)?, "created", &ANSWER);
            }
            Existing::TakeoverMissing => {
                (related.can_remove)(&home, name)?;
                let old_spec = record::provider_spec(&home, &existing)?;
                phases
                    .run_alive("bundle", || adapters::remove(&old_spec))?
                    .map_err(refusal)?;
                true
            }
            Existing::Conflict => {
                return Err(refused("Exists", format!("a machine named {name} exists")));
            }
        }
    } else {
        false
    };
    phases.checkpoint("bundle", name)?;
    let spec = {
        let _lock = lock::take(&home)?;
        check_name_free(&home, &id, name, takeover)?;
        if takeover {
            clear_but_lock(&home, name)?;
            layerfs_home::record::generation::moved(&home);
        }
        let incarnation = layerfs_home::record::token::ordered_token(&id, "worker", &[]);
        let record = record.with_incarnation(&incarnation);
        record.write(&home)?;
        record::spec(&home, &record).map(|mut spec| {
            spec.incarnation = Some(incarnation);
            spec
        })
    };
    let spec = match spec {
        Ok(spec) => spec,
        Err(refusal) => {
            let _lock = lock::take(&home)?;
            let _ = clear_but_lock(&home, name);
            layerfs_home::record::generation::moved(&home);
            return Err(refusal);
        }
    };
    if let Err(stopped) = phases.checkpoint("bundle", name) {
        let _lock = lock::take(&home)?;
        let _ = clear_but_lock(&home, name);
        layerfs_home::record::generation::moved(&home);
        return Err(stopped);
    }
    let op = enter(&home, name, op, "boot", &mut phases)?;
    let outcome = match phases.run_alive("boot", || adapters::create(&spec, &bundle)) {
        Ok(outcome) => outcome,
        Err(refusal) => {
            let _lock = lock::take(&home)?;
            let _ = clear_but_lock(&home, name);
            layerfs_home::record::generation::moved(&home);
            return Err(refusal);
        }
    };
    let op = match &outcome {
        Ok(running) => match checked(&home, name, op, running, &bundle.dir, &mut phases) {
            Ok(op) => op,
            Err((reason, error)) => {
                let _lock = lock::take(&home)?;
                save_unready(&home, name, running, reason, &error.message)?;
                return Err(error);
            }
        },
        Err(_) => op,
    };
    let answer = finish(&home, name, op, outcome)?;
    phases.end();
    Ok(answer)
}

/// The worker a create just started, asked once: `op` at phase `worker`
/// when it answers and is from this build; else why the machine is broken
/// (its worker does not answer, or its bundle is older than this build).
fn checked(
    home: &Path,
    name: &str,
    op: Op,
    running: &adapters::Running,
    bundle: &Path,
    phases: &mut Phases<'_, '_>,
) -> std::result::Result<Op, (Reason, SdkRefusal)> {
    let op = enter(home, name, op, "worker", phases).map_err(|why| (Reason::Failed, why))?;
    let endpoint = endpoint_of(&running.endpoint);
    let hello = crate::route::hello(&endpoint).map_err(|why| (Reason::NotAnswering, why))?;
    match hello.stale_bundle(name, bundle, &endpoint.address.to_string()) {
        Some(stale) => Err((Reason::Outdated, stale)),
        None => Ok(op),
    }
}

/// Records the outcome of a create (H §7.1.1 step 5) that `op` names:
/// running drops it; a failure that kept the VM drops it, the machine
/// broken `failed`; an `Unknown` one keeps it, uncertain, with the `error`.
fn finish(
    home: &Path,
    name: &str,
    op: Op,
    outcome: std::result::Result<adapters::Running, adapters::MachineError>,
) -> Outcome {
    let _lock = lock::take(home)?;
    match outcome {
        Ok(running) => {
            save_running(home, name, &running)?;
            changed(&machine_of(home, name)?, "created", &ANSWER)
        }
        Err(error) if error.code == Code::Unknown => {
            let op = op.as_uncertain().unowned();
            update_record(home, name, |r| {
                r.with_op(&op).with("error", SdkValue::text(&error.message))
            })?;
            op.log_uncertain(home, "machine", name, &error.message);
            Err(with_fix(
                refusal(error),
                format!("layerfs machine start {}", shell_word(name)),
            ))
        }
        Err(error) if error.vm_exists => {
            update_record(home, name, |r| {
                (r.with("state", SdkValue::text("failed")))
                    .broken_as(Reason::Failed, &error.message)
                    .without_op()
            })?;
            Err(refusal(error))
        }
        Err(error) => {
            // the folder itself goes with the create's `Claim`, under its lock
            clear_but_lock(home, name)?;
            layerfs_home::record::generation::moved(home);
            Err(refusal(error))
        }
    }
}
