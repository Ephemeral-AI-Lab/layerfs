//! What a Save reads once another writer's record of an object won (#1439).
//!
//! Store reads after that loss fail one at a time across turns: the Save ends
//! with the error or succeeds; the same handle then makes the same Save and
//! everything reads back from a fresh handle.
//!
//! The winner itself is read, not this Save's own copy: a damaged one refuses.
use crate::unsettled_bases::{all_read_back, empty, on, other_stores};
use crate::{metadata::MemoryMetadata, overlapped_waves::payloads, support};
use layerfs_content::{
    inode_leaf::{encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeValue},
    object::{
        encode_bytes_object,
        inode_leaf::{InodeMetadata, LEAF_ROW_BYTES},
    },
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{pack::layout, policy::StoragePolicy, port::*, Storage};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Plan {
    /// Another writer's objects, stored just before `target` is published.
    theirs: Vec<FinalizedObject>,
    target: Option<ObjectId>,
    /// The other writer's record of `target` is damaged once it is stored.
    damaged: bool,
    /// Reads still to pass after the loss, then one fails.
    left: usize,
    armed: bool,
    failed: Option<&'static str>,
    losses: usize,
}
struct Faulty {
    inner: Arc<MemoryMetadata>,
    plan: Arc<Mutex<Plan>>,
    peer: bool,
}
type Done = Result<(), PersistenceError>;
impl Faulty {
    fn read(&self, what: &'static str) -> Done {
        let mut plan = self.plan.lock().unwrap();
        if !plan.armed {
            return Ok(());
        }
        if plan.left > 0 {
            plan.left -= 1;
            return Ok(());
        }
        plan.armed = false;
        plan.failed = Some(what);
        Err(PersistenceError::Malformed)
    }
}
impl PackPersistence for Faulty {
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<layerfs_storage::location::LocatedObject>,
    ) -> Done {
        self.read("locate")?;
        self.inner.locate(ids, out)
    }
    fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Done {
        self.read("read_packs")?;
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.read("read_pack_selection")?;
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.read("read_scoped_pack")?;
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<layerfs_storage::location::InodeValueRow>,
    ) -> Done {
        self.read("inode_values")?;
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<layerfs_storage::location::SignatureRow>) -> Done {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let mut plan = self.plan.lock().unwrap();
        let target = plan.target;
        if batch
            .objects
            .iter()
            .any(|row| Some(row.object_id) == target)
        {
            plan.target = None;
            other_stores(&self.inner, &std::mem::take(&mut plan.theirs));
            if plan.damaged {
                damage(&self.inner, target.unwrap());
            }
        }
        drop(plan);
        let answer = self.inner.publish(batch)?;
        let mut plan = self.plan.lock().unwrap();
        if !answer.lost.is_empty() {
            plan.losses += answer.lost.len();
            plan.armed = plan.failed.is_none();
        }
        Ok(answer)
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        Ok((!self.peer).then(|| {
            Arc::new(Self {
                inner: self.inner.clone(),
                plan: self.plan.clone(),
                peer: true,
            }) as Arc<dyn PackPersistence>
        }))
    }
}

/// Overwrites every record of the pack that holds `id`, not its directory.
fn damage(store: &MemoryMetadata, id: ObjectId) {
    let mut state = store.state.lock().unwrap();
    let pack = state.objects[&id].pack_id;
    let pack = state.packs.get_mut(&pack).unwrap();
    let mut body = pack.body.to_vec();
    let from = layout::parse_header(&body).unwrap().body_offset;
    body[from..].fill(0xa5);
    pack.body = Arc::new(body);
}
fn page(nth: u64, at: u64) -> FinalizedObject {
    let nth = nth as usize;
    let mut bytes = support::noise_at(2_000 * nth, 2_000);
    for edit in 0..at as usize {
        bytes[100 + edit * 90..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_bytes_object(&bytes).unwrap(),
    )
    .unwrap()
}
fn leaf(nth: u64, rewritten: u64) -> FinalizedObject {
    let rows: Vec<_> = (1..=64_u64)
        .map(|row| InodeLeafRow {
            serial: nth * 64 + row,
            value: encode_inode_value(InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: ObjectId::for_bytes(
                    format!("{} {}", nth * 64 + row, row <= rewritten).as_bytes(),
                ),
                metadata_root: InodeMetadata::Root(ObjectId::for_bytes(b"metadata")),
            }),
        })
        .collect();
    let subtree_bytes = rows.len() as u64 * LEAF_ROW_BYTES as u64;
    let leaf = InodeLeaf {
        subtree_bytes,
        rows,
    };
    FinalizedObject::new(ObjectRole::InodeLeaf, leaf.encode().unwrap()).unwrap()
}

type Made = fn(u64, u64) -> FinalizedObject;

/// A Save whose `x`, version 8, loses to another writer's at depth 8.
struct Case {
    store: Arc<MemoryMetadata>,
    storage: Storage,
    plan: Arc<Mutex<Plan>>,
    ours: Vec<FinalizedObject>,
    /// Version 9, made on `x`.
    y: FinalizedObject,
}
/// What the Saves of a [`Case`] store, the same at every fault.
struct Objects {
    theirs: Vec<FinalizedObject>,
    ours: Vec<FinalizedObject>,
    y: FinalizedObject,
}
fn objects(made: Made, tail: bool) -> Objects {
    let x = made(0, 8);
    let mut theirs = vec![made(0, 0)];
    for at in 1..=8 {
        theirs.push(on(made(0, at), theirs.last().unwrap()));
    }
    let y = on(made(0, 9), &x);
    let mut ours = vec![x.clone()];
    if !tail {
        ours.extend((1..=200).map(|nth| made(nth, 0)));
        ours.extend(payloads(40, 0));
        ours.push(y.clone());
        ours.extend(payloads(34, 40));
    }
    Objects { theirs, ours, y }
}
fn case(objects: &Objects, left: usize, damaged: bool) -> Case {
    let store = empty();
    let Objects { theirs, ours, y } = objects;
    let plan = Arc::new(Mutex::new(Plan {
        theirs: theirs.clone(),
        target: Some(ours[0].id()),
        damaged,
        left,
        ..Plan::default()
    }));
    let faulty = Faulty {
        inner: store.clone(),
        plan: plan.clone(),
        peer: false,
    };
    let storage = Storage::new(Arc::new(faulty)).unwrap();
    Case {
        store,
        storage,
        plan,
        ours: ours.clone(),
        y: y.clone(),
    }
}
fn run(storage: &Storage, tail: bool, objects: &[FinalizedObject]) -> Result<u64, String> {
    let save = storage.begin_save().map_err(|error| error.to_string())?;
    let mut sink = save.captured_sink();
    for object in objects {
        if sink.accept(object.clone()).is_err() {
            return Err(format!("{:?}", save.take_failure()));
        }
    }
    if tail {
        let held = save.finish_prepared().map_err(|error| error.to_string())?;
        held.publish().map(|done| done.reused)
    } else {
        save.finish().map(|done| done.reused)
    }
    .map_err(|error| error.to_string())
}

/// Whether read `nth` after the loss was reached.
fn fails(
    objects: &Objects,
    last: &FinalizedObject,
    tail: bool,
    carried: bool,
    nth: usize,
) -> Option<(&'static str, String)> {
    let Case {
        store,
        storage,
        plan,
        mut ours,
        y,
    } = case(objects, nth, false);
    let _carry = carried.then(|| storage.carrying_pages());
    let first = run(&storage, tail, &ours);
    let failed = plan.lock().unwrap().failed;
    // Only the first Save's reads fail.
    plan.lock().unwrap().armed = false;
    plan.lock().unwrap().failed = Some("over");
    assert!(plan.lock().unwrap().losses > 0, "fixture: nothing was lost");
    match (failed, &first) {
        (None, Err(error)) => panic!("read {nth}: failed by itself: {error}"),
        (None, Ok(_)) => {}
        (Some(_), Ok(_)) => all_read_back(&store, &ours),
        (Some(_), Err(_)) => {}
    }
    // The same handle, and a page on the one that lost.
    ours.push(y);
    ours.push(last.clone());
    run(&storage, tail, &ours)
        .unwrap_or_else(|error| panic!("read {nth} {failed:?} {first:?}, again: {error}"));
    all_read_back(&store, &ours);
    let reader = storage.reader().unwrap();
    let ids: Vec<_> = ours.iter().map(FinalizedObject::id).collect();
    let read = reader.read_objects(&ids).unwrap();
    assert!(read
        .iter()
        .zip(&ours)
        .all(|(read, own)| read == own.canonical()));
    failed.map(|what| (what, format!("{first:?}")))
}

fn sweep(made: Made, tail: bool) {
    let objects = objects(made, tail);
    let last = on(made(0, 10), &objects.y);
    // The first clean completion ends the sweep. Keep both carry modes,
    // the first fault and the final guard on every turn. Only the repeated
    // in-flight reads rotate. LAYERFS_TEST_TURN=all visits every position.
    let positions = if tail {
        (1..399).collect()
    } else {
        crate::turn::this_turn("in-flight read positions below the sweep limit", 1..399)
    };
    for carried in [false, true] {
        let mut failed = 0;
        let reads = std::iter::once(0).chain(positions.iter().copied());
        for nth in reads.chain([399]) {
            let Some((what, how)) = fails(&objects, &last, tail, carried, nth) else {
                break;
            };
            println!("FAULT tail {tail} carried {carried} read {nth} {what}: {how}");
            failed += 1;
            assert!(nth < 399);
        }
        println!("FAULT tail {tail} carried {carried}: {failed} reads failed in turn");
        assert!(failed > 0, "no read after the loss");
    }
}
#[test]
fn a_directory_page_in_flight() {
    sweep(page, false);
}
#[test]
fn a_directory_page_in_a_tail() {
    sweep(page, true);
}
#[test]
fn an_inode_leaf_in_flight() {
    sweep(leaf, false);
}
#[test]
fn an_inode_leaf_in_a_tail() {
    sweep(leaf, true);
}

/// Without the winner's record read, the Save would compare its own copy with
/// itself and name an object nobody can read.
fn a_damaged_winner_refuses(made: Made) {
    for tail in [false, true] {
        // No read fails here.
        let case = case(&objects(made, tail), usize::MAX, true);
        let ended = run(&case.storage, tail, &case.ours);
        println!("DAMAGED tail {tail}: {ended:?}");
        assert!(
            case.plan.lock().unwrap().losses > 0,
            "fixture: nothing was lost"
        );
        assert!(ended.is_err(), "tail {tail}: the winner was not read");
    }
}
#[test]
fn a_damaged_directory_page_that_won_refuses() {
    a_damaged_winner_refuses(page);
}
#[test]
fn a_damaged_inode_leaf_that_won_refuses() {
    a_damaged_winner_refuses(leaf);
}
