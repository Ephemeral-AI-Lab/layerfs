//! The one settle core (stopfix J1): how a call that takes an entity's
//! record turns a dead operation's `op` into `last_op`, for every entity
//! (a Store, a project, a machine, a Sandbox). Each entity says only how to
//! read and write its record and what its truth decides ([`Entity`]); the
//! order, the locks and the rules live here, once:
//!
//! 1. read the record without a lock; no `op`, or a live owner: done;
//! 2. `decide`, outside every lock. It writes no record: what it may write
//!    is only forward work its truth needs, right whatever is decided and
//!    safe to repeat (a `project.init`'s decide forks a missing `main` in
//!    the Store and discards the Init's staged copy: here, or on a worker
//!    in the same `project.settle` call that reads the truth).
//!    [`Decision::Live`] and [`Decision::CannotTell`] keep the `op` and
//!    refuse (S3), except that a [`Reach::Records`] caller (a lease or a
//!    mount) keeps a `CannotTell` for the next write call, since a dead
//!    `op` blocks nothing;
//! 3. under the locks the entity names ([`Hold`]), once: when the record is
//!    the one `decide` read and still holds that `op`, the decision is
//!    written; when the record changed with that `op` still in it the call
//!    is refused `Conflict` (no second decision, no loop); when another call
//!    settled that `op` meanwhile, the current record is answered. Records
//!    other than the entity's own that the write touches (a restore's
//!    project entries) are read by `apply`, under these locks, never taken
//!    from `decide`, so [`Entity::same`] needs to compare only the entity's
//!    record;
//! 4. every failure to write reaches the caller (S4).
use crate::lock::{entity::EntityLock, home};
use crate::record::intent::Op;
use crate::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// How far an entity's `decide` may reach for its truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Records and cheap file identity only: the lease and mount paths. A
    /// truth that needs a worker or a provider is [`Decision::CannotTell`].
    Records,
    /// Workers and providers too: write and maintenance calls.
    Calls,
}

/// Which locks the write of a decision holds, taken in the home's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// The entity's own lock (a Store's or a Sandbox's).
    Entity,
    /// The home lock, then the entity's (a restore's project records too).
    HomeThenEntity,
    /// The home lock alone (machine and project records).
    Home,
}

/// What an entity's truth says about a dead owner's `op`.
pub enum Decision<C> {
    /// The operation still runs (a worker or a provider says so): the
    /// refusal to answer, normally [`busy`].
    Live(SdkRefusal),
    /// The truth cannot be read with this reach: the refusal a write call
    /// answers.
    CannotTell(SdkRefusal),
    /// The old state is the truth; `C` names what the operation left.
    Before(C),
    /// The new state is the truth; `C` holds the record's changes and what
    /// the operation left.
    After(C),
}

/// One entity's part of settling: its record, its truth and its write.
pub trait Entity {
    /// The entity's record.
    type Record;
    /// What a decision writes besides `last_op`.
    type Change;
    /// The home the entity lives in.
    fn home(&self) -> &Path;
    /// The entity's record, `None` once it is gone.
    fn read(&self) -> Result<Option<Self::Record>>;
    /// The operation `record` holds.
    fn op(&self, record: &Self::Record) -> Option<Op>;
    /// Whether `now` is still the record `decided` was read from.
    fn same(&self, decided: &Self::Record, now: &Self::Record) -> bool;
    /// Which locks writing a decision on `op` holds.
    fn hold(&self, op: &Op) -> Hold;
    /// Takes the entity's own lock.
    fn lock(&self, stop: Option<&AtomicBool>) -> Result<EntityLock>;
    /// What the entity's truth says about dead `op` in `record`, with no
    /// lock held; it writes no record (module, step 2).
    fn decide(
        &self,
        record: &Self::Record,
        op: &Op,
        reach: Reach,
    ) -> Result<Decision<Self::Change>>;
    /// Writes `change` over `now`, which still holds `op`: `op` becomes
    /// `last_op` with outcome `stopped`. Any other record it writes it reads
    /// here, under [`Entity::hold`]'s locks (module, step 3). Answers the
    /// record written.
    fn apply(&self, now: Self::Record, op: &Op, change: Self::Change) -> Result<Self::Record>;
}

/// Settles a dead `op` on `entity` (see the module): answers the record as
/// it stands afterwards, `None` when there is none.
pub fn settle<E: Entity>(
    entity: &E,
    reach: Reach,
    stop: Option<&AtomicBool>,
) -> Result<Option<E::Record>> {
    let Some(read) = entity.read()? else {
        return Ok(None);
    };
    let Some(op) = entity.op(&read).filter(|op| !op.owner_alive()) else {
        return Ok(Some(read));
    };
    let change = match entity.decide(&read, &op, reach)? {
        Decision::Live(refusal) => return Err(refusal),
        Decision::CannotTell(_) if reach == Reach::Records => return Ok(Some(read)),
        Decision::CannotTell(refusal) => return Err(refusal),
        Decision::Before(change) | Decision::After(change) => change,
    };
    let hold = entity.hold(&op);
    let _home = match hold {
        Hold::Home | Hold::HomeThenEntity => Some(home::take_stoppable(entity.home(), stop)?),
        Hold::Entity => None,
    };
    let _entity = match hold {
        Hold::Entity | Hold::HomeThenEntity => Some(entity.lock(stop)?),
        Hold::Home => None,
    };
    let Some(now) = entity.read()? else {
        return Ok(None);
    };
    if entity.op(&now).is_none_or(|held| held.id() != op.id()) {
        return Ok(Some(now));
    }
    if !entity.same(&read, &now) {
        return Err(conflict(&op));
    }
    let written = entity.apply(now, &op, change)?;
    Op::clear_ended_in_process(op.id());
    Ok(Some(written))
}

/// The refusal for a dead owner's `op` on entity `kind` `name` that may
/// still run (`why`): `Busy`, the `op` kept, with `{entity, phase, op}`.
pub fn busy(kind: &str, name: &str, op: &Op, why: &str) -> SdkRefusal {
    let mut refusal = refused(
        "Busy",
        format!(
            "{kind} {name} is busy: {} ({}, phase {}) may still run: {why}",
            op.name(),
            op.id(),
            op.phase()
        ),
    );
    refusal.detail = SdkValue::map([
        (
            "entity",
            SdkValue::map([
                ("kind", SdkValue::text(kind)),
                ("name", SdkValue::text(name)),
            ]),
        ),
        ("phase", SdkValue::text(op.phase())),
        ("op", SdkValue::text(op.id())),
    ]);
    refusal
}

fn conflict(op: &Op) -> SdkRefusal {
    refused(
        "Conflict",
        format!(
            "the record changed while its ended {} ({}) was being settled; nothing was settled",
            op.name(),
            op.id()
        ),
    )
}
