//! A Store's record, `store/<name>/record.json`, read once (#535 §6.1, R4;
//! #536 §9.2): [`StoreRecord`] holds the record and its [`StoreRef`] (its
//! kind, the machine a sqlite Store is on, a PostgreSQL Store's server).
//! Every decision on a Store's kind matches on [`StoreRef`] or
//! [`StoreKind`]; no caller compares a record's `kind` text, and no caller
//! reads or writes a Store record's fields but through [`StoreRecord`].
use crate::admin::record::intent;
#[cfg(unix)]
use crate::backup::copy::link::StoreLink;
use crate::Result;
use layerfs_home::disk::{self, paths, read_record, with_field, write_entity};
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::record::intent::{self as op, Op};
use layerfs_home::reply::outcome::shell_word;
#[cfg(unix)]
use layerfs_home::reply::outcome::{conflict, exists};
use layerfs_home::reply::outcome::{failed, in_use, invalid_input, not_found, with_fix, with_next};
use layerfs_protocol::sdk::SdkValue;
pub use layerfs_protocol::StoreKind;
use std::path::Path;

/// The record field of a PostgreSQL Store's [`StoreRecord::login_revision`].
const LOGIN_REVISION: &str = "login_revision";

/// The record field of a PostgreSQL Store's [`StoreRecord::dial_revision`].
const DIAL_REVISION: &str = "dial_revision";

/// The kind a Store record names; a record with no `kind`, or any other
/// text, is refused, never read as sqlite.
pub fn kind_of(record: &SdkValue) -> Result<StoreKind> {
    record
        .get_text("kind")
        .and_then(StoreKind::parse)
        .ok_or_else(|| invalid_input("Store record kind"))
}

/// A PostgreSQL Store's server, as its record names it (no password: the
/// record names its user, and the password is a secret of the home,
/// `postgresql::login`, put into the URL per call). A field the record
/// lacks is refused only by the step that needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgServer {
    pub schema: Option<String>,
    pub synchronous_commit: Option<String>,
}

/// One Store, decided once from `store/<name>/record.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreRef {
    /// A sqlite Store on `machine` (the machine whose calls run in this
    /// process when the record names none).
    Sqlite {
        name: String,
        machine: String,
    },
    Postgres {
        name: String,
        server: PgServer,
    },
}

/// The fix of Store `name` whose record this build does not read (no
/// `kind`, one it does not know, or a `machine` that is not text):
/// `store remove`, which then removes its records alone.
pub fn unread_fix(name: &str) -> String {
    format!("layerfs store remove {}", shell_word(name))
}

impl StoreRef {
    /// Parses Store `name`'s record; its kind, or a sqlite Store's
    /// `machine` that is not text, refuses it, naming [`unread_fix`].
    pub fn from_record(name: &str, record: &SdkValue) -> Result<Self> {
        let unread = |refusal| with_fix(refusal, unread_fix(name));
        let kind = kind_of(record).map_err(unread)?;
        let name = name.to_owned();
        Ok(match kind {
            StoreKind::Sqlite => Self::Sqlite {
                // none: the Store's file is in this process's home, on the
                // machine whose calls run here (refused on a host with none)
                machine: match record.get("machine") {
                    None => layerfs_machine::in_process()
                        .ok_or_else(|| {
                            unread(layerfs_machine::none_in_process(
                                "a sqlite Store record that names no machine",
                            ))
                        })?
                        .to_owned(),
                    Some(SdkValue::Text(machine)) => machine.clone(),
                    Some(_) => return Err(unread(invalid_input("Store record machine"))),
                },
                name,
            },
            StoreKind::Postgresql => Self::Postgres {
                name,
                server: PgServer {
                    schema: record.get_text("schema").map(str::to_owned),
                    synchronous_commit: record.get_text("synchronous_commit").map(str::to_owned),
                },
            },
        })
    }

    pub fn kind(&self) -> StoreKind {
        match self {
            Self::Sqlite { .. } => StoreKind::Sqlite,
            Self::Postgres { .. } => StoreKind::Postgresql,
        }
    }

    /// The machine a sqlite Store is on. A PostgreSQL Store is on none.
    pub fn machine(&self) -> Result<&str> {
        match self {
            Self::Sqlite { machine, .. } => Ok(machine),
            Self::Postgres { name, .. } => Err(invalid_input(format!(
                "Store {name} is a PostgreSQL database; it is on no machine"
            ))),
        }
    }
}

/// A field a step needs, refused as a malformed Store record when absent.
pub fn required(field: Option<String>, key: &str) -> Result<String> {
    field.ok_or_else(|| invalid_input(format!("Store record {key}")))
}

/// One Store's record as read: its fields in their written order, kept
/// whole so a result shows every field it showed before, and its
/// [`StoreRef`], parsed once. A record whose kind is not one LayerFS writes
/// is read; only a step that needs the kind refuses it, as before. A
/// record's `v` (written from layout 3) is read past and never shown.
#[derive(Clone, Debug)]
pub struct StoreRecord {
    name: String,
    parsed: Result<StoreRef>,
    fields: SdkValue,
    /// The home it was read from, where a PostgreSQL Store's password is
    /// saved; none for a record a worker was sent.
    home: Option<std::path::PathBuf>,
}

/// Takes Store `name`'s lock, `store/<name>/lock` (#536 §8): it guards the
/// Store's record changes and lease grants. Taken after the home lock,
/// never before it, and never held across a worker call or a byte
/// transfer. A Store with no folder is `NotFound`.
pub fn lock(home: &Path, name: &str) -> Result<EntityLock> {
    lock_stoppable(home, name, None)
}

/// Like [`lock`], stopping at once with `Stopped` if `stop` is requested while waiting.
pub fn lock_stoppable(
    home: &Path,
    name: &str,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<EntityLock> {
    take_lock(home, name, entity::WAIT, stop)
}

/// The machine Store `name` lives on when its record exists and names a sqlite Store.
pub fn sqlite_machine(home: &Path, name: &str) -> Option<String> {
    layerfs_home::names::StoreName::parse(name).ok()?;
    StoreRecord::read(home, name)
        .ok()??
        .sqlite_machine()
        .map(str::to_owned)
}

#[cfg(unix)]
/// A management slot must be available for other work while a record is held.
pub(crate) fn lock_for_host_close(home: &Path, name: &str) -> Result<EntityLock> {
    take_lock(home, name, std::time::Duration::ZERO, None).map_err(|error| {
        if error.code != "Unavailable" {
            return error;
        }
        let error = in_use(format!("Store {name}'s record lock is held"));
        let error = with_next(error, "store", SdkValue::text(name));
        with_next(error, "state", SdkValue::text("record-locked"))
    })
}

fn take_lock(
    home: &Path,
    name: &str,
    wait: std::time::Duration,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<EntityLock> {
    let dir = paths::store_dir(home, name);
    if !dir.is_dir() {
        return Err(not_found(format!("no Store named {name}")));
    }
    let held = format!("Store {name}'s lock was held");
    let wait = crate::admin::stage::lock_wait(wait);
    entity::take_stoppable(&dir.join("lock"), wait, &held, stop)
}

/// The record field listing the machines attached to a PostgreSQL Store.
pub const ATTACHED: &str = "attached";

/// The record field listing unretired leftover residue entries (`leftovers`).
pub const LEFTOVERS: &str = "leftovers";
/// The record field holding the most recently settled Store operation (`last_op`).
pub const LAST_OP: &str = layerfs_home::record::intent::LAST_OP;

/// One recorded leftover entry in [`LEFTOVERS`], preserving unknown `kind` values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedLeftover {
    /// Residue kind (`store_copy`, `partial`, `backup_staged`,
    /// `restore_staging`, `compaction`, `init_staged`, or a newer build's kind).
    pub kind: String,
    /// Machine holding the residue (or `bucket` for staged backup blobs).
    pub on: String,
    /// Operation id that left it (empty when omitted on a synthetic entry).
    pub by: String,
    /// Recorded timestamp in milliseconds since 1970.
    pub at: i64,
    /// Project name for `init_staged` leftovers.
    pub project: Option<String>,
    /// Staging copy id (`incoming/init-<copy>`) for `init_staged` leftovers.
    pub copy: Option<String>,
    /// Recorded byte size of the leftover residue, when known.
    pub bytes: Option<i64>,
}

impl RecordedLeftover {
    /// Decodes one `leftovers` entry without dropping unknown `kind` values.
    pub fn from_record(value: &SdkValue) -> Option<Self> {
        Some(Self {
            kind: value.get_text("kind")?.to_owned(),
            on: value.get_text("on")?.to_owned(),
            by: value.get_text("by").unwrap_or_default().to_owned(),
            at: value.get_int("at").unwrap_or(0),
            project: value.get_text("project").map(str::to_owned),
            copy: value.get_text("copy").map(str::to_owned),
            bytes: value.get_int("bytes").or_else(|| value.get_int("size")),
        })
    }
}

/// The profile label a new sqlite Store's record is written with: the WAL
/// Store opened with NORMAL synchronization (owner, 2026-11-23).
pub const PROFILE: &str = "normal";

/// A sqlite Store record's profile label as callers show it. A record written
/// before 2026-11-23 says `disposable`, the earlier name of the same Store;
/// it reads as `normal`, and the record is never rewritten for it.
pub fn profile(record: &StoreRecord) -> Option<&str> {
    match record.text("profile") {
        Some("disposable") => Some(PROFILE),
        other => other,
    }
}

pub(super) fn text_items(value: Option<&SdkValue>) -> impl Iterator<Item = &str> {
    let items: &[_] = match value {
        Some(SdkValue::List(items)) => items,
        _ => &[],
    };
    items.iter().filter_map(|item| match item {
        SdkValue::Text(s) => Some(s.as_str()),
        _ => None,
    })
}
impl StoreRecord {
    /// Store `name`'s record `value`, as read.
    pub fn from_record(name: &str, value: SdkValue) -> Self {
        Self {
            name: name.to_owned(),
            parsed: StoreRef::from_record(name, &value),
            fields: value,
            home: None,
        }
    }

    /// Store `name`'s record in `home` (or a worker's root), if it has one.
    pub fn read(home: &Path, name: &str) -> Result<Option<Self>> {
        let read = read_record(&paths::store_record(home, name))?;
        Ok(read.map(|v| Self::from_record(name, v).in_home(home)))
    }

    /// This record, as one of `home`'s: its password is read there.
    pub fn in_home(self, home: &Path) -> Self {
        Self {
            home: Some(home.to_path_buf()),
            ..self
        }
    }

    /// The home it was read from, if it was.
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// Store `name`'s record; a bad name is `InvalidInput`, no record
    /// `NotFound`.
    pub fn of(home: &Path, name: &str) -> Result<Self> {
        layerfs_home::names::StoreName::parse(name)?;
        Self::read(home, name)?.ok_or_else(|| not_found(format!("no Store named {name}")))
    }

    /// The Store's name (its folder's).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The parsed Store; a kind LayerFS does not write is refused here.
    pub fn store_ref(&self) -> Result<&StoreRef> {
        self.parsed.as_ref().map_err(Clone::clone)
    }

    /// Checks the admission fence of this Store's local host, when it has one.
    #[cfg(unix)]
    pub(crate) fn admit_machine(&self, home: &Path) -> Result<()> {
        if let StoreRef::Sqlite { machine, .. } = self.store_ref()? {
            layerfs_machine::record::machine::MachineRecord::admit_host(home, machine)?;
        }
        Ok(())
    }

    /// The Store's kind.
    pub fn kind(&self) -> Result<StoreKind> {
        Ok(self.store_ref()?.kind())
    }

    /// The machine a sqlite Store is on (see [`StoreRef::machine`]).
    pub fn machine(&self) -> Result<String> {
        self.store_ref()?.machine().map(str::to_owned)
    }

    /// The machine a sqlite Store is on, or `None` for PostgreSQL or unreadable records.
    pub fn sqlite_machine(&self) -> Option<&str> {
        match &self.parsed {
            Ok(StoreRef::Sqlite { machine, .. }) => Some(machine),
            _ => None,
        }
    }

    /// The record as written, for writing it or sending it to a worker.
    pub fn to_record(&self) -> &SdkValue {
        &self.fields
    }

    #[cfg(unix)]
    pub(crate) fn into_record(self) -> SdkValue {
        self.fields
    }

    // Take an owned field for editing without moving its slot in the record.
    #[cfg(unix)]
    pub(super) fn take(&mut self, field: &str) -> SdkValue {
        let SdkValue::Map(fields) = &mut self.fields else {
            return SdkValue::Null;
        };
        fields
            .iter_mut()
            .find(|(name, _)| name == field)
            .map(|(_, value)| std::mem::take(value))
            .unwrap_or_default()
    }
    /// The record with field `field` set to `value` (added when absent).
    pub fn with(mut self, field: &str, value: SdkValue) -> Self {
        self.fields = with_field(self.fields, field, value);
        self.reparse(field)
    }

    // A marker, residue or link update doesn't change the Store's route.
    fn reparse(mut self, field: &str) -> Self {
        if matches!(field, "kind" | "machine" | "schema" | "synchronous_commit") {
            self.parsed = StoreRef::from_record(&self.name, &self.fields);
        }
        self
    }

    /// Writes the record to `store/<name>/record.json` under `home`.
    pub fn write(&self, home: &Path) -> Result<()> {
        write_entity(&paths::store_record(home, &self.name), &self.fields)
    }

    /// The record's field `field` as written.
    pub fn field(&self, field: &str) -> Option<&SdkValue> {
        self.fields.get(field)
    }

    /// Recorded [`LEFTOVERS`] entries on this Store, including unknown `kind` values.
    pub fn leftovers(&self) -> Vec<RecordedLeftover> {
        self.list(LEFTOVERS)
            .iter()
            .filter_map(RecordedLeftover::from_record)
            .collect()
    }

    pub(super) fn list(&self, field: &str) -> &[SdkValue] {
        match self.field(field) {
            Some(SdkValue::List(items)) => items,
            _ => &[],
        }
    }

    pub(super) fn with_list(self, field: &str, items: Vec<SdkValue>) -> Self {
        if items.is_empty() {
            self.without(field)
        } else {
            self.with(field, SdkValue::List(items))
        }
    }

    /// The text field `field` (a PostgreSQL Store's `url`, `user`,
    /// `synchronous_commit`).
    pub fn text(&self, field: &str) -> Option<&str> {
        self.fields.get_text(field)
    }

    /// The path a process's open-Store cache keys this PostgreSQL Store by
    /// under `home` (a path no file has): its name and its schema binding,
    /// so a name connected again to another database never reuses the
    /// service still open on the old one (lane K2, terminal pass).
    pub fn postgresql_key(&self, home: &Path, store: &str) -> std::path::PathBuf {
        let binding = self.binding().unwrap_or_default();
        let bound = layerfs_protocol::sdk::hex(&binding[..binding.len().min(8)]);
        paths::store_dir(home, store).join(format!("postgresql-{bound}"))
    }

    /// The Store's binding, as its record holds it.
    pub fn binding(&self) -> Option<&[u8]> {
        self.bytes("binding")
    }

    pub(super) fn bytes(&self, field: &str) -> Option<&[u8]> {
        match self.field(field) {
            Some(SdkValue::Bytes(bytes)) => Some(bytes),
            _ => None,
        }
    }

    /// A PostgreSQL Store's login revision (#819 P-B): a non-secret token
    /// `store connect` writes with every login it saves and an upgrade
    /// renews. A host worker serves a call only at the revision the record
    /// holds now, and never on a session opened at another one.
    pub fn login_revision(&self) -> Option<&str> {
        self.text(LOGIN_REVISION)
            .filter(|revision| !revision.is_empty())
    }

    /// The record with a new [`Self::login_revision`].
    pub fn with_new_login_revision(self) -> Result<Self> {
        let token = layerfs_protocol::sdk::hex(&layerfs_home::record::token::random()?[..16]);
        Ok(self.with(LOGIN_REVISION, SdkValue::text(token)))
    }

    /// A PostgreSQL Store's dial revision (Ephemeral-AI-Lab/layerfs#1277): a
    /// non-secret token `store connect` writes when it saves another address,
    /// user or password than the record's. A daemon a mount found at an
    /// earlier one (its Sandbox's `DaemonEntry`) still dials what it was
    /// started with. `None` until the first such change.
    pub fn dial_revision(&self) -> Option<&str> {
        self.text(DIAL_REVISION)
            .filter(|revision| !revision.is_empty())
    }

    /// The record with a new [`Self::dial_revision`].
    pub fn with_new_dial_revision(self) -> Result<Self> {
        let token = layerfs_protocol::sdk::hex(&layerfs_home::record::token::random()?[..16]);
        Ok(self.with(DIAL_REVISION, SdkValue::text(token)))
    }

    /// The record without field `field`.
    pub fn without(mut self, field: &str) -> Self {
        match &mut self.fields {
            SdkValue::Map(fields) => fields.retain(|(name, _)| name != field),
            other => *other = SdkValue::Map(Vec::new()),
        }
        self.reparse(field)
    }

    /// The operation the record holds (its `op`), if any.
    pub fn op(&self) -> Option<Op> {
        Op::of(&self.fields)
    }

    /// Do not treat an undecodable operation as an empty slot.
    pub(crate) fn has_intent(&self) -> bool {
        !matches!(self.field(op::FIELD), None | Some(SdkValue::Null))
    }

    pub(crate) fn maintenance_op(&self) -> Result<Option<Op>> {
        if !self.has_intent() {
            return Ok(None);
        }
        let held = self.op().filter(|op| {
            let owner = match op.to_record().get("owner") {
                None | Some(SdkValue::Null) => true,
                Some(value) => value
                    .get_int("pid")
                    .is_some_and(|pid| (1..=i64::from(i32::MAX)).contains(&pid)),
            };
            owner
                && !op.id().is_empty()
                && !op.name().is_empty()
                && !op.phase().is_empty()
                && matches!(
                    op.to_record().get("uncertain"),
                    None | Some(SdkValue::Bool(_))
                )
        });
        held.map(Some)
            .ok_or_else(|| invalid_input(format!("Store {} has a malformed op", self.name)))
    }

    /// Returns a copy with settled `op` recorded as `last_op { name, phase, at, outcome }`
    /// and the active `op` field removed.
    #[cfg(unix)]
    pub(crate) fn settle_op_as(self, op: &Op, outcome: &str, at_ms: i64) -> Self {
        self.without(op::FIELD)
            .with(LAST_OP, op.last_op(outcome, at_ms))
    }

    pub(crate) fn last_op_is(&self, call: &str) -> bool {
        self.field(LAST_OP).and_then(|v| v.get_text("name")) == Some(call)
    }

    /// Keep the history of a different operation.
    pub(crate) fn finish_op(self, call: &str) -> Self {
        let record = self.without(op::FIELD);
        if record.last_op_is(call) {
            record.without(LAST_OP)
        } else {
            record
        }
    }

    /// Refuses a lease or a Store call while a live process holds an exclusive
    /// `op` on the Store (`Busy`). Dead Store `op`s do not block calls.
    pub fn unblocked(&self) -> Result<()> {
        match self.op() {
            Some(op) if intent::exclusive(op.name()) || op.phase() == intent::WORKER_CLOSE => {
                self.refuse(&op)
            }
            _ => Ok(()),
        }
    }

    /// Recheck after settlement under the Store lock. An operation that
    /// arrived meanwhile may need recovery, even if its process just died.
    /// Only settlement can consume its evidence.
    pub(crate) fn require_settled(&self) -> Result<()> {
        let Some(held) = self.maintenance_op()? else {
            return Ok(());
        };
        self.refuse(&held)?;
        if held.phase() == intent::WORKER_CLOSE {
            return Err(in_use(format!(
                "Store {} has a pending host worker close fence",
                self.name
            )));
        }
        Err(layerfs_home::record::settle::busy(
            "Store",
            self.name(),
            &held,
            "its process ended and it is not settled yet",
        ))
    }

    /// Refuses a new operation while a live process's `op` holds the Store
    /// (`Busy`), whatever the operation. Dead Store `op`s do not refuse.
    pub fn unheld(&self) -> Result<()> {
        match self.op() {
            Some(op) => self.refuse(&op),
            _ => Ok(()),
        }
    }

    /// The refusal a running `op` makes of a new operation (`Busy`), with
    /// `next.op` set for the caller.
    fn refuse(&self, op: &Op) -> Result<()> {
        op.blocks_while_running("store", &self.name)
            .map_err(|refusal| with_next(refusal, op::FIELD, intent::shown(op)))
    }

    /// The machines attached to a PostgreSQL Store (its record's
    /// `attached`), in record order: the machines its Sandboxes may run on
    /// besides this computer, each dialling the Store's URL with its login.
    pub fn attached(&self) -> Vec<String> {
        text_items(self.field(ATTACHED))
            .map(str::to_owned)
            .collect()
    }

    /// Whether `machine` is attached to the Store.
    pub fn is_attached(&self, machine: &str) -> bool {
        text_items(self.field(ATTACHED)).any(|m| m == machine)
    }

    /// The record with `machine` attached (`attach`) or not; no
    /// `attached` field when none is.
    pub fn with_attached(self, machine: &str, attach: bool) -> Self {
        let mut machines: Vec<_> = text_items(self.field(ATTACHED))
            .filter(|m| *m != machine)
            .map(SdkValue::text)
            .collect();
        if attach {
            machines.push(SdkValue::text(machine));
        }
        self.with_list(ATTACHED, machines)
    }

    #[cfg(unix)]
    fn raw_links(&self) -> &[(String, SdkValue)] {
        match self.fields.get("backups") {
            Some(SdkValue::Map(links)) => links,
            _ => &[],
        }
    }

    #[cfg(unix)]
    pub(crate) fn has_links(&self) -> bool {
        !self.raw_links().is_empty()
    }

    #[cfg(unix)]
    /// The Store's link to each bucket, `(bucket, link)` in record order.
    pub fn links(&self) -> Vec<(String, StoreLink)> {
        let links = self.raw_links().iter();
        links
            .map(|(bucket, link)| (bucket.clone(), StoreLink::from_record(link.clone())))
            .collect()
    }

    #[cfg(unix)]
    /// The Store's link to `bucket`.
    pub fn link(&self, bucket: &str) -> Option<StoreLink> {
        let link = self.fields.get("backups").and_then(|b| b.get(bucket));
        link.cloned().map(StoreLink::from_record)
    }

    #[cfg(unix)]
    /// The record with its link to `bucket` set to `link`.
    pub fn with_link(mut self, bucket: &str, link: &StoreLink) -> Self {
        let links = with_field(self.take("backups"), bucket, link.to_record().clone());
        self.with("backups", links)
    }

    #[cfg(unix)]
    /// The record without a link to `bucket`, or `None` when it has none.
    pub fn without_link(mut self, bucket: &str) -> Option<Self> {
        let SdkValue::Map(mut links) = self.take("backups") else {
            return None;
        };
        let before = links.len();
        links.retain(|(b, _)| b != bucket);
        (links.len() != before).then(|| self.with("backups", SdkValue::Map(links)))
    }

    /// A new sqlite Store's record on `machine`: this record (its identity)
    /// with its machine, profile and creation time; its SQLite version is
    /// added once its file is made ([`Self::with`] `sqlite`).
    pub fn created_on(self, machine: &str) -> Self {
        self.with("machine", SdkValue::text(machine))
            .with("profile", SdkValue::text(PROFILE))
            .with("created", SdkValue::Int(disk::now_ms()))
    }

    /// A sqlite Store restored from a bucket as a new Store on `machine`,
    /// one whose calls run in this process.
    pub fn restored(name: &str, machine: &str, binding: &[u8], cursor: &[u8; 32]) -> Self {
        let fields = SdkValue::map([
            ("name", SdkValue::text(name)),
            ("kind", SdkValue::text("sqlite")),
            ("binding", SdkValue::Bytes(binding.to_vec())),
            ("cursor", SdkValue::Bytes(cursor.to_vec())),
        ]);
        Self::from_record(name, fields).created_on(machine)
    }

    /// A PostgreSQL Store `store.connect` records: its URL without a user
    /// or password, its user, the schema and `synchronous_commit` (its
    /// binding and cursor key are added once read).
    pub fn connected(
        name: &str,
        url: &str,
        user: &str,
        schema: &str,
        synchronous_commit: &str,
    ) -> Self {
        let fields = SdkValue::map([
            ("name", SdkValue::text(name)),
            ("kind", SdkValue::text("postgresql")),
            ("url", SdkValue::text(url)),
            ("user", SdkValue::text(user)),
            ("schema", SdkValue::text(schema)),
            ("synchronous_commit", SdkValue::text(synchronous_commit)),
            ("created", SdkValue::Int(disk::now_ms())),
        ]);
        Self::from_record(name, fields)
    }
}

/// The full URL of a PostgreSQL Store's record, with its login put in
/// now: what this computer and every attached machine dial.
pub fn url(record: &StoreRecord) -> Result<String> {
    let url = record.text("url").ok_or_else(|| {
        failed(format_args!(
            "PostgreSQL Store {}'s record has no url",
            record.name()
        ))
    })?;
    crate::backend::postgresql::login::dial(record, url)
}

/// Every Store record, by name.
pub fn stores(home: &Path) -> Result<Vec<StoreRecord>> {
    let mut found = Vec::new();
    for store in paths::names(&home.join("store")).map_err(failed)? {
        found.extend(StoreRecord::read(home, &store)?);
    }
    Ok(found)
}

#[cfg(unix)]
/// Removes the records of Store `name` whose record this build does not
/// read (no `kind`, one it does not know, or a `machine` that is not text):
/// under the home lock and the Store's, once nothing uses it, its record
/// and its projects' records go. Nothing it names is opened or deleted: any
/// other file in its folder (a Store file) stays where it is, and the
/// answer (`left`) says so, with the line that removes it.
pub(crate) fn forget_unread(
    home: &Path,
    name: &str,
    related: crate::Related,
) -> Result<Vec<String>> {
    let _lock = layerfs_home::lock::home::take(home)?;
    let _store = lock(home, name)?;
    let now = StoreRecord::of(home, name)?;
    if now.store_ref().is_ok() {
        return Err(conflict(format!(
            "Store {name}'s record changed meanwhile; nothing was removed"
        )));
    }
    now.require_settled()?;
    (related.store_idle)(home, name)?;
    let _users = crate::admin::open::lease::exclude_locked(home, name)?;
    std::fs::remove_file(paths::store_record(home, name)).map_err(failed)?;
    let projects = paths::store_dir(home, name).join("project");
    match std::fs::remove_dir_all(projects) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    layerfs_home::record::generation::moved(home);
    let file = paths::store_file(home, name);
    if !file.exists() {
        return Ok(Vec::new());
    }
    let shown = shell_word(&file.display().to_string());
    Ok(vec![format!(
        "Store {name}'s file {} was kept, since its record was not read: `rm -f {shown}*` \
         removes it and its -wal and -shm files",
        file.display()
    )])
}

#[cfg(unix)]
/// Store `name`'s folder when no record names it, under the home lock,
/// before a call makes Store `name` (`store.create`, a new
/// `store.connect`): the ended restore folders are swept first, which
/// removes what a killed new-Store restore left there once its folder
/// proves the Store file its own (B10: the project records, then the link,
/// then the folder). Project records still there refuse `Exists`, so a
/// new Store never takes them over; the refusal names what the folder
/// holds, not a cause (a restore the sweep could not prove, a Store
/// removed in part, or anything else leaves the same), and ends with
/// `then`, what the call did not do.
pub(crate) fn unrecorded(home: &Path, name: &str, then: &str) -> Result<()> {
    let folder = paths::store_dir(home, name);
    if !folder.exists() {
        return Ok(());
    }
    crate::backup::jobs::staging::sweep(&home.join("store"));
    let projects = folder.join("project");
    if !projects.exists() {
        return Ok(());
    }
    let mut held = match paths::names(&projects) {
        Err(error) => format!("a project folder it could not list ({error})"),
        Ok(names) => match names.len() {
            0 => "a project folder with no project record".to_owned(),
            1 => format!("1 project record ({})", names[0]),
            count => {
                let more = if count > 5 { ", …" } else { "" };
                let shown = names[..count.min(5)].join(", ");
                format!("{count} project records ({shown}{more})")
            }
        },
    };
    let file = paths::store_file(home, name);
    if let Ok(meta) = std::fs::symlink_metadata(&file) {
        held.push_str(" and a Store file, store.sqlite");
        if let Some(restore) = restore_folder_of(home, &meta) {
            held.push_str(&format!(
                ", also in restore folder {}, which the sweep left (log/sweep.jsonl says why)",
                restore.display()
            ));
        }
    }
    Err(exists(format!(
        "{} has no Store record but holds {held}; {then}",
        folder.display()
    )))
}

#[cfg(unix)]
/// The restore folder (`store/.restore-*`) whose download is the file
/// `meta` describes, a hard link to it, when one is still there.
fn restore_folder_of(home: &Path, meta: &std::fs::Metadata) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let entries = std::fs::read_dir(home.join("store")).ok()?;
    entries.flatten().map(|entry| entry.path()).find(|dir| {
        let restore = dir
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(".restore-"));
        restore
            && std::fs::symlink_metadata(dir.join("store.sqlite"))
                .is_ok_and(|its| its.dev() == meta.dev() && its.ino() == meta.ino())
    })
}
