//! A mapped winner names its original proposal. Its admission flag must
//! reflect the live ring even after that proposal has been evicted.
//! Only an unmapped direct hit can use the age of the matching slot.
use layerfs_content::ObjectId;
use layerfs_storage::{
    encoding::delta::candidates::Candidates,
    location::{ObjectLocation, SignatureRow, Source},
    StorageResult,
};
use std::cell::RefCell;

/// The ring holds 8,192 slots; the private constant is not exported, so the
/// tests name it directly, as `candidate_ring_recency` does.
const SLOTS: usize = 8_192;

fn id(byte: u8) -> ObjectId {
    ObjectId::from_bytes(&[byte; 32]).unwrap()
}
/// A sorted signature. Each entry uses a disjoint set of low hashes so a query
/// over one entry's hashes reaches that entry and no other.
fn sig(hashes: [u64; 8]) -> [u64; 8] {
    let mut sorted = hashes;
    sorted.sort_unstable();
    sorted
}

/// The smallest `Source` a loaded ring needs: it persists the signature rows a
/// flush writes and hands them back on load, so a Save can take a real floor.
struct RingStore(RefCell<Vec<SignatureRow>>);
impl Source for RingStore {
    fn ordered_dependencies(&self) -> bool {
        false
    }
    fn location(&self, _: ObjectId, _: i64) -> StorageResult<Option<ObjectLocation>> {
        Ok(None)
    }
    fn pack_bytes(&self, _: i64) -> StorageResult<Vec<u8>> {
        unreachable!("a ring test reads no pack")
    }
    fn inode_values(&self, _: &[u32]) -> StorageResult<Vec<[u8; 73]>> {
        unreachable!("a ring test reads no leaf")
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        Ok(self.0.borrow().clone())
    }
    fn write_signatures(&self, rows: &[SignatureRow]) -> StorageResult<usize> {
        self.0.borrow_mut().extend_from_slice(rows);
        Ok(rows.len())
    }
}

/// A ring loaded from `store`, with a Save open, holding the entries `seed`
/// inserted before the Save. Loading is what gives the ring a Save floor, so the
/// scan and the flag have something to measure.
fn loaded_ring(store: &RingStore, seed: &[(ObjectId, [u64; 8])]) -> Candidates {
    let mut ring = Candidates::new().unwrap();
    for (id, signature) in seed {
        ring.insert(*id, *signature);
    }
    ring.flush(store).unwrap();
    let mut ring = Candidates::load(store).unwrap();
    ring.begin_save();
    ring
}
/// The mapped flag equals the slot scan while the proposal still holds a slot the
/// Save began with, so an earlier-Save proposal is still "before this Save".
#[test]
fn mapped_flag_equals_the_scan_for_an_earlier_save_proposal() {
    let store = RingStore(RefCell::new(Vec::new()));
    // The proposal is inserted and flushed before the Save begins, so the scan
    // says it is a published-before-Save entry.
    let proposal = id(1);
    let proposal_sig = sig([10, 20, 30, 40, 50, 60, 70, 80]);
    let mut ring = loaded_ring(&store, &[(proposal, proposal_sig)]);
    assert!(
        ring.admitted_before_save(proposal),
        "the proposal holds a slot admitted before this Save"
    );

    // A winner W of this Save is stored against the proposal and admitted; `admit`
    // records the proposal's identity.
    let winner = id(2);
    let winner_sig = sig([10, 20, 111, 121, 131, 141, 151, 161]);
    ring.admit(winner, winner_sig, proposal);

    // Proposing the winner again reaches the mapped path (the winner is in
    // `admitted`). The flag it carries must equal the scan's answer for the
    // proposal, not a constant.
    let (mapped_id, mapped_earlier) = ring
        .propose_with_admission(id(9), &winner_sig)
        .expect("the ring re-proposes the winner's stored entry");
    assert_eq!(mapped_id, proposal, "the mapped proposal is the stored one");
    assert_eq!(
        mapped_earlier,
        ring.admitted_before_save(proposal),
        "the mapped flag equals the slot scan"
    );
    assert!(
        mapped_earlier,
        "an earlier-Save proposal is admitted-before-Save"
    );
}

/// The mapped flag stays equal to the scan as a busy Save fills the ring, and a
/// this-Save proposal is refused by both (the gate that keeps an intermediate
/// version from being sealed early, #88). A fresh Save clears the map and moves
/// the floor; the scan then reports nothing before it.
#[test]
fn mapped_flag_stays_equal_to_the_scan_while_the_save_runs() {
    let store = RingStore(RefCell::new(Vec::new()));
    let proposal = id(1);
    let proposal_sig = sig([10, 20, 30, 40, 50, 60, 70, 80]);
    let mut ring = loaded_ring(&store, &[(proposal, proposal_sig)]);

    let winner = id(2);
    let winner_sig = sig([10, 20, 111, 121, 131, 141, 151, 161]);
    ring.admit(winner, winner_sig, proposal);

    // Fill the ring with unrelated work as a busy Save would. At every step the
    // mapped flag must equal the scan for the proposal.
    let halfway = SLOTS as u64 / 2;
    for n in 0..halfway {
        let base = 1_000_000 + n * 16;
        ring.insert(id(7), std::array::from_fn(|k| base + k as u64));
        let (_, mapped) = ring
            .propose_with_admission(id(9), &winner_sig)
            .expect("the ring re-proposes the winner's stored entry");
        assert_eq!(
            mapped,
            ring.admitted_before_save(proposal),
            "flag equals the scan mid-Save"
        );
    }

    // A this-Save proposal is refused by the gate: it is not before the Save.
    // Admit a winner stored against it anyway (the caller may store before it
    // re-checks), then re-propose that winner: the mapped path must answer with
    // the scan's answer for the this-Save proposal, `false`, not the unconditional
    // `true` the old mapped path returned. This is the admitted-winner class.
    let this_save = id(4);
    let this_save_sig = sig([41, 42, 43, 44, 45, 46, 47, 48]);
    ring.insert(this_save, this_save_sig);
    assert!(
        !ring.admitted_before_save(this_save),
        "a this-Save proposal is not before the Save"
    );
    let dependent = id(5);
    let dependent_sig = sig([41, 42, 51, 52, 53, 54, 55, 56]);
    ring.admit(dependent, dependent_sig, this_save);
    let (_, mapped_this_save) = ring
        .propose_with_admission(id(9), &dependent_sig)
        .expect("the ring re-proposes the dependent's stored entry");
    assert_eq!(
        mapped_this_save,
        ring.admitted_before_save(this_save),
        "a this-Save proposal re-answers false on the mapped path"
    );
    assert!(
        !mapped_this_save,
        "a this-Save proposal is not admitted-before-Save"
    );

    // The loop above already drove the mapped flag against the scan through a
    // busy Save; the this-Save proposal above is refused by both. Together these
    // check mapped admission against current ring membership.
}

#[test]
fn mapped_winner_outlives_its_evicted_proposal() {
    let store = RingStore(RefCell::new(Vec::new()));
    let proposal = id(1);
    let mut ring = loaded_ring(&store, &[(proposal, sig([1, 2, 3, 4, 5, 6, 7, 8]))]);
    let winner = sig([11, 12, 13, 14, 15, 16, 17, 18]);
    ring.admit(id(2), winner, proposal);
    assert_eq!(
        ring.propose_with_admission(id(9), &winner),
        Some((proposal, true))
    );
    for _ in 0..SLOTS - 1 {
        ring.insert(id(7), sig([31, 32, 33, 34, 35, 36, 37, 38]));
    }
    assert!(!ring.admitted_before_save(proposal));
    assert_eq!(
        ring.propose_with_admission(id(9), &winner),
        Some((proposal, false))
    );
}
