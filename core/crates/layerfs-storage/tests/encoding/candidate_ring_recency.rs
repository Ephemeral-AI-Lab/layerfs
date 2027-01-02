//! #88: of several ring entries sharing as many signature hashes with an
//! object, the newest is proposed. A file saved under a new name each time
//! should delta against its previous version, not the oldest one admitted.
use layerfs_content::ObjectId;
use layerfs_storage::{
    encoding::delta::candidates::Candidates,
    location::{ObjectLocation, SignatureRow, Source},
    StorageResult,
};
use std::collections::{BTreeMap, BTreeSet};

fn id(byte: u8) -> ObjectId {
    ObjectId::from_bytes(&[byte; 32]).unwrap()
}
fn numbered(n: u64) -> ObjectId {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&n.to_be_bytes());
    ObjectId::from_bytes(&bytes).unwrap()
}
/// A Store that has only the ring's rows, in stamp order.
struct Rows(Vec<SignatureRow>);
impl Source for Rows {
    fn location(&self, _: ObjectId, _: i64) -> StorageResult<Option<ObjectLocation>> {
        unreachable!("the ring asks for its rows alone")
    }
    fn pack_bytes(&self, _: i64) -> StorageResult<Vec<u8>> {
        unreachable!("the ring asks for its rows alone")
    }
    fn inode_values(&self, _: &[u32]) -> StorageResult<Vec<[u8; 73]>> {
        unreachable!("the ring asks for its rows alone")
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        Ok(self.0.clone())
    }
    fn write_signatures(&self, _: &[SignatureRow]) -> StorageResult<usize> {
        unreachable!("nothing is flushed")
    }
}
/// A sorted signature from eight hash values; `u64::MAX` is unused.
fn sig(mut hashes: [u64; 8]) -> [u64; 8] {
    hashes.sort_unstable();
    hashes
}

#[test]
fn an_equal_overlap_proposes_the_newer_entry_whatever_its_identity() {
    // Two entries reached through different hashes, each sharing three with
    // the query. The older one has the smaller identity, which used to win.
    let mut ring = Candidates::new().unwrap();
    ring.insert(id(1), sig([11, 12, 13, 101, 102, 103, 104, 105]));
    ring.insert(id(9), sig([14, 15, 16, 201, 202, 203, 204, 205]));
    let query = sig([11, 12, 13, 14, 15, 16, 301, 302]);
    assert_eq!(ring.find(id(50), &query), Some(id(9)));
    // A still newer entry with the same overlap takes over.
    ring.insert(id(5), sig([301, 302, 17, 401, 402, 403, 404, 405]));
    let query = sig([11, 12, 14, 15, 301, 302, 501, 502]);
    assert_eq!(ring.find(id(50), &query), Some(id(5)));
}

#[test]
fn a_higher_overlap_still_wins_over_a_newer_entry() {
    let mut ring = Candidates::new().unwrap();
    ring.insert(id(9), sig([11, 12, 13, 14, 101, 102, 103, 104]));
    ring.insert(id(1), sig([15, 16, 201, 202, 203, 204, 205, 206]));
    let query = sig([11, 12, 13, 14, 15, 16, 301, 302]);
    assert_eq!(ring.find(id(50), &query), Some(id(9)));
    // The object itself is never its own candidate.
    assert_eq!(ring.find(id(9), &query), Some(id(1)));
}

#[test]
fn recency_follows_insertion_across_the_ring_wrap() {
    let mut ring = Candidates::new().unwrap();
    ring.insert(id(1), sig([11, 12, 13, 101, 102, 103, 104, 105]));
    // Fill the ring with unrelated entries until it wraps past the first slot
    // and the first entry is overwritten; then two related entries remain.
    for n in 0..8_191_u64 {
        let base = 1_000_000 + n * 16;
        ring.insert(id(7), std::array::from_fn(|k| base + k as u64));
    }
    ring.insert(id(2), sig([11, 12, 13, 106, 107, 108, 109, 110]));
    ring.insert(id(3), sig([14, 15, 16, 111, 112, 113, 114, 115]));
    let query = sig([11, 12, 13, 14, 15, 16, 301, 302]);
    assert_eq!(ring.find(id(50), &query), Some(id(3)));
}

/// A winner this Save admitted is proposed as the entry it was stored against,
/// also after the ring dropped that entry. The entry is then no longer one an
/// earlier Save admitted, as a look at every slot says: what is stored against
/// it does not join the ring. The answer changes with the insertion that takes
/// the entry's slot, not before.
#[test]
fn a_winner_outlives_the_entry_it_was_stored_against() {
    let row = SignatureRow {
        slot: 0,
        stamp: 1,
        object_id: id(1),
        signature: [1; 32],
    };
    let mut ring = Candidates::load(&Rows(vec![row])).unwrap();
    ring.begin_save();
    let winner = sig([11, 12, 13, 14, 15, 16, 17, 18]);
    ring.admit(id(2), winner, id(1));
    for n in 0..8_190_u64 {
        ring.insert(
            id(7),
            std::array::from_fn(|k| 1_000_000 + n * 16 + k as u64),
        );
    }
    assert_eq!(ring.propose(id(9), &winner), Some(id(1)));
    assert!(ring.admitted_before_save(id(1)));
    assert_eq!(ring.earlier_entries(), [id(1)]);
    ring.insert(id(8), sig([31, 32, 33, 34, 35, 36, 37, 38]));
    assert_eq!(ring.propose(id(9), &winner), Some(id(1)));
    assert!(!ring.admitted_before_save(id(1)));
    assert!(ring.earlier_entries().is_empty());
}

/// Whether a proposal came from an earlier Save is asked once for each delta
/// (#544): the answer is that of a look at every slot, for a ring with gaps,
/// one that a Save fills past its end, and one id in two slots.
#[test]
fn an_entry_is_earlier_as_a_look_at_every_slot_says() {
    const SLOTS: u64 = 8_192;
    let signature = |n: u64| std::array::from_fn(|k| n * 16 + k as u64);
    for (persisted, inserted) in [
        (0, 10),
        (5, 0),
        (5, 3),
        (300, 9_000),
        (SLOTS + 100, 50),
        (SLOTS, SLOTS - 1),
        (SLOTS + 700, SLOTS + 1),
    ] {
        // Every seventh stamp has no row, and ids repeat after 6,000.
        let stamps = persisted.max(SLOTS) - SLOTS + 1..=persisted;
        let rows = stamps
            .filter(|stamp| stamp % 7 != 0)
            .map(|stamp| SignatureRow {
                slot: ((stamp - 1) % SLOTS) as usize,
                stamp,
                object_id: numbered(stamp % 6_000),
                signature: [stamp as u8; 32],
            });
        let rows = Rows(rows.collect());
        // Each slot's stamp and id, as the ring must hold them.
        let mut slots: BTreeMap<usize, (u64, ObjectId)> = rows
            .0
            .iter()
            .map(|row| (row.slot, (row.stamp, row.object_id)))
            .collect();
        let mut stamp = rows.0.last().map_or(0, |row| row.stamp);
        let floor = stamp;
        let mut ring = Candidates::load(&rows).unwrap();
        ring.begin_save();
        for n in 0..inserted {
            stamp += 1;
            let id = numbered(3_000 + n % 5_000);
            ring.insert(id, signature(n + 1));
            slots.insert(((stamp - 1) % SLOTS) as usize, (stamp, id));
        }
        let mut earlier: Vec<_> = slots.values().filter(|(at, _)| *at <= floor).collect();
        earlier.sort_unstable();
        let earlier: Vec<_> = earlier.into_iter().map(|(_, id)| *id).collect();
        assert_eq!(ring.earlier_entries(), earlier, "{persisted} {inserted}");
        let earlier: BTreeSet<_> = earlier.into_iter().collect();
        for n in (0..9_000).step_by(37) {
            let id = numbered(n);
            assert_eq!(
                ring.admitted_before_save(id),
                earlier.contains(&id),
                "{persisted} {inserted} {n}"
            );
        }
    }
}
