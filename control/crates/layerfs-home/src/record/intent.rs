//! The one in-flight intent (#536 §7.1, H4–H6): while a multi-step
//! operation runs, its entity's record holds one `op` with an id, the
//! operation's name and phase, the arguments status and doctor need, its
//! owner (`pid`, `pid_start`, `pid_boot`), when it started and last moved,
//! and whether its outcome could not be known.
//!
//! An operation writes `op` before its first effect, moves `phase` as it
//! goes, and on success writes its result and drops `op` in one record
//! write. A certain failure drops `op`; an uncertain one keeps it with
//! `uncertain: true` and appends a line to `log/uncertain.jsonl`. A live
//! owner blocks every other operation on the entity (`Busy`); a dead
//! owner's certain intent is ignored; a dead owner's uncertain intent
//! blocks with `Unresolved`, naming the call that shows it and the call that
//! clears it. Reading never clears an intent.
use crate::reply::outcome::refused;
use crate::{disk, record::process};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static ENDED_IN_PROCESS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// The record field that holds the intent.
pub const FIELD: &str = "op";
/// Record field holding the most recently settled operation summary (`{ name, phase, at, outcome }`).
pub const LAST_OP: &str = "last_op";

/// One recorded intent, as its entity's record holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct Op {
    fields: SdkValue,
}

/// What an intent means for a new operation on its entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Its owner is alive: the operation still runs.
    Running,
    /// Ownership or the outcome of a departed owner is unknown.
    Unresolved,
    /// Its owner is gone after a certain outcome: it holds nothing.
    Stale,
}

impl Op {
    /// A new intent of this process for operation `name`, at `phase`, with
    /// `args` (a map of what status and doctor need; `Null` for none).
    pub fn begin(name: &str, phase: &str, args: SdkValue) -> Result<Self, SdkRefusal> {
        let now = SdkValue::Int(disk::now_ms());
        let fields = SdkValue::map([
            ("id", SdkValue::text(mint()?)),
            ("name", SdkValue::text(name)),
            ("phase", SdkValue::text(phase)),
            ("args", args),
            #[cfg(windows)]
            (
                "owner",
                disk::with_field(
                    owner(),
                    "incarnation",
                    SdkValue::text(process::incarnation().ok_or_else(|| {
                        refused("Failed", "cannot establish local operation owner")
                    })?),
                ),
            ),
            #[cfg(unix)]
            ("owner", owner()),
            ("started", now.clone()),
            ("updated", now),
            ("uncertain", SdkValue::Bool(false)),
        ]);
        Ok(Self { fields })
    }

    /// The intent a record holds, if any.
    pub fn of(record: &SdkValue) -> Option<Self> {
        record.get(FIELD).and_then(Self::decode)
    }

    /// The intent a record's `op` field holds (`value`), when it is a map.
    pub fn decode(value: &SdkValue) -> Option<Self> {
        matches!(value, SdkValue::Map(_)).then(|| Self {
            fields: value.clone(),
        })
    }

    /// The intent's id, `op-<16 hex>`.
    pub fn id(&self) -> &str {
        self.fields.get_text("id").unwrap_or("")
    }

    /// The operation's name (`store.remove`, `sandbox.create`, …).
    pub fn name(&self) -> &str {
        self.fields.get_text("name").unwrap_or("")
    }

    /// The operation's call word, as a state's `op.name` shows it: the
    /// name without its family (`create` for `machine.create`).
    pub fn word(&self) -> &str {
        let name = self.name();
        name.rsplit_once('.').map_or(name, |(_, word)| word)
    }

    /// The phase it last recorded.
    pub fn phase(&self) -> &str {
        self.fields.get_text("phase").unwrap_or("")
    }

    /// The arguments it recorded.
    pub fn args(&self) -> &SdkValue {
        static NULL: SdkValue = SdkValue::Null;
        self.fields.get("args").unwrap_or(&NULL)
    }

    /// The owner's process id.
    pub fn pid(&self) -> i64 {
        (self.fields.get("owner"))
            .and_then(|owner| owner.get_int("pid"))
            .unwrap_or(0)
    }

    /// Whether its outcome could not be known.
    pub fn uncertain(&self) -> bool {
        matches!(self.fields.get("uncertain"), Some(SdkValue::Bool(true)))
    }

    /// The intent moved to `phase`.
    pub fn at(self, phase: &str) -> Self {
        let fields = disk::with_field(self.fields, "phase", SdkValue::text(phase));
        Self {
            fields: disk::with_field(fields, "updated", SdkValue::Int(disk::now_ms())),
        }
    }

    /// The intent with `args` recorded in place of what it recorded.
    pub fn with_args(self, args: SdkValue) -> Self {
        Self {
            fields: disk::with_field(self.fields, "args", args),
        }
    }

    /// The intent marked uncertain.
    pub fn as_uncertain(self) -> Self {
        let fields = disk::with_field(self.fields, "uncertain", SdkValue::Bool(true));
        Self {
            fields: disk::with_field(fields, "updated", SdkValue::Int(disk::now_ms())),
        }
    }

    /// Clears the owning pid so reads and subsequent writes treat a still-live
    /// caller process's abandoned uncertain intent as gone rather than running.
    pub fn unowned(self) -> Self {
        Self {
            fields: disk::with_field(self.fields, "owner", SdkValue::Null),
        }
    }

    /// Marks `self.id()` as ended in this process when a stopped operation
    /// could not settle its on-disk record under a contested Store lock.
    pub fn end_in_process(&self) {
        let id = self.id();
        if id.is_empty() {
            return;
        }
        ENDED_IN_PROCESS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_owned());
    }

    /// Clears `id` from the in-process ended set once settled on disk.
    pub fn clear_ended_in_process(id: &str) {
        if let Some(ended) = ENDED_IN_PROCESS.get() {
            ended
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(id);
        }
    }

    /// Whether its owner is the process it names, using kernel process facts.
    #[cfg(unix)]
    pub fn owner_alive(&self) -> bool {
        self.owner_state() == Some(true)
    }

    /// Only a positively gone owner permits recovery. A Windows record
    /// from another process cannot establish that condition.
    pub fn owner_gone(&self) -> bool {
        self.owner_state() == Some(false)
    }

    // On Windows a different process cannot be classified as live or dead.
    fn owner_state(&self) -> Option<bool> {
        #[cfg(windows)]
        {
            let owner = self.fields.get("owner")?;
            // A null owner and the explicit zero-PID sentinel cannot
            // designate a user process. A missing field remains unknown.
            if owner == &SdkValue::Null || owner.get_int("pid") == Some(0) {
                return Some(false);
            }
            if self.pid() != i64::from(std::process::id())
                || owner.get_text("incarnation")? != process::incarnation()?
            {
                return None;
            }
        }
        if self.pid() == i64::from(std::process::id())
            && ENDED_IN_PROCESS.get().is_some_and(|ended| {
                ended
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains(self.id())
            })
        {
            return Some(false);
        }
        #[cfg(unix)]
        {
            Some((self.fields.get("owner")).is_some_and(process::recorded_alive))
        }
        #[cfg(windows)]
        {
            Some(true)
        }
    }

    /// Whether this process owns it.
    pub fn mine(&self) -> bool {
        self.pid() == i64::from(std::process::id()) && self.owner_state() == Some(true)
    }

    /// What this intent means for a new operation. Unknown owners stay unresolved.
    pub fn standing(&self) -> Standing {
        match (self.owner_state(), self.uncertain()) {
            (Some(true), _) => Standing::Running,
            (Some(false), false) => Standing::Stale,
            _ => Standing::Unresolved,
        }
    }

    /// Refuses a new operation on entity `kind` `entity` (`store`,
    /// `machine` or `sandbox`) while this intent holds it: `Busy` while its
    /// owner lives, `Unresolved` once a gone owner left it uncertain, naming
    /// `show` (the call that shows it, such as `store get`) and `clear`
    /// (the call that clears it). The refusal's `detail` is `{entity: {kind,
    /// name}, phase, op}` (#536 §10).
    pub fn blocks(
        &self,
        kind: &str,
        entity: &str,
        show: &str,
        clear: &str,
    ) -> Result<(), SdkRefusal> {
        self.check_owner(kind, entity, Some((show, clear)))
    }

    /// Refuse only a live owner. Store recovery handles uncertain outcomes
    /// separately, so an owner's exit cannot change Busy into Unresolved
    /// while building the refusal.
    pub fn blocks_while_running(&self, kind: &str, entity: &str) -> Result<(), SdkRefusal> {
        self.check_owner(kind, entity, None)
    }

    fn check_owner(
        &self,
        kind: &str,
        entity: &str,
        recovery: Option<(&str, &str)>,
    ) -> Result<(), SdkRefusal> {
        let (name, id, phase, pid) = (self.name(), self.id(), self.phase(), self.pid());
        let shown = match kind {
            "store" => "Store",
            "sandbox" => "Sandbox",
            other => other,
        };
        #[cfg(unix)]
        let running = self.owner_alive();
        #[cfg(windows)]
        let running = self.owner_state().ok_or_else(|| {
            refused(
                "Unresolved",
                "Windows cannot establish the intent owner's liveness. The record was left in place.",
            )
        })?;
        let mut refusal = match (running, recovery) {
            (true, _) => refused(
                "Busy",
                format!(
                    "{shown} {entity} is busy: {name} ({id}, phase {phase}) runs in process {pid}"
                ),
            ),
            (false, Some((show, clear))) if self.uncertain() => refused(
                "Unresolved",
                format!(
                    "{shown} {entity} has an unresolved {name} ({id}, phase {phase}): its outcome \
                     is not known; see `layerfs {show} {entity}`, then clear it with `layerfs \
                     {clear} {entity}`"
                ),
            ),
            (false, _) => return Ok(()),
        };
        refusal.detail = SdkValue::map([
            (
                "entity",
                SdkValue::map([
                    ("kind", SdkValue::text(kind)),
                    ("name", SdkValue::text(entity)),
                ]),
            ),
            ("phase", SdkValue::text(phase)),
            ("op", SdkValue::text(id)),
        ]);
        Err(refusal)
    }

    /// The intent as `machine.get`, `store.get` and `sandbox.get`
    /// show it (H6): `{id, name, phase, started, uncertain}`.
    pub fn to_sdk(&self) -> SdkValue {
        let copied = |name: &str| self.fields.get(name).cloned().unwrap_or_default();
        SdkValue::map([
            ("id", copied("id")),
            ("name", copied("name")),
            ("phase", copied("phase")),
            ("started", copied("started")),
            ("uncertain", SdkValue::Bool(self.uncertain())),
        ])
    }

    /// When it began, in milliseconds since 1970.
    pub fn started_ms(&self) -> Option<i64> {
        self.fields.get_int("started")
    }

    /// The intent as a state's companion and a refusal's `op` show it
    /// (call surface 2.0): `{ name, phase, started_at }`, the name its call
    /// word.
    pub fn shown(&self) -> SdkValue {
        let started = self.started_ms().map(crate::reply::time::iso);
        SdkValue::map([
            ("name", SdkValue::text(self.word())),
            ("phase", SdkValue::text(self.phase())),
            ("started_at", SdkValue::opt_text(started)),
        ])
    }

    /// The intent as its record holds it.
    pub fn to_record(&self) -> &SdkValue {
        &self.fields
    }

    /// `{ name, phase, at, outcome }`, the settled form a record keeps in
    /// [`LAST_OP`].
    pub fn last_op(&self, outcome: &str, at_ms: i64) -> SdkValue {
        SdkValue::map([
            ("name", SdkValue::text(self.name())),
            ("phase", SdkValue::text(self.phase())),
            ("at", SdkValue::Int(at_ms)),
            ("outcome", SdkValue::text(outcome)),
        ])
    }

    /// Appends the uncertain outcome to `log/uncertain.jsonl` for people:
    /// `entity` names its kind (`store`, `machine`, `sandbox`) and `name`
    /// the entity. A log that cannot be written changes no outcome.
    pub fn log_uncertain(&self, home: &Path, entity: &str, name: &str, message: &str) {
        let _ = disk::log_line(
            home,
            crate::log::lines::UNCERTAIN,
            &SdkValue::map([
                ("at", SdkValue::Int(disk::now_ms())),
                ("op", SdkValue::text(self.id())),
                ("call", SdkValue::text(self.name())),
                (entity, SdkValue::text(name)),
                ("phase", SdkValue::text(self.phase())),
                ("message", SdkValue::text(message)),
            ]),
        );
    }
}

/// This process as an intent's `owner`.
fn owner() -> SdkValue {
    let fields = process::identity().into_iter();
    SdkValue::Map(
        fields
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

/// A fresh `op-<16 hex>`.
fn mint() -> Result<String, SdkRefusal> {
    let bytes = crate::record::token::random()?;
    let id = u64::from_be_bytes(bytes[..8].try_into().expect("eight bytes"));
    Ok(format!("op-{id:016x}"))
}
