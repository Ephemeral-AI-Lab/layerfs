//! Fixed bytes of the record and pack forms the encoders write today.
//!
//! The expected bytes are written out by hand from the grammars, so a change of
//! a tag, a field, its width or its order fails here even when the encoder and
//! the decoder change together. Stored bytes are read by every later release: a
//! new form needs a new pack version, and the old one stays readable
//! (`stored_packs.rs`).

use layerfs_content::{ObjectId, ObjectRole};
use layerfs_storage::encoding::delta::record;
use layerfs_storage::encoding::pool::{delta, leaf, program_page, program_page::BranchRecord};
use layerfs_storage::encoding::{encode_full, CompressionWorkspace};
use layerfs_storage::pack::{assemble, build_group, EncodedGroup, GroupCodec, PackLane};
use layerfs_storage::save::SaveProfile;
use layerfs_storage::{StorageCapacities, StoragePolicy};

/// Bytes of a hex string; spaces only group them.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|byte| *byte != b' ').collect();
    let pair = |pair: &[u8]| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    digits.chunks(2).map(pair).collect()
}

const BASE: &str = "b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5";

fn base() -> ObjectId {
    ObjectId::from_bytes(&[0xb5; 32]).unwrap()
}

/// A payload record is `[tag 1][raw length 4][frame length 4][base 32, when
/// the tag is 1][frame]`; the chunk lane has no frame length. Lengths are
/// little-endian. The frame here is the text `frame`.
#[test]
fn payload_records_have_fixed_bytes() {
    for lane in [PackLane::WholeFile, PackLane::Singleton] {
        let full = record::encode(lane, 258, None, b"frame").unwrap();
        assert_eq!(full, hex("00 02010000 05000000 6672616d65"), "{lane:?}");
        let prefix = record::encode(lane, 258, Some(base()), b"frame").unwrap();
        let expected = format!("01 02010000 05000000 {BASE} 6672616d65");
        assert_eq!(prefix, hex(&expected), "{lane:?}");
        let stored = record::encode_stored(lane, 5, b"frame").unwrap();
        assert_eq!(stored, hex("02 05000000 05000000 6672616d65"), "{lane:?}");
    }
    let full = record::encode(PackLane::Chunk, 258, None, b"frame").unwrap();
    assert_eq!(full, hex("00 02010000 6672616d65"));
    let prefix = record::encode(PackLane::Chunk, 258, Some(base()), b"frame").unwrap();
    assert_eq!(prefix, hex(&format!("01 02010000 {BASE} 6672616d65")));
    let stored = record::encode_stored(PackLane::Chunk, 5, b"frame").unwrap();
    assert_eq!(stored, hex("02 05000000 6672616d65"));
}

/// A page program is `[tag 1][base 32][output length 4][instruction count 4]`
/// and its instructions: `00 [offset 4][length 4]` copies from the base, `01
/// [length 4][bytes]` inserts. Inode, directory and extent pages share it.
#[test]
fn a_page_program_has_fixed_bytes() {
    let old: Vec<u8> = (0..128).collect();
    let mut new = old.clone();
    new[64..72].copy_from_slice(b"<edited>");
    let mut budget = 1 << 16;
    let program = delta::build(base(), &old, &new, &mut budget).unwrap();
    let expected = format!(
        "01 {BASE} 80000000 03000000 \
         00 00000000 40000000 \
         01 10000000 3c6564697465643e 48494a4b4c4d4e4f \
         00 50000000 30000000"
    );
    assert_eq!(program, Some(hex(&expected)));
    // The same bytes read back as the page.
    let program = program.unwrap();
    let BranchRecord::Delta {
        base: named,
        output_length,
        count,
        instructions,
    } = program_page::parse(&program).unwrap()
    else {
        panic!("a program is a delta record");
    };
    assert_eq!(named, base());
    assert_eq!(
        delta::apply(&old, instructions, count, output_length).unwrap(),
        new
    );
}

/// A whole inode page is `[tag 0]`, the page's first 44 bytes, and a row
/// `[serial 8][ordinal 4]` per inode: the ordinal names a value row of the
/// Store. The page's own fields are big-endian: `LFSO`, kind 1, payload and
/// value length, `LFS6INT`, version 1, role 7, level and flags, the row count
/// twice, and the rows' canonical bytes.
#[test]
fn a_whole_inode_page_has_fixed_bytes() {
    let body = hex("4c46534f 01 000000c5 000000c1 \
         4c465336494e5400 0001 07 00 00 0002 0000000000000002 00000000000000a2 \
         0000000000000005 00000301 0000000000000009 00000302");
    let record = leaf::encode_full(&body).unwrap();
    assert_eq!(record, [vec![0], body.clone()].concat());
    let leaf::PooledRecord::Full(read) = leaf::parse(&record).unwrap() else {
        panic!("tag 0 is a whole page");
    };
    assert_eq!(read, body);
    assert_eq!(leaf::ordinals(read).unwrap(), [0x301, 0x302]);
}

/// Every other page is `[tag 0][canonical bytes]` when it is stored whole.
#[test]
fn a_whole_ordinary_page_has_fixed_bytes() {
    let canonical = hex("4c46534f 01 00000007 00000003 aabbcc");
    let encoded = encode_full(
        &canonical,
        ObjectRole::DirectoryLeaf,
        &StorageCapacities::from_policy(StoragePolicy::frozen_default()).unwrap(),
        &mut CompressionWorkspace::new().unwrap(),
        &mut SaveProfile::default(),
    )
    .unwrap();
    assert_eq!(encoded.lane, PackLane::Ordinary);
    assert_eq!(encoded.record, [vec![0], canonical].concat());
}

/// A pack is `[LFPACK\0\0][version 4][groups 4][length 4][zero 4]`, one
/// directory entry per group, and the group bodies. An entry is `[start 4]
/// [stored length 4][decoded length 4][codec 1][zero 3]`; the whole-file lane
/// keeps the start only. A body is `[records 4][end offset 4, per record]` and
/// the records.
#[test]
fn an_ordinary_pack_has_fixed_bytes() {
    let raw = build_group(PackLane::Ordinary, &[hex("00aabb"), hex("00cc")], None).unwrap();
    let compressed = EncodedGroup {
        bytes: hex("d1d2d3"),
        decoded_length: 300,
        records: 1,
        codec: GroupCodec::Zstandard,
    };
    assert_eq!(
        assemble(PackLane::Ordinary, &[raw, compressed]).unwrap(),
        hex("4c465041434b0000 1a000000 02000000 4c000000 00000000 \
             38000000 11000000 11000000 00 000000 \
             49000000 03000000 2c010000 01 000000 \
             02000000 03000000 05000000 00aabb 00cc \
             d1d2d3")
    );
}

#[test]
fn a_chunk_pack_has_fixed_bytes() {
    let records = [hex("00 02010000 aabb"), hex("02 01000000 cc")];
    let group = build_group(PackLane::Chunk, &records, None).unwrap();
    assert_eq!(
        assemble(PackLane::Chunk, &[group]).unwrap(),
        hex("4c465041434b0000 19000000 01000000 41000000 00000000 \
             28000000 19000000 19000000 00 000000 \
             02000000 07000000 0d000000 00 02010000 aabb 02 01000000 cc")
    );
}

/// The whole-file lane drops each record's two length fields.
#[test]
fn a_whole_file_pack_has_fixed_bytes() {
    let lane = PackLane::WholeFile;
    let full = record::encode(lane, 258, None, b"frame").unwrap();
    let prefix = record::encode(lane, 258, Some(base()), b"frame").unwrap();
    let stored = record::encode_stored(lane, 3, b"raw").unwrap();
    let groups = [
        build_group(lane, &[full, prefix], None).unwrap(),
        build_group(lane, &[stored], None).unwrap(),
    ];
    let expected = format!(
        "4c465041434b0000 17000000 02000000 64000000 00000000 \
         20000000 58000000 \
         02000000 06000000 2c000000 00 6672616d65 01 {BASE} 6672616d65 \
         01000000 04000000 02 726177"
    );
    assert_eq!(assemble(lane, &groups).unwrap(), hex(&expected));
}

#[test]
fn a_singleton_pack_has_fixed_bytes() {
    let lane = PackLane::Singleton;
    let group = build_group(lane, &[hex("02 02000000 02000000 aabb")], None).unwrap();
    assert_eq!(
        assemble(lane, &[group]).unwrap(),
        hex("4c465041434b0000 10000000 01000000 3b000000 00000000 \
             28000000 13000000 13000000 00 000000 \
             01000000 0b000000 02 02000000 02000000 aabb")
    );
}
