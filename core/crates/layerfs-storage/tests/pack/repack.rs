//! `pack::repack::retain_records` rebuilds a sealed pack from the records its
//! caller keeps: every kept record is byte-identical at its new ordinal, a
//! group that keeps everything is carried over as stored, a group that keeps
//! nothing is left out, and a kept set the pack cannot satisfy is refused.
use layerfs_content::file::mapping::{self, ExtentNode, ExtentSlice};
use layerfs_content::filesystem::name::symlink::SymlinkTarget;
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::encoding::{
    encode_full, framed_record, CompressionWorkspace, DecompressionWorkspace, GROUP_LIMIT,
};
use layerfs_storage::pack::audit::validate_records;
use layerfs_storage::pack::layout::{
    group_view, parse_header, GroupCodec, PackLane, GROUP_COUNT_OFFSET, USED_OFFSET,
};
use layerfs_storage::pack::repack::{record_counts, retain_records, Repacked};
use layerfs_storage::pack::{assemble, build_group, HEADER_LEN, WHOLE_FILE_ENTRY_LEN};
use layerfs_storage::policy::RECORD_COUNT_LIMIT;
use layerfs_storage::save::SaveProfile;
use layerfs_storage::{StorageCapacities, StorageError, StoragePolicy};

/// Deterministic bytes that do not compress.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        out.extend_from_slice(&state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn object(lane: PackLane, seed: u64) -> FinalizedObject {
    match lane {
        PackLane::WholeFile | PackLane::Singleton => FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(&noise(seed, 700 + 13 * seed as usize)).unwrap(),
        ),
        PackLane::Chunk => FinalizedObject::new(
            ObjectRole::Chunk,
            mapping::encode_chunk_object(&noise(seed, 900 + 7 * seed as usize)).unwrap(),
        ),
        // An extent leaf of many slices of one chunk: a metadata page that
        // compresses, like the ones a real tree stores.
        PackLane::Ordinary => FinalizedObject::new(
            ObjectRole::ExtentLeaf,
            mapping::encode_node(
                &ExtentNode::Leaf {
                    subtree_logical_bytes: 64 * 20,
                    extents: (0..20)
                        .map(|_| {
                            ExtentSlice::new(ObjectId::for_bytes(&seed.to_le_bytes()), 0, 64)
                                .unwrap()
                        })
                        .collect(),
                },
                true,
            )
            .unwrap(),
        ),
    }
    .unwrap()
}

/// One pack of `lane` whose groups hold `shape[g]` records each, and every
/// record exactly as it was framed.
fn pack(lane: PackLane, shape: &[usize]) -> (Vec<u8>, Vec<Vec<Vec<u8>>>) {
    let capacities = StorageCapacities::from_policy(StoragePolicy::frozen_default()).unwrap();
    let mut workspace = CompressionWorkspace::new().unwrap();
    let mut profile = SaveProfile::default();
    let mut seed = 1u64;
    let mut records = Vec::new();
    let mut groups = Vec::new();
    for count in shape {
        let mut group = Vec::new();
        for _ in 0..*count {
            let object = object(lane, seed);
            seed += 1;
            let encoded = encode_full(
                object.canonical(),
                object.role(),
                &capacities,
                &mut workspace,
                &mut profile,
            )
            .unwrap();
            // A singleton pack frames the record a whole-file encoding emits.
            if lane != PackLane::Singleton {
                assert_eq!(encoded.lane, lane);
            }
            group.push(encoded.record);
        }
        groups.push(build_group(lane, &group, Some(&mut workspace)).unwrap());
        records.push(group);
    }
    (assemble(lane, &groups).unwrap(), records)
}

/// The decoded records of every group of a pack, as the pack stores them.
fn stored(body: &[u8]) -> Vec<Vec<Vec<u8>>> {
    let header = parse_header(body).unwrap();
    let mut workspace = DecompressionWorkspace::new().unwrap();
    (0..header.group_count)
        .map(|number| {
            let view = group_view(body, header, number).unwrap();
            let bytes = &body[view.start..view.end];
            let group = match view.codec {
                GroupCodec::Raw => bytes.to_vec(),
                GroupCodec::Zstandard => workspace
                    .decompress_group(bytes, view.decoded_length)
                    .unwrap(),
            };
            let mut records = Vec::new();
            while let Ok(record) = framed_record(&group, records.len()) {
                records.push(record.to_vec());
            }
            records
        })
        .collect()
}

fn retain(body: &[u8], keep: &[Vec<usize>]) -> Option<layerfs_storage::pack::repack::Repacked> {
    retain_records(
        body,
        keep,
        &mut CompressionWorkspace::new().unwrap(),
        &mut DecompressionWorkspace::new().unwrap(),
    )
    .unwrap()
}

#[test]
fn kept_records_keep_their_bytes_at_their_new_ordinals_in_every_lane() {
    for lane in [PackLane::WholeFile, PackLane::Chunk, PackLane::Ordinary] {
        let (body, _) = pack(lane, &[5, 3, 4, 2]);
        let before = stored(&body);
        let keep = vec![vec![1, 3, 4], vec![], vec![0, 1, 2, 3], vec![1]];
        let repacked = retain(&body, &keep).expect("records were dropped");
        assert_eq!(
            repacked.groups,
            vec![Some(0), None, Some(1), Some(2)],
            "{lane:?}: the emptied group is left out and later groups move up"
        );
        assert_eq!(repacked.records, 8);
        assert!(repacked.body.len() < body.len(), "{lane:?} shrank");
        assert_eq!(
            validate_records(&repacked.body, &mut || true).unwrap(),
            8,
            "{lane:?}: the rebuilt pack is a well-formed pack of the kept records"
        );
        let header = parse_header(&repacked.body).unwrap();
        assert_eq!(header.lane, lane);
        assert_eq!(header.group_count, 3);
        let after = stored(&repacked.body);
        for (group, kept) in keep.iter().enumerate() {
            let Some(moved) = repacked.groups[group] else {
                continue;
            };
            assert_eq!(after[moved].len(), kept.len());
            for (position, record) in kept.iter().enumerate() {
                assert_eq!(
                    after[moved][position], before[group][*record],
                    "{lane:?} group {group} record {record}"
                );
            }
        }
    }
}

#[test]
fn a_group_that_keeps_every_record_is_carried_over_as_stored() {
    for lane in [PackLane::WholeFile, PackLane::Chunk, PackLane::Ordinary] {
        let (body, _) = pack(lane, &[3, 6]);
        let old = parse_header(&body).unwrap();
        let kept_view = group_view(&body, old, 1).unwrap();
        let repacked = retain(&body, &[vec![], vec![0, 1, 2, 3, 4, 5]]).unwrap();
        let new = parse_header(&repacked.body).unwrap();
        let view = group_view(&repacked.body, new, 0).unwrap();
        assert_eq!(view.codec, kept_view.codec);
        assert_eq!(
            &repacked.body[view.start..view.end],
            &body[kept_view.start..kept_view.end],
            "{lane:?}: the stored group bytes are unchanged"
        );
    }
}

#[test]
fn a_compressed_group_is_decoded_and_built_again() {
    let (body, records) = pack(PackLane::Ordinary, &[12]);
    let header = parse_header(&body).unwrap();
    assert_eq!(
        group_view(&body, header, 0).unwrap().codec,
        GroupCodec::Zstandard,
        "the fixture group is stored compressed"
    );
    let keep = vec![vec![0, 2, 4, 6, 8, 10]];
    let repacked = retain(&body, &keep).unwrap();
    let after = stored(&repacked.body);
    assert_eq!(after.len(), 1);
    for (position, record) in keep[0].iter().enumerate() {
        assert_eq!(after[0][position], records[0][*record]);
    }
    let rebuilt = parse_header(&repacked.body).unwrap();
    assert_eq!(
        group_view(&repacked.body, rebuilt, 0).unwrap().codec,
        GroupCodec::Zstandard,
        "six similar pages still compress"
    );
}

#[test]
fn a_pack_that_already_holds_exactly_the_kept_records_is_left_alone() {
    for lane in [PackLane::WholeFile, PackLane::Chunk, PackLane::Ordinary] {
        let (body, _) = pack(lane, &[2, 3]);
        assert!(retain(&body, &[vec![0, 1], vec![0, 1, 2]]).is_none());
    }
    let (singleton, _) = pack(PackLane::Singleton, &[1]);
    assert!(
        retain(&singleton, &[vec![0]]).is_none(),
        "a singleton pack has nothing to drop"
    );
}

#[test]
fn a_kept_set_the_pack_cannot_satisfy_is_refused() {
    let (body, _) = pack(PackLane::WholeFile, &[3, 2]);
    let refuse = |keep: &[Vec<usize>]| {
        retain_records(
            &body,
            keep,
            &mut CompressionWorkspace::new().unwrap(),
            &mut DecompressionWorkspace::new().unwrap(),
        )
        .is_err()
    };
    assert!(refuse(&[vec![0, 3], vec![0]]), "a record past the group");
    assert!(refuse(&[vec![1, 0], vec![0]]), "records out of order");
    assert!(refuse(&[vec![1, 1], vec![0]]), "a record named twice");
    assert!(refuse(&[vec![], vec![]]), "no record kept at all");
    assert!(refuse(&[vec![0]]), "a group left unnamed");
    assert!(
        refuse(&[vec![0], vec![0], vec![0]]),
        "a group the pack lacks"
    );
}

#[test]
fn record_counts_are_read_from_the_pack_itself_in_every_lane() {
    let mut workspace = DecompressionWorkspace::new().unwrap();
    for lane in [PackLane::WholeFile, PackLane::Chunk, PackLane::Ordinary] {
        let (body, _) = pack(lane, &[5, 3, 12, 2]);
        assert_eq!(
            record_counts(&body, &mut workspace).unwrap(),
            vec![5, 3, 12, 2],
            "{lane:?}"
        );
        let repacked = retain(&body, &[vec![1, 3, 4], vec![], vec![0, 5, 11], vec![1]]).unwrap();
        assert_eq!(
            record_counts(&repacked.body, &mut workspace).unwrap(),
            vec![3, 3, 1],
            "{lane:?}: the rebuilt pack states the kept records, group by group"
        );
    }
    let (compressed, _) = pack(PackLane::Ordinary, &[12]);
    let header = parse_header(&compressed).unwrap();
    assert_eq!(
        group_view(&compressed, header, 0).unwrap().codec,
        GroupCodec::Zstandard
    );
    assert_eq!(
        record_counts(&compressed, &mut workspace).unwrap(),
        vec![12]
    );
    let (singleton, _) = pack(PackLane::Singleton, &[1]);
    assert_eq!(record_counts(&singleton, &mut workspace).unwrap(), vec![1]);
    // A pack cut short is refused, not counted.
    assert!(record_counts(&compressed[..compressed.len() - 1], &mut workspace).is_err());
}

/// A small object of `lane`, distinct for the first 62,500 seeds: a symlink
/// target, a chunk or a whole-file payload of a few bytes, each small enough
/// that one group holds a thousand and more records.
fn small_object(lane: PackLane, seed: u64) -> FinalizedObject {
    match lane {
        PackLane::Ordinary => {
            SymlinkTarget::new(vec![(seed % 250 + 1) as u8, (seed / 250 % 250 + 1) as u8])
                .unwrap()
                .finalize()
                .unwrap()
        }
        PackLane::Chunk => FinalizedObject::new(
            ObjectRole::Chunk,
            mapping::encode_chunk_object(&noise(seed, 8)).unwrap(),
        )
        .unwrap(),
        PackLane::WholeFile => FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(&noise(seed, 8)).unwrap(),
        )
        .unwrap(),
        PackLane::Singleton => unreachable!("a singleton pack holds one record alone"),
    }
}

/// The framed records of the small objects `from..from + count` of `lane`.
fn small_records(lane: PackLane, from: u64, count: usize) -> Vec<Vec<u8>> {
    let capacities = StorageCapacities::from_policy(StoragePolicy::frozen_default()).unwrap();
    let mut workspace = CompressionWorkspace::new().unwrap();
    let mut profile = SaveProfile::default();
    (from..from + count as u64)
        .map(|seed| {
            let object = small_object(lane, seed);
            let encoded = encode_full(
                object.canonical(),
                object.role(),
                &capacities,
                &mut workspace,
                &mut profile,
            )
            .unwrap();
            assert_eq!(encoded.lane, lane);
            encoded.record
        })
        .collect()
}

/// A pack of `lane` whose group `g` holds `shape[g]` small records, its groups
/// stored under `stored_as`. A Save compresses an ordinary group only when
/// that pays and stores it [`GroupCodec::Raw`] otherwise, a shape a pack may
/// carry and a reader accepts.
fn small_pack(lane: PackLane, shape: &[usize], stored_as: GroupCodec) -> Vec<u8> {
    let mut workspace = CompressionWorkspace::new().unwrap();
    let mut from = 1;
    let groups: Vec<_> = shape
        .iter()
        .map(|held| {
            let records = small_records(lane, from, *held);
            from += *held as u64;
            build_group(
                lane,
                &records,
                (stored_as == GroupCodec::Zstandard).then_some(&mut workspace),
            )
            .unwrap()
        })
        .collect();
    assemble(lane, &groups).unwrap()
}

/// Every lane a repack rebuilds, with the codec its source group is stored
/// under: an ordinary group compressed as a Save stores it, the same records
/// stored raw, and the two payload lanes, which store raw only.
const LANES: [(PackLane, GroupCodec); 4] = [
    (PackLane::Ordinary, GroupCodec::Zstandard),
    (PackLane::Ordinary, GroupCodec::Raw),
    (PackLane::Chunk, GroupCodec::Raw),
    (PackLane::WholeFile, GroupCodec::Raw),
];

/// Rebuilds `body` with `keep` and proves the whole answer: the group mapping
/// and the record count, a pack of the same lane that validates and states the
/// kept record count of every group, a group that kept every record carried
/// over as stored, and every kept record at its new ordinal, byte for byte.
fn assert_retained(lane: PackLane, body: &[u8], keep: &[Vec<usize>]) -> Repacked {
    let before = stored(body);
    let old = parse_header(body).unwrap();
    let repacked = retain(body, keep).expect("the pack lost records and was rebuilt");
    let mut expected = Vec::with_capacity(keep.len());
    let mut groups = 0;
    for kept in keep {
        expected.push((!kept.is_empty()).then_some(groups));
        groups += usize::from(!kept.is_empty());
    }
    assert_eq!(repacked.groups, expected, "{lane:?}: the group mapping");
    let counts: Vec<usize> = keep
        .iter()
        .filter(|kept| !kept.is_empty())
        .map(Vec::len)
        .collect();
    assert_eq!(repacked.records, counts.iter().sum::<usize>() as u64);
    let header = parse_header(&repacked.body).unwrap();
    assert_eq!(header.lane, lane);
    assert_eq!(
        header.group_count,
        counts.len(),
        "{lane:?}: an emptied group is left out"
    );
    assert_eq!(
        validate_records(&repacked.body, &mut || true).unwrap(),
        repacked.records,
        "{lane:?}: a well-formed pack of exactly the kept records"
    );
    assert_eq!(
        record_counts(&repacked.body, &mut DecompressionWorkspace::new().unwrap()).unwrap(),
        counts,
        "{lane:?}: the record counts the rebuilt pack states"
    );
    let after = stored(&repacked.body);
    for (group, kept) in keep.iter().enumerate() {
        let Some(moved) = repacked.groups[group] else {
            continue;
        };
        if kept.len() == before[group].len() {
            let was = group_view(body, old, group).unwrap();
            let view = group_view(&repacked.body, header, moved).unwrap();
            assert_eq!(
                view.codec, was.codec,
                "{lane:?} group {group} is carried over"
            );
            assert_eq!(
                &repacked.body[view.start..view.end],
                &body[was.start..was.end],
                "{lane:?} group {group}: the stored bytes are unchanged"
            );
        }
        assert_eq!(after[moved].len(), kept.len(), "{lane:?} group {group}");
        for (position, record) in kept.iter().enumerate() {
            assert_eq!(
                after[moved][position], before[group][*record],
                "{lane:?} group {group}: record {record} at its new ordinal {position}"
            );
        }
    }
    repacked
}

#[test]
fn a_group_keeping_all_but_one_of_a_thousand_records_is_rebuilt_in_every_lane() {
    for (lane, stored_as) in LANES {
        for held in [101, 1_001] {
            let body = small_pack(lane, &[held], stored_as);
            let header = parse_header(&body).unwrap();
            assert_eq!(
                header.group_count, 1,
                "{lane:?}: one group holds every record"
            );
            assert_eq!(group_view(&body, header, 0).unwrap().codec, stored_as);
            assert_eq!(
                record_counts(&body, &mut DecompressionWorkspace::new().unwrap()).unwrap(),
                [held],
                "{lane:?} {stored_as:?}"
            );
            // The middle record goes, and every record after it moves up one.
            let keep = vec![(0..held).filter(|record| *record != held / 2).collect()];
            let repacked = assert_retained(lane, &body, &keep);
            assert_eq!(repacked.groups, [Some(0)]);
            assert_eq!(repacked.records, held as u64 - 1);
        }
    }
}

#[test]
fn records_picked_through_several_groups_keep_their_order_in_the_rebuilt_pack() {
    for (lane, stored_as) in LANES {
        let body = small_pack(lane, &[1_001, 40, 1_001], stored_as);
        // The odd records of the first group, the eighth record of the middle
        // one alone, and every seventh record of the last.
        let keep = vec![
            (0..1_001).filter(|record| record % 2 == 1).collect(),
            vec![7],
            (0..1_001).step_by(7).collect(),
        ];
        let repacked = assert_retained(lane, &body, &keep);
        assert_eq!(repacked.groups, [Some(0), Some(1), Some(2)]);
        assert_eq!(repacked.records, 500 + 1 + 143);
    }
}

#[test]
fn a_group_kept_whole_is_carried_over_beside_a_group_kept_in_part() {
    for (lane, stored_as) in LANES {
        let body = small_pack(lane, &[1_001, 1_001], stored_as);
        // The first group loses nothing; the second loses its first record.
        let keep = vec![(0..1_001).collect(), (1..1_001).collect()];
        let repacked = assert_retained(lane, &body, &keep);
        assert_eq!(repacked.groups, [Some(0), Some(1)]);
        assert_eq!(repacked.records, 2_001);
    }
}

#[test]
fn large_groups_that_lose_nothing_are_left_alone_and_emptied_ones_are_left_out() {
    for (lane, stored_as) in LANES {
        let body = small_pack(lane, &[1_001, 7, 1_001], stored_as);
        let whole: Vec<Vec<usize>> = [1_001, 7, 1_001]
            .iter()
            .map(|held| (0..*held).collect())
            .collect();
        assert!(
            retain(&body, &whole).is_none(),
            "{lane:?}: the pack already holds exactly the kept records"
        );
        let keep = vec![whole[0].clone(), vec![], whole[2].clone()];
        let repacked = assert_retained(lane, &body, &keep);
        assert_eq!(repacked.groups, [Some(0), None, Some(1)]);
        assert_eq!(repacked.records, 2_002);
    }
    let (singleton, _) = pack(PackLane::Singleton, &[1]);
    assert!(retain(&singleton, &[vec![0]]).is_none());
    assert!(
        retain(&singleton, &[vec![]]).is_none(),
        "a singleton pack has nothing to drop"
    );
}

#[test]
fn a_group_filled_to_its_ceiling_keeps_all_but_one_record() {
    // A group body of the ordinary and chunk lanes is bounded by 64 KiB, so
    // the fullest group of these records is the last one that frames inside it.
    for (lane, stored_as) in [
        (PackLane::Ordinary, GroupCodec::Zstandard),
        (PackLane::Chunk, GroupCodec::Raw),
    ] {
        let record = small_records(lane, 1, 1)[0].len();
        let full = (GROUP_LIMIT - 4) / (record + 4);
        let framed = |held: usize| assemble::framed_length(&small_records(lane, 1, held)).unwrap();
        assert!(
            framed(full) <= GROUP_LIMIT && framed(full + 1) > GROUP_LIMIT,
            "{lane:?}: {full} records fill one group"
        );
        let body = small_pack(lane, &[full], stored_as);
        let keep = vec![(0..full - 1).collect()];
        let repacked = assert_retained(lane, &body, &keep);
        assert_eq!(repacked.records, full as u64 - 1);
    }
    // The compact whole-file lane is bounded by its record count first.
    let lane = PackLane::WholeFile;
    let one_too_many = small_records(lane, 1, RECORD_COUNT_LIMIT + 1);
    assert!(matches!(
        build_group(lane, &one_too_many, None),
        Err(StorageError::Integrity("compact group record count"))
    ));
    let body = small_pack(lane, &[RECORD_COUNT_LIMIT], GroupCodec::Raw);
    let keep = vec![(0..RECORD_COUNT_LIMIT - 1).collect()];
    assert_eq!(
        assert_retained(lane, &body, &keep).records,
        RECORD_COUNT_LIMIT as u64 - 1
    );
}

#[test]
fn a_damaged_pack_or_kept_set_is_refused_with_nothing_rebuilt() {
    let (lane, stored_as) = (PackLane::WholeFile, GroupCodec::Raw);
    let body = small_pack(lane, &[101, 5], stored_as);
    let keep = vec![(0..100).collect::<Vec<_>>(), (0..5).collect()];
    assert_eq!(assert_retained(lane, &body, &keep).records, 105);
    let refuse = |body: &[u8], keep: &[Vec<usize>]| match retain_records(
        body,
        keep,
        &mut CompressionWorkspace::new().unwrap(),
        &mut DecompressionWorkspace::new().unwrap(),
    ) {
        Err(error) => error,
        Ok(_) => panic!("a damaged pack was rebuilt"),
    };
    let refused = |bytes: &[u8]| refuse(bytes, &keep);
    // `body` with the four bytes at `at` replaced by `value`.
    let damaged = |at: usize, value: u32| {
        let mut bytes = body.clone();
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        bytes
    };
    let word = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());

    // The control area: its magic, a framing this reader does not implement,
    // a group count of none and a reserved word that is not zero.
    assert!(matches!(
        refused(&damaged(0, u32::from_be_bytes(*b"XFPA"))),
        StorageError::Integrity("pack magic")
    ));
    assert!(matches!(
        refused(&damaged(8, 99)),
        StorageError::UnsupportedPolicy {
            field
        } if field == "pack framing version"
    ));
    assert!(matches!(
        refused(&damaged(GROUP_COUNT_OFFSET, 0)),
        StorageError::Integrity("pack group count")
    ));
    assert!(matches!(
        refused(&damaged(20, 1)),
        StorageError::Integrity("pack reserved field")
    ));
    // A pack shorter than the length its control area declares.
    assert!(matches!(
        refused(&body[..body.len() - 1]),
        StorageError::Integrity("pack length")
    ));

    // A group extent that runs past the pack: where the second group starts.
    assert!(matches!(
        refused(&damaged(
            HEADER_LEN + WHOLE_FILE_ENTRY_LEN,
            body.len() as u32 + 100
        )),
        StorageError::Integrity("compact group extent")
    ));

    // The record directory of the raw first group: a count of none, or one
    // past the record count bound.
    let header = parse_header(&body).unwrap();
    let group = group_view(&body, header, 0).unwrap();
    let at = group.start;
    for count in [0, RECORD_COUNT_LIMIT as u32 + 1] {
        assert!(matches!(
            refused(&damaged(at, count)),
            StorageError::Integrity("group record directory")
        ));
    }
    let end = |record: usize| at + 4 + 4 * record;
    // One record more than the group holds: its area cannot end where such a
    // directory says.
    assert!(matches!(
        refused(&damaged(at, 102)),
        StorageError::Integrity("record end ordering")
    ));
    // An end offset that does not advance, and one past the record area.
    assert!(matches!(
        refused(&damaged(end(50), word(&body, end(49)))),
        StorageError::Integrity("record end ordering")
    ));
    assert!(matches!(
        refused(&damaged(end(100), word(&body, end(100)) + 1)),
        StorageError::Integrity("record end ordering")
    ));
    // A last end offset that stops short of the end of the record area.
    assert!(matches!(
        refused(&damaged(end(100), word(&body, end(100)) - 1)),
        StorageError::Integrity("record area length")
    ));
    // A record area one byte short, in a pack that declares its shorter length.
    let mut bytes = body[..body.len() - 1].to_vec();
    let shorter = bytes.len() as u32;
    bytes[USED_OFFSET..USED_OFFSET + 4].copy_from_slice(&shorter.to_le_bytes());
    assert!(matches!(
        refused(&bytes),
        StorageError::Integrity("record end ordering")
    ));
    // A directory the second group is too short to hold.
    assert!(matches!(
        refused(&damaged(group_view(&body, header, 1).unwrap().start, 1_000)),
        StorageError::Integrity("group record directory")
    ));

    // A kept set the pack cannot satisfy.
    for (bad, why) in [
        (vec![vec![0_usize, 101], vec![0]], "a record past the group"),
        (vec![vec![1, 0], vec![0]], "records out of order"),
        (vec![vec![1, 1], vec![0]], "a record named twice"),
    ] {
        assert!(
            matches!(
                refuse(&body, &bad),
                StorageError::Integrity("repack kept record")
            ),
            "{why}"
        );
    }
    assert!(matches!(
        refuse(&body, &[vec![0]]),
        StorageError::Integrity("repack group count")
    ));
    assert!(matches!(
        refuse(&body, &[vec![0], vec![0], vec![0]]),
        StorageError::Integrity("repack group count")
    ));
    assert!(matches!(
        refuse(&body, &[vec![], vec![]]),
        StorageError::Integrity("repack keeps no record")
    ));

    // The directory entry of a chunk group: a body as long as the whole pack.
    let body = small_pack(PackLane::Chunk, &[101], GroupCodec::Raw);
    let keep = vec![(0..100).collect::<Vec<_>>()];
    let refused = |bytes: &[u8]| refuse(bytes, &keep);
    let mut bytes = body.clone();
    bytes[HEADER_LEN + 4..HEADER_LEN + 8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    assert!(matches!(
        refused(&bytes),
        StorageError::Integrity("group extent")
    ));
    // A compressed ordinary group that no longer decodes.
    let body = small_pack(PackLane::Ordinary, &[101], GroupCodec::Zstandard);
    let header = parse_header(&body).unwrap();
    let group = group_view(&body, header, 0).unwrap();
    let mut bytes = body.clone();
    bytes[group.start + (group.end - group.start) / 2] ^= 0xff;
    assert!(matches!(
        refused(&bytes),
        StorageError::Integrity("Zstandard codec failure")
    ));
}
