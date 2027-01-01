//! Where the readers of one Store found its whole files, told to each other.
//!
//! A mount lends each demand whichever of its Store readers is idle, so the
//! reader asked for a file's bytes is often not the one that located the file
//! for its length, and would ask the Store again where it lies. On a network
//! that is a round trip of its own: close to half of all those of a first
//! `git status`, and of eight programs reading small files.
//!
//! The table has a fixed size and no lock: nobody waits for it, and a place
//! that finds no room takes that of another. A place is four words, written
//! and read one at a time. The two that name the object have the other two
//! mixed in, so what is read while another place is being written names no
//! object, and counts as nothing told.
//!
//! What is told is a row its reader located, with the chain that came with it
//! when the file is stored as a delta. Such a row stays as it is for as long as
//! the Store's generation, which is part of the name, so it is worth what a
//! locator of the reader's own is. Neither outlives a read that failed as one
//! with a wrong row does ([`Fetch::doubt`]), and what was told of a file goes
//! as well when a hint of its chain proves stale ([`Fetch::forget_hints`]).
use super::{
    super::Fetch,
    hints::{hint_failure, Hints},
};
use crate::{
    location::{ChainMember, LocatedChain, LocatedChains, LocatedObject, ObjectLocation, PackInfo},
    StorageError, StorageResult,
};
use layerfs_content::{ObjectId, ObjectRole};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

/// Places in the table, 256 KiB of them, and how many an object may lie in.
const PLACES: usize = 8 * 1024;
const WAYS: usize = 4;
/// The most bases a file is told with, each in a place of its own.
const BASES: usize = 8;
/// Widths of a record's and a group's number in the word that also holds the
/// pack's id, and of a length in the word that also holds the number of bases.
const RECORD_BITS: u32 = 13;
const GROUP_BITS: u32 = 8;
const LENGTH_BITS: u32 = 32;

/// The table one Store's pooled readers share ([`crate::Storage::sharing_places`]).
pub struct SharedPlaces(Box<[[AtomicU64; 4]]>);

/// What a place says: the word of its pack, group and record, and the
/// object's canonical length; a file's own place also how many bases it has.
type Told = (u64, u64);

/// What a place is told under: a file in one generation of the Store, and the
/// file itself (0) or its base of that depth.
struct Name([u64; 2], usize);
impl Name {
    fn new(id: &ObjectId, generation: u64, depth: usize) -> Self {
        let word = |at: usize| {
            let bytes = id.as_bytes()[at * 8..][..8].try_into();
            u64::from_le_bytes(bytes.expect("eight of an identity's bytes"))
        };
        let set = (word(2) as usize).wrapping_add(depth) % (PLACES / WAYS);
        Self([word(0) ^ generation, word(1) ^ depth as u64], set)
    }
}

impl SharedPlaces {
    fn ways(&self, name: &Name) -> &[[AtomicU64; 4]] {
        &self.0[name.1 * WAYS..][..WAYS]
    }
    /// What the place `way` tells under `name`.
    fn told(way: &[AtomicU64; 4], name: &Name) -> Option<Told> {
        let [first, second, at, length] = way.each_ref().map(|word| word.load(Relaxed));
        (at != 0 && [first ^ at, second ^ length] == name.0).then_some((at, length))
    }
    fn find(&self, name: &Name) -> Option<Told> {
        (self.ways(name).iter()).find_map(|way| Self::told(way, name))
    }
    fn forget(&self, name: &Name) {
        for way in self.ways(name) {
            if Self::told(way, name).is_some() {
                way[2].store(0, Relaxed);
            }
        }
    }
    fn tell(&self, name: &Name, (at, length): Told) {
        if self.find(name).is_some() {
            return;
        }
        let ways = self.ways(name);
        let free = ways.iter().position(|way| way[2].load(Relaxed) == 0);
        let way = &ways[free.unwrap_or(name.0[0] as usize % WAYS)];
        let words = [name.0[0] ^ at, name.0[1] ^ length, at, length];
        for (word, value) in way.iter().zip(words) {
            word.store(value, Relaxed);
        }
    }
}
impl Default for SharedPlaces {
    fn default() -> Self {
        Self((0..PLACES).map(|_| Default::default()).collect())
    }
}

/// The word of a pack, group and record; none when one is too large for it.
fn pack_word((pack, group, record): (i64, usize, usize)) -> Option<u64> {
    let (pack, group, record) = (u64::try_from(pack).ok()?, group as u64, record as u64);
    let fits = pack >> (64 - RECORD_BITS - GROUP_BITS) == 0
        && group >> GROUP_BITS == 0
        && record >> RECORD_BITS == 0;
    let group = (pack << GROUP_BITS) | group;
    fits.then_some((group << RECORD_BITS) | record)
}
/// A told position in a pack whose directory `hints` has, by the names a
/// chain's member gives it, and the bases its length word counts.
fn position((at, length): Told, hints: &Hints) -> Option<(ChainMember, usize)> {
    let pack: PackInfo = hints.pack_of_directory((at >> (GROUP_BITS + RECORD_BITS)) as i64)?;
    let member = ChainMember {
        object_id: None,
        pack,
        group_number: (at >> RECORD_BITS) as usize % (1 << GROUP_BITS),
        record_number: at as usize % (1 << RECORD_BITS),
        canonical_length: (length % (1 << LENGTH_BITS)) as usize,
    };
    Some((member, (length >> LENGTH_BITS) as usize))
}

impl Fetch {
    fn shared_places(&self) -> Option<(&SharedPlaces, u64)> {
        let generation = self.metadata.captured_locator_generation();
        self.places.as_deref().zip(generation)
    }
    /// A mount's demand for `ids` ended with `error`. When a row that says
    /// something wrong may have caused it, this reader forgets where anything
    /// lies and the table where these do, so the next read asks the Store: a
    /// row that was put right is found.
    pub(crate) fn doubt(&self, ids: &[ObjectId], error: &StorageError) {
        let content = matches!(error, StorageError::Integrity(_) | StorageError::Content(_));
        if !content && !hint_failure(error) {
            return;
        }
        self.locators.borrow_mut().clear();
        self.untell(ids);
    }
    /// Takes back what the readers told each other of `files`: their own places
    /// and those of their bases, which would never be told anew while one is
    /// there.
    pub(super) fn untell<'a>(&self, files: impl IntoIterator<Item = &'a ObjectId>) {
        let Some((places, generation)) = self.shared_places() else {
            return;
        };
        for id in files {
            for depth in 0..=BASES {
                places.forget(&Name::new(id, generation, depth));
            }
        }
    }
    /// Tells the other readers where the whole files of `rows` lie, and the
    /// bases of those stored as deltas.
    pub(super) fn tell_places(&self, rows: &[LocatedObject], answer: &LocatedChains) {
        let Some((places, generation)) = self.shared_places() else {
            return;
        };
        let chains: BTreeMap<_, _> = (answer.chains.iter())
            .map(|chain| (chain.root, &chain.members[..]))
            .collect();
        for row in rows.iter().map(|row| &row.location) {
            let bases = chains.get(&row.object_id).copied().unwrap_or_default();
            if row.role != ObjectRole::WholeFile || bases.len() > BASES {
                continue;
            }
            // The file's own place is told last: it says how many bases it has.
            let own = (row.pack_id, row.group_number, row.record_number);
            let length = (bases.len() << LENGTH_BITS) | row.canonical_length;
            let bases = bases.iter().map(|base| {
                let at = (base.pack.pack_id, base.group_number, base.record_number);
                (at, base.canonical_length)
            });
            let told: Option<Vec<Told>> = [(own, length)]
                .into_iter()
                .chain(bases)
                .map(|(at, length)| Some((pack_word(at)?, length as u64)))
                .collect();
            for (depth, told) in told.unwrap_or_default().into_iter().enumerate().rev() {
                places.tell(&Name::new(&row.object_id, generation, depth), told);
            }
        }
    }
    /// Moves to `found` those whole-file ids of `keys` that another reader
    /// told of. Unlike [`Self::told_locations`], this needs no pack directory
    /// copy because [`crate::read::Scan`] reads the pack header and hashes
    /// every rebuilt object itself.
    pub(in crate::read) fn told_places(
        &self,
        keys: &mut Vec<ObjectId>,
        mut found: impl FnMut(ObjectId, crate::read::Place),
    ) {
        let Some((places, generation)) = self.shared_places() else {
            return;
        };
        keys.retain(|id| {
            let Some((at, length)) = places.find(&Name::new(id, generation, 0)) else {
                return true;
            };
            let place = crate::read::Place {
                pack: (at >> (GROUP_BITS + RECORD_BITS)) as i64,
                canonical: length as u32,
                group: ((at >> RECORD_BITS) & ((1 << GROUP_BITS) - 1)) as u16,
                record: (at & ((1 << RECORD_BITS) - 1)) as u16,
                role: ObjectRole::WholeFile,
            };
            found(*id, place);
            false
        });
    }
    /// A told delta base place at `depth` (`1..=BASES`) under leaf `root_id` (`H103`).
    pub(in crate::read) fn told_base_place(
        &self,
        root_id: &ObjectId,
        depth: usize,
    ) -> Option<crate::read::Place> {
        if depth == 0 || depth > BASES {
            return None;
        }
        let (places, generation) = self.shared_places()?;
        let (at, length) = places.find(&Name::new(root_id, generation, depth))?;
        Some(crate::read::Place {
            pack: (at >> (GROUP_BITS + RECORD_BITS)) as i64,
            canonical: length as u32,
            group: ((at >> RECORD_BITS) & ((1 << GROUP_BITS) - 1)) as u16,
            record: (at & ((1 << RECORD_BITS) - 1)) as u16,
            role: ObjectRole::WholeFile,
        })
    }
    /// Moves to `rows` those of `missing` that another reader told of and whose
    /// pack's directory this one has, and keeps the chains told with them:
    /// their groups can be read at once.
    pub(super) fn told_locations(
        &self,
        missing: &mut BTreeSet<ObjectId>,
        rows: &mut Vec<LocatedObject>,
    ) -> StorageResult<()> {
        let Some((places, generation)) = self.shared_places() else {
            return Ok(());
        };
        let (mut told, mut answer) = (BTreeMap::new(), LocatedChains::default());
        let before = rows.len();
        let hints = self.hints.borrow();
        let place = |id: &ObjectId, depth: usize| {
            position(places.find(&Name::new(id, generation, depth))?, &hints)
        };
        missing.retain(|id| {
            let Some((own, depth)) = place(id, 0) else {
                return true;
            };
            // As in the Store's answer: the chain is kept.
            let mut members = Vec::with_capacity(depth);
            members.extend((1..=depth).map_while(|at| Some(place(id, at)?.0)));
            if members.len() < depth {
                return true;
            }
            let location = ObjectLocation {
                object_id: *id,
                role: ObjectRole::WholeFile,
                canonical_length: own.canonical_length,
                pack_id: own.pack.pack_id,
                group_number: own.group_number,
                record_number: own.record_number,
                base: None,
            };
            let pack = own.pack;
            rows.push(LocatedObject { location, pack });
            told.insert(*id, location.role);
            if !members.is_empty() {
                answer.chains.push(LocatedChain { root: *id, members });
            }
            false
        });
        drop(hints);
        if !told.is_empty() {
            self.check_chains(&told, &answer)?;
            self.install_chains(&rows[before..], answer);
        }
        Ok(())
    }
}
