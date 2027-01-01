//! Payload calls of a range read through the object batcher (#272): with
//! no lengths they are a wave read's calls, cut where it cuts them; with
//! exact lengths they are cut by bytes within the read's budget.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use crate::support::{disabled_scope, MemoryStore};

use layerfs_content::file::mapping::{
    emit_file_state, encode_chunk_object, read_range_within, ExtentBuilder, ExtentSlice,
    ReadCounters,
};
use layerfs_content::file::{classify, FileContent, FileView};
use layerfs_content::object::batch::ReadBudget;
use layerfs_content::{
    read_range, AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult,
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_telemetry::timer::TimingScope;

const CHUNK: usize = 8_192;
const SLICE: u32 = 2_048;

/// Distinct text of chunk `index`.
fn chunk(index: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(CHUNK + 32);
    let mut line = 0_usize;
    while out.len() < CHUNK {
        out.extend_from_slice(format!("{index:07}.{line:04} lorem ipsum\n").as_bytes());
        line += 1;
    }
    out.truncate(CHUNK);
    out
}

/// A file whose extents are 2 KiB slices `(chunk, slice)` of distinct 8 KiB
/// chunks, with its bytes and the payload of each extent in order.
fn build(extents: &[(usize, u32)]) -> (MemoryStore, ObjectId, Vec<u8>, Vec<ObjectId>) {
    let policy = ConstructionPolicy::frozen_default();
    let mut store = MemoryStore::new();
    let mut builder = ExtentBuilder::new(&policy.capacities());
    let mut chunks: HashMap<usize, ObjectId> = HashMap::new();
    let (mut bytes, mut order) = (Vec::new(), Vec::new());
    for &(index, slice) in extents {
        let raw = chunk(index);
        let id = match chunks.get(&index) {
            Some(id) => *id,
            None => {
                let object =
                    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(&raw).unwrap())
                        .unwrap();
                let id = object.id();
                store.accept(object).unwrap();
                chunks.insert(index, id);
                id
            }
        };
        let at = slice * SLICE;
        builder
            .push_extent(ExtentSlice::new(id, at, SLICE).unwrap(), &mut store)
            .unwrap();
        bytes.extend_from_slice(&raw[at as usize..(at + SLICE) as usize]);
        order.push(id);
    }
    let mapping = builder.finish(&mut store).unwrap().root.unwrap();
    let root = emit_file_state(&mut store, mapping).unwrap();
    (store, root, bytes, order)
}

/// The payload calls a wave read makes for `order`: a wave holds at most
/// 32 distinct payloads and is read before a 33rd joins it, and is read once
/// it holds 128 demands. Returns (calls, ids, largest call).
fn waves(order: &[ObjectId]) -> (u64, u64, u64) {
    let (mut calls, mut ids, mut max) = (0, 0, 0);
    let mut distinct: Vec<ObjectId> = Vec::new();
    let mut demands = 0;
    let mut flush = |distinct: &mut Vec<ObjectId>, demands: &mut usize| {
        if *demands > 0 {
            calls += 1;
            ids += distinct.len() as u64;
            max = max.max(distinct.len() as u64);
        }
        distinct.clear();
        *demands = 0;
    };
    for id in order {
        if !distinct.contains(id) {
            if distinct.len() >= 32 {
                flush(&mut distinct, &mut demands);
            }
            distinct.push(*id);
        }
        demands += 1;
        if demands >= 128 {
            flush(&mut distinct, &mut demands);
        }
    }
    flush(&mut distinct, &mut demands);
    (calls, ids, max)
}

fn read(
    reader: &dyn AuthenticatedObjects,
    root: ObjectId,
    len: usize,
) -> ContentResult<(Vec<u8>, ReadCounters)> {
    let mut out = Vec::new();
    let counters = disabled_scope(|scope| {
        read_range(
            reader,
            root,
            0..len as u64,
            &mut out,
            scope.child("test.read"),
        )
    })?;
    Ok((out, counters))
}

/// How a test provider answers a length lookup.
#[derive(Clone, Copy)]
enum Answer {
    Exact,
    Nothing,
    /// One more byte than the object has, for this object.
    Lie(ObjectId),
    Fail,
}

/// A memory provider that answers lengths and records each budgeted call.
struct Sized<'a> {
    inner: &'a MemoryStore,
    answer: Answer,
    lookups: Cell<u64>,
    /// Each budgeted call's returned canonical bytes and its budget.
    within: RefCell<Vec<(usize, usize)>>,
}

impl<'a> Sized<'a> {
    fn new(inner: &'a MemoryStore, answer: Answer) -> Self {
        Self {
            inner,
            answer,
            lookups: Cell::new(0),
            within: RefCell::new(Vec::new()),
        }
    }
}

impl AuthenticatedObjects for Sized<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.inner.read_canonical_batch(ids)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        self.lookups.set(self.lookups.get() + 1);
        let length = |id: &ObjectId| {
            let real = self.inner.canonical(*id).map_or(0, <[u8]>::len);
            match self.answer {
                Answer::Lie(lied) if lied == *id => real + 1,
                _ => real,
            }
        };
        match self.answer {
            Answer::Nothing => Ok(None),
            Answer::Fail => Err(ContentError::ProviderFailure {
                what: "test lookup",
            }),
            _ => Ok(Some(ids.iter().map(length).collect())),
        }
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let values = self.inner.read_canonical_batch(ids)?;
        let total = values.iter().map(Vec::len).sum();
        self.within.borrow_mut().push((total, bytes));
        Ok(values)
    }
}

/// Every extent a distinct chunk, then chunks used three times each, then
/// five times each (so 128 demands close waves before 32 payloads do), with
/// a back reference to the first chunk every seventh extent.
fn mixed() -> Vec<(usize, u32)> {
    let mut extents = Vec::new();
    for index in 0..1_100 {
        extents.push((index, 0));
    }
    for index in 1_100..1_500 {
        for slice in [1, 3, 0] {
            extents.push((index, slice));
        }
    }
    for index in 1_500..1_700 {
        for slice in [1, 3, 0, 2, 1] {
            extents.push((index, slice));
        }
    }
    for at in (0..extents.len()).step_by(7) {
        extents[at] = (0, 2);
    }
    extents
}

#[test]
fn without_lengths_the_calls_are_a_wave_reads_calls() {
    let (store, root, bytes, order) = build(&mixed());
    let (calls, ids, max) = waves(&order);
    for answer in [None, Some(Answer::Nothing)] {
        let sized = answer.map(|answer| Sized::new(&store, answer));
        let reader: &dyn AuthenticatedObjects = match &sized {
            Some(sized) => sized,
            None => &store,
        };
        let (out, counters) = read(reader, root, bytes.len()).unwrap();
        assert_eq!(out, bytes);
        assert_eq!(
            (
                counters.payload_batches_read,
                counters.payload_ids_read,
                counters.max_payload_batch
            ),
            (calls, ids, max),
        );
        // One lookup is asked, at the first full lookahead; none follows.
        assert_eq!(counters.length_lookups, 1);
        if let Some(sized) = &sized {
            assert_eq!(sized.lookups.get(), 1);
            assert!(sized.within.borrow().is_empty());
        }
    }
}

/// Up to one wave of objects the lookahead searches its list, past that a map:
/// on both sides of that edge every repeated payload finds its own object and
/// is fetched once per call.
#[test]
fn repeated_payloads_find_their_object_around_one_wave() {
    for distinct in [1, 31, 32, 33, 34, 65] {
        let extents: Vec<(usize, u32)> = (0..3)
            .flat_map(|slice| (0..distinct).map(move |index| (index, slice)))
            .collect();
        let (store, root, bytes, order) = build(&extents);
        let (out, counters) = read(&store, root, bytes.len()).unwrap();
        assert_eq!(out, bytes, "{distinct} payloads in waves");
        assert_eq!(
            (
                counters.payload_batches_read,
                counters.payload_ids_read,
                counters.max_payload_batch
            ),
            waves(&order),
            "{distinct} payloads in waves"
        );
        let sized = Sized::new(&store, Answer::Exact);
        let (out, counters) = read(&sized, root, bytes.len()).unwrap();
        assert_eq!(out, bytes, "{distinct} payloads with lengths");
        assert_eq!(counters.payload_ids_read, distinct as u64);
    }
}

#[test]
fn with_lengths_calls_are_cut_by_bytes_within_the_budget() {
    let extents: Vec<(usize, u32)> = (0..2_048)
        .map(|index| (index, (index % 4) as u32))
        .collect();
    let (store, root, bytes, order) = build(&extents);
    let sized = Sized::new(&store, Answer::Exact);
    let (out, counters) = read(&sized, root, bytes.len()).unwrap();
    assert_eq!(out, bytes);
    let within = sized.within.borrow();
    assert!(within
        .iter()
        .all(|(bytes, budget)| bytes <= budget && *budget <= ReadBudget::STREAM.bytes));
    // Two lookaheads of 1,024 payloads, each one lookup.
    assert_eq!(counters.length_lookups, 2);
    assert_eq!(counters.length_ids, 2_048);
    assert_eq!(counters.payload_batches_read, within.len() as u64);
    let object = store.canonical(order[0]).unwrap().len();
    let per_call = (ReadBudget::STREAM.bytes / object) as u64;
    assert_eq!(
        counters.payload_batches_read,
        2 * 1_024_u64.div_ceil(per_call)
    );
    assert!(counters.max_payload_bytes <= ReadBudget::STREAM.bytes as u64);
    assert!(counters.payload_batches_read < waves(&order).0 / 3);
}

#[test]
fn a_small_budget_fetches_at_most_its_bytes_per_call() {
    let extents: Vec<(usize, u32)> = (0..600).map(|index| (index, 1)).collect();
    let (store, root, bytes, _) = build(&extents);
    let sized = Sized::new(&store, Answer::Exact);
    let view = FileView::from_canonical(root, store.canonical(root).unwrap().to_vec()).unwrap();
    let mut out = Vec::new();
    disabled_scope(|scope| {
        view.read_range_within(
            &sized,
            0..bytes.len() as u64,
            &mut out,
            ReadBudget::SMALL,
            scope,
        )
    })
    .unwrap();
    assert_eq!(out, bytes);
    let within = sized.within.borrow();
    assert!(within.len() > 1);
    assert!(within
        .iter()
        .all(|(bytes, budget)| bytes <= budget && *budget <= ReadBudget::SMALL.bytes));
}

#[test]
fn a_length_that_differs_from_the_object_is_refused() {
    let extents: Vec<(usize, u32)> = (0..100).map(|index| (index, 0)).collect();
    let (store, root, bytes, order) = build(&extents);
    let sized = Sized::new(&store, Answer::Lie(order[40]));
    assert_eq!(
        read(&sized, root, bytes.len()).unwrap_err(),
        ContentError::InvalidRecord("canonical length")
    );
}

#[test]
fn a_failed_lookup_fails_the_read_and_fetches_no_payload() {
    let extents: Vec<(usize, u32)> = (0..100).map(|index| (index, 0)).collect();
    let (store, root, bytes, _) = build(&extents);
    let sized = Sized::new(&store, Answer::Fail);
    assert_eq!(
        read(&sized, root, bytes.len()).unwrap_err(),
        ContentError::ProviderFailure {
            what: "test lookup"
        }
    );
    assert_eq!(sized.lookups.get(), 1);
    assert!(sized.within.borrow().is_empty());
}

#[test]
fn a_read_of_at_most_one_wave_asks_no_lengths() {
    let extents: Vec<(usize, u32)> = (0..32).map(|index| (index, 2)).collect();
    let (store, root, bytes, _) = build(&extents);
    let sized = Sized::new(&store, Answer::Exact);
    let (out, counters) = read(&sized, root, bytes.len()).unwrap();
    assert_eq!(out, bytes);
    assert_eq!(sized.lookups.get(), 0);
    assert_eq!(counters.payload_batches_read, 1);
    assert_eq!(counters.max_payload_batch, 32);
}

#[test]
fn a_second_full_wave_can_reverse_the_same_slots() {
    let mut extents: Vec<_> = (0..4)
        .flat_map(|slice| (0..32).map(move |index| (index, slice)))
        .collect();
    extents.extend((0..32).rev().map(|index| (index, 0)));
    let (store, root, bytes, _) = build(&extents);
    let (out, counters) = read(&store, root, bytes.len()).unwrap();
    assert_eq!(out, bytes);
    assert_eq!(counters.payload_batches_read, 2);
    assert_eq!(counters.payload_ids_read, 64);
    assert_eq!(counters.length_lookups, 0);
}

/// Fails its call number `at`, of any kind, and counts every call.
struct Faulty<'a> {
    inner: Sized<'a>,
    at: usize,
    made: Cell<usize>,
}

impl<'a> Faulty<'a> {
    fn new(store: &'a MemoryStore, at: usize) -> Self {
        Self {
            inner: Sized::new(store, Answer::Exact),
            at,
            made: Cell::new(0),
        }
    }
    fn call(&self) -> ContentResult<()> {
        let made = self.made.get();
        self.made.set(made + 1);
        if made == self.at {
            return Err(ContentError::ProviderFailure { what: "fault" });
        }
        Ok(())
    }
}

impl AuthenticatedObjects for Faulty<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.call()?;
        self.inner.read_canonical_batch(ids)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        self.call()?;
        self.inner.canonical_lengths(ids)
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.call()?;
        self.inner.read_canonical_batch_within(ids, bytes, scope)
    }
}

#[test]
fn a_failure_at_any_call_ends_the_read_there() {
    let extents: Vec<(usize, u32)> = (0..1_300)
        .map(|index| (index, (index % 4) as u32))
        .collect();
    let (store, root, bytes, _) = build(&extents);
    let clean = Faulty::new(&store, usize::MAX);
    assert_eq!(read(&clean, root, bytes.len()).unwrap().0, bytes);
    let calls = clean.made.get();
    // The root, navigation, two lookups and their calls.
    assert!(clean.inner.lookups.get() == 2 && calls > 6, "{calls}");
    for at in 0..calls {
        let faulty = Faulty::new(&store, at);
        assert_eq!(
            read(&faulty, root, bytes.len()).unwrap_err(),
            ContentError::ProviderFailure { what: "fault" },
            "fault at {at}"
        );
        assert_eq!(
            faulty.made.get(),
            at + 1,
            "a call followed the fault at {at}"
        );
    }
}

/// The whole file through `budget`.
fn read_within(
    reader: &dyn AuthenticatedObjects,
    store: &MemoryStore,
    root: ObjectId,
    len: usize,
    budget: ReadBudget,
) -> ContentResult<(Vec<u8>, ReadCounters)> {
    let FileContent::Chunked(state) = classify(store.canonical(root).unwrap()).unwrap() else {
        panic!("a chunked file");
    };
    let mut out = Vec::new();
    let counters = disabled_scope(|scope| {
        read_range_within(reader, state, 0..len as u64, &mut out, budget, scope)
    })?;
    Ok((out, counters))
}

#[test]
fn an_object_longer_than_the_call_budget_is_refused_before_any_fetch() {
    let extents: Vec<(usize, u32)> = (0..100).map(|index| (index, 0)).collect();
    let (store, root, bytes, order) = build(&extents);
    let sized = Sized::new(&store, Answer::Exact);
    let budget = ReadBudget {
        bytes: 4_096,
        ..ReadBudget::STREAM
    };
    assert_eq!(
        read_within(&sized, &store, root, bytes.len(), budget).unwrap_err(),
        ContentError::ObjectLimitExceeded {
            limit: 4_096,
            actual: store.canonical(order[0]).unwrap().len(),
        }
    );
    assert_eq!(sized.lookups.get(), 1);
    assert!(sized.within.borrow().is_empty());
}

#[test]
fn a_lookahead_budget_below_one_wave_still_reads_the_file() {
    let extents: Vec<(usize, u32)> = (0..300).map(|index| (index, 3)).collect();
    let (store, root, bytes, order) = build(&extents);
    let budget = ReadBudget {
        bytes: ReadBudget::STREAM.bytes,
        ids: 8,
        demands: 16,
    };
    // No lengths: a wave read's calls.
    let (out, counters) = read_within(&store, &store, root, bytes.len(), budget).unwrap();
    assert_eq!(out, bytes);
    let (calls, ids, max) = waves(&order);
    assert_eq!(
        (
            counters.payload_batches_read,
            counters.payload_ids_read,
            counters.max_payload_batch
        ),
        (calls, ids, max),
    );
    // Lengths: a lookup per full lookahead of 33 objects (the last 3 are
    // one wave), each call at most 8 of them.
    let sized = Sized::new(&store, Answer::Exact);
    let (out, counters) = read_within(&sized, &store, root, bytes.len(), budget).unwrap();
    assert_eq!(out, bytes);
    assert_eq!(counters.length_lookups, 300 / 33);
    assert!(counters.max_payload_batch <= 8);
}
