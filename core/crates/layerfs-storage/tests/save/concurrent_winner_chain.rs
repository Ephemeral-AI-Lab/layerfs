//! F-036: a Save that loses a first-wins registration to a concurrent writer
//! must resolve the winner's whole dependency chain, including a base this
//! Save's wave located as absent before the other writer published it.
use crate::metadata;
use crate::support;
use layerfs_content::object::codec;
use layerfs_content::{AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectRole};
use layerfs_storage::{port::*, Storage};
use metadata::MemoryMetadata;
use std::sync::{Arc, Mutex};

/// Forwards to the shared engine; before each publication through it, runs the
/// next step of the other writer to completion, as a second daemon would.
struct Interleaved {
    inner: Arc<MemoryMetadata>,
    before_publish: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    /// The peer a captured Save's waves are published on, if any.
    peer: Option<Arc<Interleaved>>,
}
impl PackPersistence for Interleaved {
    fn policy(&self) -> Result<layerfs_storage::policy::StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[layerfs_content::ObjectId],
        out: &mut Vec<layerfs_storage::location::LocatedObject>,
    ) -> Result<(), PersistenceError> {
        self.inner.locate(ids, out)
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<layerfs_storage::location::InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(
        &self,
        out: &mut Vec<layerfs_storage::location::SignatureRow>,
    ) -> Result<(), PersistenceError> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        let peer = self.peer.clone();
        Ok(peer.map(|peer| peer as Arc<dyn PackPersistence>))
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let next = {
            let mut steps = self.before_publish.lock().unwrap();
            (!steps.is_empty()).then(|| steps.remove(0))
        };
        if let Some(other) = next {
            other();
        }
        self.inner.publish(batch)
    }
}

fn whole(raw: &[u8]) -> FinalizedObject {
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(raw)).unwrap()
}

fn edited(raw: &[u8], at: usize, tag: &[u8; 8]) -> Vec<u8> {
    let mut out = raw.to_vec();
    out[at..at + 8].copy_from_slice(tag);
    out
}

fn hinted(object: FinalizedObject, base: &FinalizedObject) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
}

/// The S4 interleaving, made deterministic. This Save (b) and another writer
/// (a) hold the same new content. b's first forced registration loses P to a;
/// re-reading the winner clears b's negative locator set. b then probes Z as a
/// delta base and records it absent. Before b's next registration, a publishes
/// Z and O, O stored as PREFIX on Z. b then admits O: the fresh locator finds
/// a's O, and its chain names Z, which b still holds as absent.
#[test]
fn a_concurrent_winner_chain_resolves_a_base_this_wave_located_absent() {
    let first = support::noise(1024);
    let second: Vec<u8> = support::noise(2048)[1024..].to_vec();
    let third = support::patterned(1024);
    let p = whole(&first);
    // Q names P but shares none of its content, so the similarity ring
    // proposes nothing for it: its declared base alone forces the
    // registration (a ring proposal whose trial wins is held to the wave's
    // end instead, #810).
    let unrelated: Vec<u8> = support::noise(3072)[2048..].to_vec();
    let q = hinted(whole(&unrelated), &p);
    let z = whole(&second);
    let r = hinted(whole(&third), &z);
    let s = hinted(whole(&edited(&first, 600, b"F036-s01")), &q);
    let o = whole(&edited(&second, 300, b"F036-o01"));

    let shared = Arc::new(MemoryMetadata::default());
    let other_prefix = Arc::new(Mutex::new(0_u64));
    // Each step is its own Save on its own handle, like one Commit of daemon a.
    let save_one = |metadata: Arc<MemoryMetadata>, object: FinalizedObject| {
        let store = Storage::new(metadata).unwrap();
        let save = store.begin_save().unwrap();
        save.accept(object).unwrap();
        save.finish().unwrap()
    };
    let (step_one, p_other) = (shared.clone(), p.clone());
    let (step_two, z_other, o_other) = (shared.clone(), z.clone(), hinted(o.clone(), &z));
    let recorded = other_prefix.clone();
    let steps: Vec<Box<dyn FnOnce() + Send>> = vec![
        Box::new(move || {
            save_one(step_one, p_other);
        }),
        Box::new(move || {
            save_one(step_two.clone(), z_other);
            *recorded.lock().unwrap() = save_one(step_two, o_other).prefix_records;
        }),
    ];
    let storage = Storage::new(Arc::new(Interleaved {
        inner: shared.clone(),
        before_publish: Mutex::new(steps),
        peer: None,
    }))
    .unwrap();

    // One wave: P, Q (hint P), R (hint Z), S (hint Q), O, Z.
    let save = storage.begin_save().unwrap();
    for object in [&p, &q, &r, &s, &o, &z] {
        save.accept(object.clone()).unwrap();
    }
    let outcome = save
        .finish()
        .unwrap_or_else(|error| panic!("Save over a winner's chain to Z {}: {error:?}", z.id()));
    assert_eq!(
        *other_prefix.lock().unwrap(),
        1,
        "fixture: the other writer must store O as PREFIX on Z"
    );
    assert!(outcome.reused >= 3, "P, O and Z are reuses: {outcome:?}");

    let reader = Storage::new(shared).unwrap();
    let ids: Vec<_> = [&p, &q, &r, &s, &o, &z].iter().map(|o| o.id()).collect();
    let read = reader.reader().unwrap().read_objects(&ids).unwrap();
    let expected: Vec<_> = [&p, &q, &r, &s, &o, &z]
        .iter()
        .map(|o| o.canonical().to_vec())
        .collect();
    assert_eq!(read, expected);
}

/// Accepts incompressible files until `save` runs the wave its earlier
/// objects are in.
fn run_wave(
    save: &layerfs_storage::Save<'_>,
    seed: &mut usize,
    accept: &mut dyn FnMut(FinalizedObject),
) {
    loop {
        let before = save.pending_canonical_bytes();
        *seed += 1;
        let noise = support::noise(32 * 1024 + *seed);
        accept(whole(&noise[*seed..]));
        if save.pending_canonical_bytes() < before {
            return;
        }
    }
}

/// Another writer stores `versions`, one Save each.
fn store_versions(metadata: Arc<MemoryMetadata>, versions: &[Vec<FinalizedObject>]) {
    let storage = Storage::new(metadata).unwrap();
    for version in versions {
        let save = storage.begin_save().unwrap();
        for page in version {
            save.accept(page.clone()).unwrap();
        }
        save.finish().unwrap();
    }
}

/// #1409: a Save keeps the chain elements it rebuilt. This Save (b) stores
/// one version of an inode table whole; another writer (a) has meanwhile
/// stored the same pages at the end of chains `winner` deep, with ordinals of
/// its own. b loses those pages, having read its own copies, and then writes
/// two more versions, each against the one before. It must measure and rebuild
/// a's representations: on its own lost ones it stores pages past the depth
/// cap (`winner` 8), or programs whose copies name ordinals of no such value
/// (`winner` 3). With `captured`, b's pages fill packs of their own, which
/// are published on a peer: b locates its copies while they are in flight,
/// reads them only to compare them with a's once they landed, and then writes
/// the next version.
#[test]
fn pages_written_against_a_winner_use_the_winners_chain() {
    for winner in [3, 8] {
        for (carried, captured) in [(false, false), (true, false), (false, true), (true, true)] {
            lost_race(winner, carried, captured);
        }
    }
}

fn lost_race(winner: usize, carried: bool, captured: bool) {
    let mut seed = 0;
    let (rows, step) = if captured { (2_000, 50) } else { (510, 510) };
    let versions = crate::carried_pages::versions(winner as i64 + 3, rows, step);
    let shared = Arc::new(MemoryMetadata::default());
    store_versions(shared.clone(), &versions[..1]);
    let (other, winners) = (shared.clone(), versions[1..=winner].to_vec());
    let mut win: Option<Box<dyn FnOnce() + Send>> =
        Some(Box::new(move || store_versions(other, &winners)));
    let peer = Interleaved {
        inner: shared.clone(),
        before_publish: Mutex::new(captured.then(|| win.take().unwrap()).into_iter().collect()),
        peer: None,
    };
    let storage = Storage::new(Arc::new(Interleaved {
        inner: shared.clone(),
        before_publish: Mutex::new(Vec::new()),
        peer: captured.then(|| Arc::new(peer)),
    }))
    .unwrap();
    let _guard = carried.then(|| storage.carrying_pages());
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut accept = |object: FinalizedObject| match captured {
        true => sink.accept(object).unwrap(),
        false => save.accept(object).unwrap(),
    };
    for (at, version) in versions[winner..].iter().enumerate() {
        for page in version {
            accept(match at {
                // Whole: b does not know the version before.
                0 => page
                    .clone()
                    .with_predecessors(AdvisoryPredecessors::default()),
                _ => page.clone(),
            });
        }
        run_wave(&save, &mut seed, &mut accept);
        if !captured {
            let ids: Vec<_> = version.iter().map(FinalizedObject::id).collect();
            save.read_objects(&ids).unwrap();
        }
        if let Some(win) = win.take() {
            win();
        }
        for _ in 0..if captured { 5 } else { 0 } {
            // Offered again, they are located where b's own copies are.
            version.iter().for_each(|page| accept(page.clone()));
            run_wave(&save, &mut seed, &mut accept);
        }
    }
    let outcome = save.finish().unwrap();
    assert!(
        outcome.reused >= 2,
        "fixture: b loses its first version: {outcome:?}"
    );
    for (at, version) in versions.iter().enumerate() {
        for page in version {
            let reader = Storage::new(shared.clone()).unwrap();
            let read = reader.reader().unwrap().read_objects(&[page.id()]);
            let what = format!(
                "winner {winner}, carried {carried}, captured {captured}, version {at}, {:?}",
                page.role()
            );
            let read = read.unwrap_or_else(|error| panic!("{what}: {error:?}"));
            assert!(read == [page.canonical().to_vec()], "{what}");
        }
    }
}

/// #1409: what a Commit carries never hides a page that cannot be read. b
/// writes version 9 against its own version 8 while that is in flight and
/// about to lose to a's, at the depth cap. Whatever b stores then, the reader
/// that continues b answers for each page as a reader of the Store does.
#[test]
fn a_page_written_against_an_unpublished_one_is_read_back() {
    let versions = crate::carried_pages::versions(10, 2_000, 50);
    let shared = Arc::new(MemoryMetadata::default());
    store_versions(shared.clone(), &versions[..1]);
    let (other, winners) = (shared.clone(), versions[1..=8].to_vec());
    let win: Box<dyn FnOnce() + Send> = Box::new(move || store_versions(other, &winners));
    let peer = Interleaved {
        inner: shared.clone(),
        before_publish: Mutex::new(vec![win]),
        peer: None,
    };
    let storage = Storage::new(Arc::new(Interleaved {
        inner: shared.clone(),
        before_publish: Mutex::new(Vec::new()),
        peer: Some(Arc::new(peer)),
    }))
    .unwrap();
    let _guard = storage.carrying_pages();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut seed = 0;
    for (at, version) in versions[8..].iter().enumerate() {
        for page in version {
            sink.accept(match at {
                0 => page
                    .clone()
                    .with_predecessors(AdvisoryPredecessors::default()),
                _ => page.clone(),
            })
            .unwrap();
        }
        // Reading another object of their lane back seals the version's pages,
        // and the next wave sends them.
        let bytes = codec::encode_bytes_object(&[at as u8; 9]).unwrap();
        let other = FinalizedObject::new(ObjectRole::FileState, bytes).unwrap();
        sink.accept(other.clone()).unwrap();
        run_wave(&save, &mut seed, &mut |object| sink.accept(object).unwrap());
        save.read_objects(&[other.id()]).unwrap();
        run_wave(&save, &mut seed, &mut |object| sink.accept(object).unwrap());
    }
    let outcome = save.finish().unwrap();
    assert!(outcome.reused >= 40, "b loses version 8: {outcome:?}");
    let plain = Storage::new(shared).unwrap();
    for page in versions[8..].iter().flatten() {
        let continued = storage.reader_after_save().unwrap();
        let continued = continued.read_objects(&[page.id()]);
        let read = plain.reader().unwrap().read_objects(&[page.id()]);
        assert_eq!(
            continued.is_ok(),
            read.is_ok(),
            "{:?}: {read:?}",
            page.role()
        );
    }
}
