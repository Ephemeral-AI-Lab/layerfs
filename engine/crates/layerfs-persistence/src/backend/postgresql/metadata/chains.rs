//! `locate_chains` on PostgreSQL (#758, gate amendment design B): one chain
//! locate in at most two statements.
//!
//! 1. [`ROOTS`] probes every root through the unique id key, as `locate` does,
//!    and returns each located row with its raw ancestor list, then one row
//!    per distinct pack those rows name, with its directory copy.
//! 2. The lists are decoded here (D1 chained zigzag varints; decoding them in
//!    SQL costs about 2-3 us an entry, an order of magnitude over the probes).
//!    [`PACKS`] then reads, by `pack_id` primary key, the rows and directories
//!    of the member packs statement 1 did not return. It is skipped when there
//!    are none, so a wave without chains costs one statement.
//!
//! An ordinary read's statement 1 ([`WHOLE_PACKS_ALL`]) also returns bytes the
//! read needs next, so it needs no second round trip for them: small metadata
//! packs whole. A mount's reader that locates at most 32 objects asks with
//! [`CARRIED_PACKS`] instead, which adds of each chunk pack the groups the
//! located FULL chunks lie in ([`located_group_bytes`]).
//! Its rows are taken as they arrive ([`Transaction::typed_each`]), so that a
//! long reply is held once, not in the connection's buffers as well.
//!
//! The session keeps the pack rows both statements returned ([`ChainPacks`]),
//! so statement 2 reads only member packs it has not seen. A chain is left out (the reader then locates its bases level by
//! level, counted as an unhinted root) when its list is NULL (unrecorded),
//! malformed, longer than the root role's depth bound, or names a pack that
//! is not stored; it is never repaired or guessed. A FULL root (`''`) has no
//! chain.
use super::super::session::transaction::Transaction;
use crate::backend::error::BackendError;
use crate::backend::seam::pack_info;
use layerfs_content::{ObjectId, ObjectRole};
use layerfs_storage::{
    location::{
        ChainMember, LocatedChain, LocatedChains, LocatedObject, ObjectLocation, PackDirectory,
        PackInfo,
    },
    policy::{
        located_group_bytes, CANONICAL_LIMIT, DEPENDENCY_PACK_CACHE_BYTES, GROUP_COUNT_LIMIT,
        PACK_LIMIT, RECORD_COUNT_LIMIT,
    },
    port::{GroupTaker, LocatedGroups, PersistedPack, PersistenceError},
    StoragePolicy,
};
use postgres::{types::ToSql, Row};
use std::collections::{BTreeMap, BTreeSet};

/// Statement 1, `{schema}` substituted; `$1` root ids. Rows of kind 0 are located rows (`object_id, role,
/// canonical_length, group_number, record_number, pack_id, ancestors`),
/// rows of kind 1 their packs (`pack_id, directory, domain, digest,
/// length` from column 6). The bench's B5/B7/B8 rows take the same file.
pub(crate) const ROOTS: &str = include_str!("../../../../sql/postgresql/metadata/chain/roots.sql");
/// Statement 2, `{schema}` substituted; `$1` member pack ids.
pub(crate) const PACKS: &str = include_str!("../../../../sql/postgresql/metadata/chain/packs.sql");
/// Bounded whole-pack candidates in the same root flight as the locators: a
/// Save's, and those of a read that takes no chunk groups.
pub(crate) const WHOLE_PACKS: &str =
    include_str!("../../../../sql/postgresql/metadata/chain/whole_packs.sql");
pub(crate) const WHOLE_PACKS_ALL: &str =
    include_str!("../../../../sql/postgresql/metadata/chain/whole_packs_all.sql");
/// What a locate that may bring chunk groups carries beside the locators; `$2`
/// packs the reader holds, `$3` the bytes of whole packs and `$4` those of
/// chunk groups it takes at most, `$5` the chunk groups it holds,
/// `(pack_id << 16) + group_number`. A new connection's first executions take
/// half as long again as those of [`WHOLE_PACKS_ALL`], so no other locate sends
/// it. Only FULL rows (`ancestors = ''`) select carried groups or packs;
/// mixed packs carry their contiguous FULL group run (for groups `0..=255`).
/// Rows of kind 2 are whole metadata packs (`pack_id`, the body); rows
/// of kind 3, after them, the run of groups from the first to the last a chunk
/// pack's rows name, when they name every group between (`pack_id`, the groups,
/// their offset in `length`): an exact range, computed from the pack's
/// directory copy.
pub(crate) const CARRIED_PACKS: &str =
    include_str!("../../../../sql/postgresql/metadata/chain/carried_packs.sql");

/// Pack rows (descriptor and directory copy) chain locates returned, kept by
/// one session so statement 2 reads only member packs it has not seen: rows
/// of immutable packs, whose ids are never reused, kept per catalog
/// incarnation and within [`DEPENDENCY_PACK_CACHE_BYTES`] of directories,
/// cleared whole at the bound. Every pack a retained row's list names stays
/// stored, so a kept row stays true.
#[derive(Default)]
pub(crate) struct ChainPacks {
    incarnation: u64,
    rows: BTreeMap<i64, (PackInfo, Vec<u8>)>,
    bytes: usize,
}
impl ChainPacks {
    fn keep(&mut self, incarnation: u64, packs: &BTreeMap<i64, (PackInfo, Vec<u8>)>) {
        if self.incarnation != incarnation {
            *self = Self {
                incarnation,
                ..Self::default()
            };
        }
        for (id, row) in packs {
            if self.bytes + row.1.len() > DEPENDENCY_PACK_CACHE_BYTES {
                (self.rows, self.bytes) = Default::default();
            }
            if self.rows.insert(*id, row.clone()).is_none() {
                self.bytes += row.1.len();
            }
        }
    }
}

/// What a locate may answer beside rows and chains.
pub(crate) struct Joined<'a, 'b> {
    /// Packs the reader holds, sorted: none of them is returned.
    pub(crate) resident: &'a [i64],
    /// Whole metadata packs.
    pub(crate) bodies: &'a mut Vec<PersistedPack>,
    /// An ordinary read, not a Save's.
    pub(crate) read: bool,
    /// Where the chunk groups go; none are asked for without.
    pub(crate) groups: Option<GroupTaker<'b>>,
}

/// Statement 1's rows as they arrive: located rows until their packs are
/// known, the packs, and whole bodies.
#[derive(Default)]
struct Reply {
    located: Vec<(ObjectLocation, Option<Vec<u8>>)>,
    packs: BTreeMap<i64, (PackInfo, Vec<u8>)>,
    whole: Vec<(i64, Vec<u8>)>,
}
impl Reply {
    /// Moves the located rows to `rows`, each with its pack's descriptor as
    /// `locate` joins it, and their raw lists to `lists`.
    fn bind(
        &mut self,
        rows: &mut Vec<LocatedObject>,
        lists: &mut Vec<Option<Vec<u8>>>,
        mut unpacked: Option<&mut Vec<ObjectId>>,
    ) -> Result<(), BackendError> {
        for (location, list) in self.located.drain(..) {
            match (self.packs.get(&location.pack_id), unpacked.as_deref_mut()) {
                (Some((pack, _)), _) => {
                    let pack = *pack;
                    rows.push(LocatedObject { location, pack });
                    lists.push(list);
                }
                (None, Some(unpacked)) => unpacked.push(location.object_id),
                (None, None) => return Err(BackendError::Integrity),
            }
        }
        Ok(())
    }
}

/// One decoded list entry: pack id, group, record and canonical length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Entry {
    pub(crate) pack_id: i64,
    pub(crate) group_number: usize,
    pub(crate) record_number: usize,
    pub(crate) canonical_length: usize,
}

/// One LEB128 varint at `*at`; `None` when the list ends inside it or it does
/// not fit 64 bits.
fn varint(list: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *list.get(*at)?;
        *at += 1;
        let bits = u64::from(byte & 0x7f);
        if shift == 63 && bits > 1 {
            return None;
        }
        value |= bits << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Decodes one D1 list of a row stored in pack `own`: entries nearest base
/// first. `None` for a malformed list or an entry outside the port's bounds.
pub(crate) fn decode(own: i64, list: &[u8]) -> Option<Vec<Entry>> {
    let (mut at, mut previous, mut out) = (0usize, own, Vec::new());
    while at < list.len() {
        let zigzag = varint(list, &mut at)?;
        let delta = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
        let pack_id = previous.checked_add(delta).filter(|id| *id > 0)?;
        let group_number = usize::from(*list.get(at)?);
        at += 1;
        let record_number = usize::try_from(varint(list, &mut at)?).ok()?;
        let canonical_length = usize::try_from(varint(list, &mut at)?.checked_add(1)?).ok()?;
        if group_number >= GROUP_COUNT_LIMIT
            || record_number >= RECORD_COUNT_LIMIT
            || canonical_length > CANONICAL_LIMIT
        {
            return None;
        }
        out.push(Entry {
            pack_id,
            group_number,
            record_number,
            canonical_length,
        });
        previous = pack_id;
    }
    Some(out)
}

/// The members a chain of `role` may carry under `policy`, as the reader
/// bounds them.
fn depth(policy: &StoragePolicy, role: ObjectRole) -> usize {
    usize::from(match role {
        ObjectRole::Chunk => policy.chunk_delta_max_depth(),
        ObjectRole::InodeLeaf => policy.metadata_delta_max_depth(),
        _ => policy.whole_file_delta_max_depth(),
    })
}

fn get<'a, T: postgres::types::FromSql<'a>>(row: &'a Row, index: usize) -> Result<T, BackendError> {
    row.try_get(index).map_err(|_| BackendError::Integrity)
}

fn number(row: &Row, index: usize) -> Result<usize, BackendError> {
    usize::try_from(get::<i64>(row, index)?).map_err(|_| BackendError::Integrity)
}

/// One located row (kind 0) and its raw list.
fn located_row(row: &Row) -> Result<(ObjectLocation, Option<Vec<u8>>), BackendError> {
    let object_id =
        ObjectId::from_bytes(get::<&[u8]>(row, 1)?).map_err(|_| BackendError::Integrity)?;
    let code = u8::try_from(number(row, 2)?).map_err(|_| BackendError::Integrity)?;
    let location = ObjectLocation {
        object_id,
        role: ObjectRole::from_code(code).map_err(|_| BackendError::Integrity)?,
        canonical_length: number(row, 3)?,
        pack_id: get(row, 6)?,
        group_number: number(row, 4)?,
        record_number: number(row, 5)?,
        base: None,
    };
    Ok((location, get(row, 7)?))
}

/// One pack row (`pack_id, directory, domain, digest, length` from column
/// `at`) as its descriptor and directory copy.
fn pack_row(row: &Row, at: usize) -> Result<(PackInfo, Vec<u8>), BackendError> {
    let get = |index| -> Result<i64, BackendError> {
        row.try_get(at + index).map_err(|_| BackendError::Integrity)
    };
    let directory: Vec<u8> = row.try_get(at + 1).map_err(|_| BackendError::Integrity)?;
    let digest: Vec<u8> = row.try_get(at + 3).map_err(|_| BackendError::Integrity)?;
    Ok((pack_info(get(0)?, get(2)?, &digest, get(4)?)?, directory))
}

/// Locates `roots` like `locate` into `rows` and returns the chains of the
/// located delta roots with the directories of every pack named; `kept` is
/// the session's [`ChainPacks`] at catalog `incarnation`. A located row
/// whose pack row is gone refuses the call, or, given `unpacked` (a
/// per-object demand, #818 H5), is left out of `rows` and listed there.
#[allow(clippy::too_many_arguments)]
pub(crate) fn locate_chains(
    tx: &Transaction<'_>,
    policy: &StoragePolicy,
    (kept_packs, incarnation): (&std::sync::Mutex<ChainPacks>, u64),
    roots: &[ObjectId],
    rows: &mut Vec<LocatedObject>,
    chains: &mut LocatedChains,
    joined: Option<Joined<'_, '_>>,
    unpacked: Option<&mut Vec<ObjectId>>,
) -> Result<(), PersistenceError> {
    let ids: Vec<Vec<u8>> = roots
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| id.as_bytes().to_vec())
        .collect();
    let bound = ids.len() as u64 * 40;
    let text = |tail| format!("{ROOTS}\n{tail}").replace("{schema}", tx.schema);
    // The bytes of chunk groups the reply may bring.
    let limit = match &joined {
        Some(joined) if joined.groups.is_some() => located_group_bytes(ids.len()),
        _ => 0,
    };
    // The statement and how many parameters it takes.
    let (sql, count) = match &joined {
        None => (ROOTS.replace("{schema}", tx.schema), 1),
        Some(_) if limit > 0 => (text(CARRIED_PACKS), 5),
        Some(joined) if joined.read => (text(WHOLE_PACKS_ALL), 3),
        Some(_) => (text(WHOLE_PACKS), 3),
    };
    let (resident, bodies, mut groups) = match joined {
        Some(joined) => (joined.resident, Some(joined.bodies), joined.groups),
        None => (Default::default(), None, None),
    };
    // `$5` names a chunk group the read holds by its pack and number.
    let held: Vec<i64> = (groups.iter().flat_map(|groups| groups.held))
        .map(|(pack, group)| (pack << 16) + *group as i64)
        .collect();
    let (whole, limit) = (PACK_LIMIT as i64, limit as i64);
    let every: [&(dyn ToSql + Sync); 5] = [&ids, &resident, &whole, &limit, &held];
    let params = &every[..count];
    let bound = bound
        + 8 * match count {
            1 => 0,
            3 => resident.len() + 1,
            _ => resident.len() + held.len() + 2,
        } as u64;
    let (mut reply, mut lists) = (Reply::default(), Vec::new());
    tx.typed_each(&sql, params, bound, |row| -> Result<(), PersistenceError> {
        match get::<i32>(row, 0)? {
            0 => reply.located.push(located_row(row)?),
            1 => {
                let (info, directory) = pack_row(row, 6)?;
                reply.packs.insert(info.pack_id, (info, directory));
            }
            2 if bodies.is_some() => reply.whole.push((get(row, 6)?, get(row, 7)?)),
            3 => {
                let taker = groups.as_mut().ok_or(BackendError::Integrity)?;
                // The statement returns every pack before the first groups.
                let id: i64 = get(row, 6)?;
                let (pack, directory) = reply.packs.get(&id).ok_or(BackendError::Integrity)?;
                taker.groups.push(LocatedGroups {
                    pack: *pack,
                    directory: directory.clone(),
                    offset: number(row, 10)?,
                    bytes: get(row, 7)?,
                });
            }
            _ => return Err(BackendError::Integrity.into()),
        }
        Ok(())
    })?;
    if let Some(bodies) = bodies {
        for (id, body) in std::mem::take(&mut reply.whole) {
            let (info, _) = reply.packs.get(&id).ok_or(BackendError::Integrity)?;
            bodies.push(PersistedPack::authenticate(*info, body)?);
        }
    }
    // Every located row's pack came back with it, as `locate` joins it.
    reply.bind(rows, &mut lists, unpacked)?;
    let mut packs = reply.packs;
    // Decode every recorded list; a chain that cannot be served is dropped.
    let mut decoded: Vec<Option<Vec<Entry>>> = Vec::with_capacity(rows.len());
    let mut missing = BTreeSet::new();
    for (row, list) in rows.iter().zip(&lists) {
        let entries = list
            .as_deref()
            .filter(|list| !list.is_empty())
            .and_then(|list| decode(row.location.pack_id, list))
            .filter(|entries| entries.len() <= depth(policy, row.location.role));
        if let Some(entries) = &entries {
            missing.extend(
                entries
                    .iter()
                    .map(|entry| entry.pack_id)
                    .filter(|id| !packs.contains_key(id)),
            );
        }
        decoded.push(entries);
    }
    {
        let cache = kept_packs.lock().map_err(|_| BackendError::Integrity)?;
        if cache.incarnation == incarnation {
            missing.retain(|id| match cache.rows.get(id) {
                Some(row) => {
                    packs.insert(*id, row.clone());
                    false
                }
                None => true,
            });
        }
    }
    if !missing.is_empty() {
        let ids: Vec<i64> = missing.into_iter().collect();
        let sql = PACKS.replace("{schema}", tx.schema);
        for row in tx.typed(&sql, &[&ids], ids.len() as u64 * 8)? {
            let (info, directory) = pack_row(&row, 0)?;
            packs.insert(info.pack_id, (info, directory));
        }
    }
    kept_packs
        .lock()
        .map_err(|_| BackendError::Integrity)?
        .keep(incarnation, &packs);
    let (mut named, mut chained) = (BTreeSet::new(), BTreeSet::new());
    for (row, entries) in rows.iter().zip(decoded) {
        named.insert(row.location.pack_id);
        let Some(entries) = entries else { continue };
        // One chain per root, as the port allows; a second row of an id
        // (refused by the doctor) adds none.
        if !chained.insert(row.location.object_id) {
            continue;
        }
        // A reader keeps thousands of chains: each has the room it needs.
        let mut members = Vec::with_capacity(entries.len());
        members.extend(entries.iter().map_while(|entry| {
            packs.get(&entry.pack_id).map(|(pack, _)| ChainMember {
                object_id: None,
                pack: *pack,
                group_number: entry.group_number,
                record_number: entry.record_number,
                canonical_length: entry.canonical_length,
            })
        }));
        // A pack no longer stored leaves its chain out.
        if members.len() < entries.len() {
            continue;
        }
        named.extend(members.iter().map(|member| member.pack.pack_id));
        chains.chains.push(LocatedChain {
            root: row.location.object_id,
            members,
        });
    }
    chains
        .directories
        .extend(named.into_iter().filter_map(|id| {
            packs
                .remove(&id)
                .map(|(pack, prefix)| PackDirectory { pack, prefix })
        }));
    Ok(())
}
