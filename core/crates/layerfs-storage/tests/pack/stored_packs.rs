//! Real packs of every accepted version, written by the builds that wrote them.
//!
//! `fixtures/packs/` holds the packs six LayerFS builds stored for the same
//! Saves, with every pack version `parse_header` accepts and the two it
//! refuses (11 and 14). Each object is read
//! back through the real reader, which authenticates it against its identity.
//! The fixtures are frozen: a failure means that stored data can no longer be
//! read, never that a fixture is out of date.

use crate::metadata::{MemoryMetadata, StoredPack};
use crate::support;

use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::filesystem::tree::inode::apply_inode_values;
use layerfs_content::filesystem::{FilesystemObjects, MAXIMUM_SCRATCH_BYTES};
use layerfs_content::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{
    AdvisoryPredecessors, ContentResult, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::location::{ObjectLocation, PackDomain, PackInfo};
use layerfs_storage::pack::layout::{parse_control_header, PackLane, PACK_MAGIC};
use layerfs_storage::port::ObjectKey;
use layerfs_storage::{Storage, StorageError, StoragePolicy};
use std::collections::BTreeSet;
use std::sync::Arc;

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("../fixtures/packs/", $name, ".txt"))
    };
}

/// Each build's packs, and the versions among them.
const FIXTURES: [(&str, &[u32]); 6] = [
    (fixture!("v9-v10-v11-v13"), &[9, 10, 11, 13]),
    (fixture!("v9-v14-v15-v16"), &[9, 14, 15, 16]),
    (fixture!("v9-v15-v16-v17"), &[9, 15, 16, 17]),
    (fixture!("v16-v18-v19-v20"), &[16, 18, 19, 20]),
    (fixture!("v16-v23-v24-v25"), &[16, 23, 24, 25]),
    (TODAY, &[16, 23, 25, 26]),
];
/// Versions the reader refuses by number. A group of them is one bare record,
/// and the reader has expected framed records since version 17. Only Stores of
/// the retired SQLite schema 9 held them, and those are refused at open.
const REFUSED: [u32; 2] = [11, 14];
/// The packs today's encoders write.
const TODAY: &str = fixture!("v16-v23-v25-v26");

/// The noise in the fixtures and in the Saves behind them. It is frozen with
/// them, so it is not the shared `support::noise`, which may change.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..len)
        .map(|_| {
            state ^= state.wrapping_shl(7);
            state ^= state.wrapping_shr(9);
            state ^= state.wrapping_shl(8);
            state as u8
        })
        .collect()
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

fn version(pack: &[u8]) -> u32 {
    u32::from_le_bytes(pack[8..12].try_into().unwrap())
}

/// The lane a fixture pack was written in. The reader refuses versions 11 and
/// 14 by number, so the loader maps the fixture versions itself instead of
/// asking the reader: the fixtures are frozen, and their refusal is under test.
fn lane(pack: &[u8]) -> PackLane {
    match version(pack) {
        9 | 19 | 24 | 26 => PackLane::Ordinary,
        10 | 15 | 20 | 25 => PackLane::Chunk,
        11 | 14 | 17 | 18 | 23 => PackLane::WholeFile,
        13 | 16 => PackLane::Singleton,
        other => panic!("fixture version {other}"),
    }
}

/// One Store of a fixture, rebuilt as the in-memory Store holds it.
struct Store {
    name: String,
    metadata: Arc<MemoryMetadata>,
}

/// Reads a fixture. `README.md` beside the fixtures describes the lines.
fn stores(text: &str) -> Vec<Store> {
    let noise = noise(600_000);
    let mut stores: Vec<Store> = Vec::new();
    let mut body: Vec<u8> = Vec::new();
    let mut pack: Option<(i64, String)> = None;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<&str> = line.split(' ').collect();
        let number = |at: usize| fields[at].parse::<usize>().unwrap();
        // The first line after a pack's bytes completes it.
        if !matches!(fields[0], "hex" | "noise" | "zero") {
            if let Some((pack_id, sha256)) = pack.take() {
                let key = ObjectKey::for_bytes(&body);
                assert_eq!(key.as_bytes()[..], hex(&sha256)[..], "pack {pack_id}");
                let info = PackInfo {
                    pack_id,
                    domain: PackDomain::for_lane(lane(&body)),
                    key,
                    length: body.len(),
                };
                let body = Arc::new(std::mem::take(&mut body));
                let mut state = stores.last().unwrap().metadata.state.lock().unwrap();
                state.packs.insert(pack_id, StoredPack { info, body });
            }
        }
        match fields[0] {
            "store" => {
                let metadata = Arc::new(MemoryMetadata::default());
                let policy = StoragePolicy::new(1, number(2) as u64, 8, 4);
                metadata.state.lock().unwrap().policy = policy;
                let name = fields[1].to_owned();
                stores.push(Store { name, metadata });
            }
            "value" => {
                let value = hex(fields[2]).try_into().unwrap();
                let mut state = stores.last().unwrap().metadata.state.lock().unwrap();
                state.values.insert(number(1) as u32, value);
            }
            "pack" => pack = Some((number(1) as i64, fields[2].to_owned())),
            "hex" => body.extend(hex(fields[1])),
            "noise" => body.extend_from_slice(&noise[number(1)..][..number(2)]),
            "zero" => body.resize(body.len() + number(1), 0),
            "object" => {
                let object_id = ObjectId::from_bytes(&hex(fields[1])).unwrap();
                let mut state = stores.last().unwrap().metadata.state.lock().unwrap();
                let location = ObjectLocation {
                    object_id,
                    role: ObjectRole::from_code(number(2) as u8).unwrap(),
                    canonical_length: number(3),
                    pack_id: *state.packs.keys().last().unwrap(),
                    group_number: number(4),
                    record_number: number(5),
                    base: None,
                };
                state.objects.insert(object_id, location);
            }
            other => panic!("unknown fixture line {other}"),
        }
    }
    stores
}

#[test]
fn every_object_of_every_old_build_reads_back() {
    for (text, versions) in FIXTURES {
        let mut seen = BTreeSet::new();
        for store in stores(text) {
            let (rows, packs) = {
                let state = store.metadata.state.lock().unwrap();
                let rows: Vec<ObjectLocation> = state.objects.values().copied().collect();
                (rows, state.packs.clone())
            };
            seen.extend(packs.values().map(|pack| version(&pack.body)));
            let storage = Storage::new(store.metadata.clone()).unwrap();
            let from = |row: &ObjectLocation| version(&packs[&row.pack_id].body);
            let (refused, rows): (Vec<_>, Vec<_>) = rows
                .into_iter()
                .partition(|row| REFUSED.contains(&from(row)));
            // Refused by their version number at the pack header, and no
            // object in such a pack is ever served.
            for row in refused {
                let pack = &packs[&row.pack_id];
                assert!(
                    matches!(
                        parse_control_header(&pack.body, pack.body.len()),
                        Err(StorageError::UnsupportedPolicy { field })
                            if field == "pack framing version"
                    ),
                    "{} v{}",
                    store.name,
                    from(&row)
                );
                let read = storage.reader().unwrap().read_objects(&[row.object_id]);
                let label = format!("{} v{} {read:?}", store.name, from(&row));
                assert!(read.is_err(), "{label}");
            }
            let ids: Vec<ObjectId> = rows.iter().map(|row| row.object_id).collect();
            let together = storage.reader().unwrap().read_objects(&ids).unwrap();
            for (row, canonical) in rows.iter().zip(&together) {
                let from = from(row);
                let label = format!("{} v{from} {:?}", store.name, row.role);
                assert_eq!(ObjectId::for_bytes(canonical), row.object_id, "{label}");
                assert_eq!(canonical.len(), row.canonical_length, "{label}");
                // Alone, from a fresh reader: its chain is read from the packs.
                let reader = storage.reader().unwrap();
                let alone = reader.read_objects(&[row.object_id]);
                assert_eq!(&alone.unwrap()[0], canonical, "{label}");
            }
        }
        let expected: BTreeSet<u32> = versions.iter().copied().collect();
        assert_eq!(seen, expected, "the versions the fixture holds");
    }
}

/// A version this reader accepts has a real pack here, and no other version
/// is accepted. A new version needs a fixture; an old one cannot be dropped.
/// The refused versions keep their fixtures: a Store may hold such a pack, and
/// the reader must keep refusing it by its version number.
#[test]
fn every_accepted_version_has_a_real_pack() {
    let held: BTreeSet<u32> = FIXTURES
        .iter()
        .flat_map(|(_, v)| v.iter().copied())
        .filter(|version| !REFUSED.contains(version))
        .collect();
    let accepted = |version: &u32| {
        let length = 65_536_u32;
        let mut header = PACK_MAGIC.to_vec();
        for field in [*version, 1, length, 0] {
            header.extend_from_slice(&field.to_le_bytes());
        }
        match parse_control_header(&header, length as usize) {
            Ok(_) => true,
            Err(StorageError::UnsupportedPolicy { .. }) => false,
            Err(error) => panic!("version {version}: {error}"),
        }
    };
    assert_eq!((0..1_024).filter(accepted).collect::<BTreeSet<u32>>(), held);
}

// ------------------------------------------------- the Saves behind the packs

/// Compressible lines that never repeat.
fn text(len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for line in 0_u64.. {
        if out.len() >= len {
            break;
        }
        let word = line.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40;
        out.extend_from_slice(format!("line {line} holds {word:x}\n").as_bytes());
    }
    out.truncate(len);
    out
}

fn edited(mut bytes: Vec<u8>, at: usize) -> Vec<u8> {
    bytes[at..at + 8].copy_from_slice(b"<edited>");
    bytes
}

/// A chunked file: text around a run no codec shrinks.
fn large() -> Vec<u8> {
    [text(24_000), noise(100_000), text(12_000)].concat()
}

fn whole(raw: &[u8]) -> FinalizedObject {
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(raw)).unwrap()
}

fn on(object: FinalizedObject, base: ObjectId) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base).unwrap())
}

fn open(cutoff: u64) -> (Arc<MemoryMetadata>, Storage) {
    let metadata = Arc::new(MemoryMetadata::default());
    metadata.state.lock().unwrap().policy = StoragePolicy::new(1, cutoff, 8, 4);
    (metadata.clone(), Storage::new(metadata).unwrap())
}

fn save(storage: &Storage, objects: impl IntoIterator<Item = FinalizedObject>) {
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object).unwrap();
    }
    save.finish().unwrap();
}

#[derive(Default)]
struct Emitted(Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

/// Inode values that repeat, so few value rows are stored.
fn inode(serial: u64, version: i64) -> (u64, InodeValue) {
    let value = InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(&(serial % 4).to_le_bytes()),
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 1_700_000_000 + version,
            mtime_nanoseconds: 0,
        }),
    };
    (serial, value)
}

/// Saves the pages an inode table's change writes, and answers its root.
fn save_inodes(
    storage: &Storage,
    base: Option<ObjectId>,
    changes: Vec<(u64, InodeValue)>,
) -> ObjectId {
    let reader = storage.reader().unwrap();
    let mut emitted = Emitted::default();
    let rows = changes
        .into_iter()
        .map(|(serial, value)| Ok((serial, Some(value))));
    let (root, _) = apply_inode_values(
        &mut FilesystemObjects::new(&reader, &mut emitted),
        base,
        rows,
        MAXIMUM_SCRATCH_BYTES,
    )
    .unwrap();
    drop(reader);
    // The content roots are made up, so the saved pages name no references.
    let pages = emitted.0.into_iter().map(|object| {
        let predecessors = object.predecessors().clone();
        let parts = object.into_parts();
        FinalizedObject::new(parts.role, parts.canonical)
            .unwrap()
            .with_predecessors(predecessors)
    });
    save(storage, pages);
    root
}

/// The Saves every fixture was written with, in this build.
fn written_now() -> Vec<Arc<MemoryMetadata>> {
    let (small, storage) = open(131_072);
    let first = whole(&text(6_000));
    let base = first.id();
    let others = [whole(&noise(300)), whole(&text(900))];
    save(&storage, [first].into_iter().chain(others));
    save(&storage, [on(whole(&edited(text(6_000), 2_000)), base)]);
    let (one, _, _) = support::construct_file(&large());
    save(&storage, one.finalized());
    let (two, _, _) = support::construct_file(&edited(large(), 8_000));
    let ids = |role| -> Vec<ObjectId> { one.with_role(role).iter().map(|o| o.id()).collect() };
    let mut chunks = ids(ObjectRole::Chunk).into_iter();
    let leaf = ids(ObjectRole::ExtentLeaf)[0];
    let objects = two
        .finalized()
        .into_iter()
        .map(|object| match object.role() {
            ObjectRole::Chunk => on(object, chunks.next().unwrap()),
            ObjectRole::ExtentLeaf => on(object, leaf),
            _ => object,
        });
    save(&storage, objects);

    let (wide, storage) = open(1_048_576);
    let noise = noise(600_000);
    save(&storage, [whole(&noise[..300_000])]);
    let framed = [&text(30_000), &noise[..270_000]].concat();
    save(&storage, [whole(&framed)]);
    let first = whole(&noise[270_000..330_000]);
    let base = first.id();
    save(&storage, [first]);
    save(&storage, [on(whole(&noise[270_000..]), base)]);

    let (inodes, storage) = open(131_072);
    let table = (1..=1_000).map(|serial| inode(serial, 0)).collect();
    let root = save_inodes(&storage, None, table);
    save_inodes(&storage, Some(root), vec![inode(500, 1)]);
    vec![small, wide, inodes]
}

/// Today's encoders write the packs, places and value rows of the newest
/// fixture, byte for byte. When a change of what is written is intended (a new
/// pack version, another codec or selection), add its packs as a new fixture
/// and compare with that one: the old fixture stays, since Stores hold it.
#[test]
fn todays_saves_write_the_newest_fixture() {
    let fixture = stores(TODAY);
    let written = written_now();
    assert_eq!(fixture.len(), written.len());
    for (expected, written) in fixture.iter().zip(&written) {
        let name = &expected.name;
        let expected = expected.metadata.state.lock().unwrap();
        let written = written.state.lock().unwrap();
        assert!(expected.packs.keys().eq(written.packs.keys()), "{name}");
        for (id, pack) in &expected.packs {
            let (old, new) = (pack.body.as_slice(), written.packs[id].body.as_slice());
            let differs = old.iter().zip(new.iter()).position(|(old, new)| old != new);
            let label = format!("{name} pack {id} v{}", version(old));
            assert_eq!(differs, None, "{label}: the first other byte");
            assert_eq!(old.len(), new.len(), "{label}: its length");
        }
        assert_eq!(expected.values, written.values, "{name}");
        let places = |state: &crate::metadata::MetadataState| -> Vec<ObjectLocation> {
            let rows = state.objects.values();
            rows.map(|row| ObjectLocation { base: None, ..*row })
                .collect()
        };
        assert_eq!(places(&expected), places(&written), "{name}");
    }
}
