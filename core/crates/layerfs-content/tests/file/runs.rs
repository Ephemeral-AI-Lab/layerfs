use crate::support;
use layerfs_content::{
    construct_bytes, construct_next_whole, construct_runs, construct_stream, read_range,
    ConstructionPolicy, ContentError, ContentResult, FileRun, FileRuns, FileView,
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use std::{
    collections::VecDeque,
    io::{Cursor, Read},
};
use support::{disabled_scope, noise, MemoryStore, TrackingConsumer};

enum Part {
    Data(Cursor<Vec<u8>>),
    Zero(u64),
}
struct Runs {
    parts: VecDeque<Part>,
    window: usize,
}
impl Runs {
    fn mixed(prefix: usize, zero: u64, suffix: usize, window: usize) -> Self {
        let mut parts = VecDeque::new();
        if prefix != 0 {
            parts.push_back(Part::Data(Cursor::new(noise(prefix))));
        }
        if zero != 0 {
            parts.push_back(Part::Zero(zero));
        }
        if suffix != 0 {
            parts.push_back(Part::Data(Cursor::new(noise(suffix))));
        }
        Self { parts, window }
    }
}
impl FileRuns for Runs {
    fn read_run(&mut self, output: &mut [u8]) -> ContentResult<FileRun> {
        loop {
            match self.parts.front_mut() {
                Some(Part::Zero(n)) => {
                    let n = *n;
                    self.parts.pop_front();
                    return Ok(FileRun::Zero(n));
                }
                Some(Part::Data(data)) => {
                    let size = output.len().min(self.window);
                    let n = data.read(&mut output[..size]).unwrap();
                    if n != 0 {
                        return Ok(FileRun::Data(n));
                    }
                    self.parts.pop_front();
                }
                None => return Ok(FileRun::End),
            }
        }
    }
}

#[test]
fn run_roots_equal_streaming_at_cutoff_cdc_and_leaf_partition_boundaries() {
    let policy = ConstructionPolicy::frozen_default();
    for (prefix, zero, suffix, window) in [
        (0, 0, 0, 31),
        (7, 19, 11, 1),
        (0, 131071, 0, 32768),
        (0, 131072, 0, 32768),
        (0, 131073, 0, 32768),
        (131077, 32769, 9001, 113),
        (131083, 32768 * 130 + 7, 32873, 777),
        (32771, 32768 * 193 + 1, 3, 255),
        (131091, 32768 * 385, 10003, 32767),
    ] {
        let mut consumer = TrackingConsumer::new();
        let got = disabled_scope(|scope| {
            construct_runs(
                policy,
                &policy.capacities(),
                &mut Runs::mixed(prefix, zero, suffix, window),
                &mut consumer,
                scope.child("runs"),
            )
        })
        .unwrap();
        let source = Cursor::new(noise(prefix))
            .chain(std::io::repeat(0).take(zero))
            .chain(Cursor::new(noise(suffix)));
        let mut ordinary = MemoryStore::new();
        let expected = disabled_scope(|scope| {
            construct_stream(
                policy,
                &policy.capacities(),
                source,
                &mut ordinary,
                scope.child("stream"),
            )
        })
        .unwrap();
        assert_eq!(
            got.file.root, expected.root,
            "prefix={prefix} zero={zero} suffix={suffix} window={window}"
        );
        assert_eq!(got.file.logical_len, prefix as u64 + zero + suffix as u64);
        consumer.assert_children_precede_parents();
        println!("ZERO_EQUAL prefix={prefix} zero={zero} suffix={suffix} window={window} processed={} chunks={} nodes={}",
            got.zeros_processed, got.chunks_emitted, got.nodes_emitted);
    }
}

#[test]
fn multi_level_repetition_matches_streaming_extent_builder_without_zero_byte_scan() {
    use layerfs_content::file::mapping::ExtentBuilder;
    let capacities = ConstructionPolicy::frozen_default().capacities();
    let raw = [0; 32768];
    // Counts straddle the second-level flush and partition boundaries.
    for count in [24577, 24705, 49153, 65537] {
        let mut repeated = ExtentBuilder::new(&capacities);
        let mut actual = TrackingConsumer::new();
        repeated.push_chunk(b"prefix", None, &mut actual).unwrap();
        repeated
            .push_repeated_chunk(&raw, count, &mut actual)
            .unwrap();
        repeated.push_chunk(b"suffix", None, &mut actual).unwrap();
        let got = repeated.finish(&mut actual).unwrap();
        let mut ordinary = ExtentBuilder::new(&capacities);
        let mut expected = MemoryStore::new();
        ordinary.push_chunk(b"prefix", None, &mut expected).unwrap();
        // Keep the payload once; the public retained-slice path provides an
        // independent ordinary streaming oracle without hashing gigabytes.
        let id = ordinary.push_chunk(&raw, None, &mut expected).unwrap();
        for _ in 1..count {
            ordinary
                .push_extent(
                    layerfs_content::file::mapping::ExtentSlice::new(id, 0, 32768).unwrap(),
                    &mut expected,
                )
                .unwrap();
        }
        ordinary.push_chunk(b"suffix", None, &mut expected).unwrap();
        let want = ordinary.finish(&mut expected).unwrap();
        assert_eq!(got.root, want.root, "count={count}");
        assert_eq!(got.logical_len, want.logical_len);
        assert!(got.nodes < 20);
        actual.assert_children_precede_parents();
    }
}

#[test]
fn terabyte_zero_runs_emit_logarithmic_objects_and_read_exact_boundaries() {
    let policy = ConstructionPolicy::frozen_default();
    for zero in [1 << 20, 1 << 30, 1_u64 << 40] {
        let (prefix, suffix) = (131079, 413);
        let mut consumer = TrackingConsumer::new();
        let got = disabled_scope(|scope| {
            construct_runs(
                policy,
                &policy.capacities(),
                &mut Runs::mixed(prefix, zero, suffix, 997),
                &mut consumer,
                scope.child("runs"),
            )
        })
        .unwrap();
        assert!(got.zeros_processed <= 65536);
        assert!(got.nodes_emitted < 40);
        assert!(got.peak_pending <= 8 * policy.capacities().stream_flush_entries);
        for range in [
            prefix as u64 - 17..prefix as u64 + 31,
            prefix as u64 + zero / 2..prefix as u64 + zero / 2 + 19,
            prefix as u64 + zero - 11..prefix as u64 + zero + suffix as u64,
        ] {
            let mut bytes = Vec::new();
            disabled_scope(|scope| {
                read_range(
                    &consumer.store,
                    got.file.root,
                    range.clone(),
                    &mut bytes,
                    scope.child("read"),
                )
            })
            .unwrap();
            let prefix_data = noise(prefix);
            let suffix_data = noise(suffix);
            let expected: Vec<u8> = range
                .map(|at| {
                    if at < prefix as u64 {
                        prefix_data[at as usize]
                    } else if at < prefix as u64 + zero {
                        0
                    } else {
                        suffix_data[(at - prefix as u64 - zero) as usize]
                    }
                })
                .collect();
            assert_eq!(bytes, expected);
        }
        consumer.assert_children_precede_parents();
        println!("ZERO_SCALE logical_zero={zero} processed={} chunks={} nodes={} peak_pending={} canonical_bytes={}",
            got.zeros_processed, got.chunks_emitted, got.nodes_emitted, got.peak_pending, consumer.store.canonical_bytes());
    }
}

#[test]
fn invalid_windows_and_consumer_failure_stop_the_single_operation() {
    struct Invalid(FileRun);
    impl FileRuns for Invalid {
        fn read_run(&mut self, _: &mut [u8]) -> ContentResult<FileRun> {
            Ok(self.0)
        }
    }
    struct Refused(u64);
    impl FinalizedConsumer for Refused {
        fn accept(&mut self, _: FinalizedObject) -> ContentResult<()> {
            self.0 += 1;
            Err(ContentError::OutputRejected)
        }
    }
    let policy = ConstructionPolicy::frozen_default();
    for run in [FileRun::Data(0), FileRun::Data(32769), FileRun::Zero(0)] {
        let mut sink = Refused(0);
        let error = disabled_scope(|scope| {
            construct_runs(
                policy,
                &policy.capacities(),
                &mut Invalid(run),
                &mut sink,
                scope.child("runs"),
            )
        })
        .unwrap_err();
        assert!(matches!(error, ContentError::InvalidRecord(_)));
        assert_eq!(sink.0, 0);
    }
    let mut sink = Refused(0);
    let error = disabled_scope(|scope| {
        construct_runs(
            policy,
            &policy.capacities(),
            &mut Runs::mixed(0, 1 << 40, 0, 1),
            &mut sink,
            scope.child("runs"),
        )
    })
    .unwrap_err();
    assert!(matches!(error, ContentError::OutputRejected));
    assert_eq!(sink.0, 1);
}

#[test]
fn short_repeated_tail_preserves_mixed_unflushed_extents() {
    use layerfs_content::file::mapping::ExtentBuilder;

    let capacities = ConstructionPolicy::frozen_default().capacities();
    for count in [1, 2, 3] {
        let mut repeated = ExtentBuilder::new(&capacities);
        let mut actual = TrackingConsumer::new();
        let mut ordinary = ExtentBuilder::new(&capacities);
        let mut expected = MemoryStore::new();
        for i in 0..capacities.stream_flush_entries {
            let prefix = vec![i as u8; 7 + i % 11];
            repeated.push_chunk(&prefix, None, &mut actual).unwrap();
            ordinary.push_chunk(&prefix, None, &mut expected).unwrap();
        }
        let raw = [0; 32768];
        repeated
            .push_repeated_chunk(&raw, count, &mut actual)
            .unwrap();
        for _ in 0..count {
            ordinary.push_chunk(&raw, None, &mut expected).unwrap();
        }
        let got = repeated.finish(&mut actual).unwrap();
        let want = ordinary.finish(&mut expected).unwrap();
        assert_eq!(got.logical_len, want.logical_len, "count={count}");
        assert_eq!(got.root, want.root, "count={count}");
        actual.assert_children_precede_parents();
    }
}

/// #88: a small run construction offered a predecessor declares it whole,
/// exactly as the byte constructor does, and returns the same root.
#[test]
fn a_small_run_construction_declares_its_predecessor() {
    use layerfs_content::{construct_runs_with_predecessor, ObjectId, PredecessorBase};
    struct Recording {
        store: MemoryStore,
        declared: Vec<(ObjectId, Vec<ObjectId>)>,
    }
    impl FinalizedConsumer for Recording {
        fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
            self.declared
                .push((object.id(), object.predecessors().ids().collect()));
            self.store.accept(object)
        }
    }
    let policy = ConstructionPolicy::frozen_default();
    let build = |prefix: usize, base: Option<PredecessorBase<'_>>| {
        let mut consumer = Recording {
            store: MemoryStore::new(),
            declared: Vec::new(),
        };
        let root = disabled_scope(|scope| {
            construct_runs_with_predecessor(
                policy,
                &policy.capacities(),
                &mut Runs::mixed(prefix, 0, 0, 4096),
                base,
                &mut consumer,
                scope.child("runs"),
            )
        })
        .unwrap()
        .file
        .root;
        (root, consumer)
    };
    let (base_root, base) = build(30_000, None);
    let (root, consumer) = build(40_000, Some(PredecessorBase::new(&base.store, base_root)));
    assert_ne!(root, base_root);
    assert_eq!(consumer.declared, vec![(root, vec![base_root])]);
    assert_eq!(root, build(40_000, None).0);
}

/// Every accepted object with its role and the ids it was offered.
#[derive(Default)]
struct Offered(Vec<(ObjectId, ObjectRole, Vec<ObjectId>)>);
impl FinalizedConsumer for Offered {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let offers = object.predecessors().ids().collect();
        self.0.push((object.id(), object.role(), offers));
        Ok(())
    }
}

#[test]
fn the_next_version_of_a_whole_file_is_the_object_of_its_bytes_or_the_stored_one() {
    let policy = ConstructionPolicy::frozen_default();
    let whole = |bytes: &[u8]| {
        let mut store = MemoryStore::new();
        let file = disabled_scope(|scope| {
            let scope = scope.child("bytes");
            construct_bytes(policy, &policy.capacities(), bytes, &mut store, scope)
        });
        let root = file.unwrap().root;
        (root, store.canonical(root).unwrap().to_vec())
    };
    let (stored, canonical) = whole(&noise(9_000));
    let stored_view = FileView::from_canonical(stored, canonical).unwrap();
    let next = |source: &mut dyn FileRuns, length| {
        let mut accepted = Offered::default();
        let file = disabled_scope(|scope| {
            construct_next_whole(
                policy,
                &policy.capacities(),
                &stored_view,
                length,
                source,
                &mut accepted,
                scope.child("next"),
            )
        });
        (file.map(|file| (file.root, file.logical_len)), accepted.0)
    };
    for (prefix, zero, suffix, window) in [
        (9_000, 0, 0, 700),
        (9_000, 0, 0, 1 << 20),
        (8_999, 0, 0, 1 << 20),
        (9_000, 1, 0, 1 << 20),
        (0, 9_000, 0, 1),
        (4_096, 40_000, 77, 4_096),
        (1, 131_070, 0, 1),
        (0, 0, 1, 1),
    ] {
        let bytes = [noise(prefix), vec![0; zero], noise(suffix)].concat();
        let length = bytes.len() as u64;
        let mut runs = Runs::mixed(prefix, zero as u64, suffix, window);
        let (file, accepted) = next(&mut runs, length);
        let root = whole(&bytes).0;
        assert_eq!(file.unwrap(), (root, length), "{prefix} {zero} {suffix}");
        if bytes == noise(9_000) {
            assert_eq!((root, accepted), (stored, Vec::new()));
        } else {
            assert_eq!(accepted, [(root, ObjectRole::WholeFile, vec![stored])]);
        }
        // Runs of another length than the one declared give nothing.
        for (declared, last) in [(length - 1, length), (length + 1, length)] {
            let mut runs = Runs::mixed(prefix, zero as u64, suffix, 1 << 20);
            let (file, accepted) = next(&mut runs, declared);
            let refusal = match file.unwrap_err() {
                ContentError::LengthMismatch { expected, actual } => (expected, actual),
                // An empty file and one kept in chunks are not stored whole.
                ContentError::InvalidRecord("whole file length") => {
                    assert!(declared == 0 || declared == 131_072);
                    (declared, last)
                }
                other => panic!("{other:?}"),
            };
            assert_eq!((refusal, accepted), ((declared, last), Vec::new()));
        }
    }
    struct Fixed(FileRun);
    impl FileRuns for Fixed {
        fn read_run(&mut self, _: &mut [u8]) -> ContentResult<FileRun> {
            Ok(self.0)
        }
    }
    for run in [
        FileRun::Data(0),
        FileRun::Data(32_769),
        FileRun::Zero(0),
        FileRun::Zero(u64::MAX),
    ] {
        let (file, accepted) = next(&mut Fixed(run), 100);
        assert!(file.is_err() && accepted.is_empty(), "{run:?}");
    }
}
