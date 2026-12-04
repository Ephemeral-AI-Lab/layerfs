//! #272 P0 probe: the pending-conflict marker scan (`paths_with_markers`)
//! through a Commit's Save on a real Store, counted by SQL work (statements,
//! PostgreSQL round trips) and by the Store's own diagnostics (locates,
//! locator misses, group and pack reads). Ignored: run by hand, one cold
//! sample per case (a new Store open, so its caches are empty):
//!
//! ```text
//! cargo test -p layerfs-store-service --test read_round_trips marker_scan -- --ignored --nocapture
//! ```
//!
//! The PostgreSQL arm needs `LAYERFS_TEST_POSTGRES_URL` (NOT_RUN without it).
//! `MARKER_SCAN_MIB` (default `16`) sets the file size and `MARKER_SCAN_SHAPES`
//! (default every shape) the shapes, as in the Content probe
//! (`layerfs-content` `tests/compare/marker_probe.rs`); `MARKER_SCAN_TEXT=noise`
//! fills lines with letters that compress little, so a 1 MiB group spans
//! several packs (#272 P1b). Each case prints one
//! `MARKER_SCAN` JSON line; on Linux it includes the scan's resident peak
//! above the resident size the scan started at. Each case is followed by
//! `<case>.retry` on another new open: the same scan given the verdicts the
//! first one returned, as a retried Commit gives its pending merge's (#272
//! P3), so only the path is looked up.
use crate::rt::{self, Backend, Store, BINDING, CURSOR};

use layerfs_content::file::mapping::{
    emit_file_state, encode_chunk_object, ExtentBuilder, ExtentSlice,
};
use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, FilesystemRootId, InodeUpdate, PathName,
};
use layerfs_content::merge::paths_with_markers;
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{
    construct_bytes, AuthenticatedObjects, ConstructionPolicy, ContentResult, FinalizedConsumer,
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_persistence::{Handles, SqlWork};
use layerfs_storage::{Diagnostics, Storage};
use layerfs_telemetry::timer::Timing;
use std::cell::Cell;
use std::time::Instant;

const BLOCK: &[u8] = b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n";
const LETTERS: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/";

#[derive(Default)]
pub(super) struct Emitted(pub(super) Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

/// Distinct text of `len` bytes for piece `index` (as the Content probe);
/// `noise` fills lines with letters that compress little.
fn piece(index: usize, len: usize, marked: bool, noise: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 64);
    if index == 0 && marked {
        out.extend_from_slice(BLOCK);
    }
    out.extend_from_slice(format!("piece {index:09}\n").as_bytes());
    let mut line = 0_usize;
    while out.len() < len {
        let mut text = format!("{index:09}.{line:04} ");
        if noise {
            // Letters that compress little, so a group spans packs (P1b).
            let mut x = ((index as u64) << 24) ^ line as u64 ^ 0x9E37_79B9_7F4A_7C15;
            for _ in 0..60 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                text.push(char::from(LETTERS[(x % 64) as usize]));
            }
            text.push('\n');
        } else {
            text.push_str("the quick brown fox\n");
        }
        out.extend_from_slice(text.as_bytes());
        line += 1;
    }
    out.truncate(len);
    out.pop();
    out.push(b'\n');
    out
}

/// One file of `bytes` logical bytes in `shape` (as the Content probe).
pub(super) fn build(
    out: &mut Emitted,
    shape: &str,
    bytes: usize,
    marked: bool,
    noise: bool,
) -> ObjectId {
    let policy = ConstructionPolicy::frozen_default();
    if shape == "normal" {
        let text: Vec<u8> = (0..bytes / 32_768)
            .flat_map(|index| piece(index, 32_768, marked, noise))
            .collect();
        return Timing::disabled("file", |scope| {
            construct_bytes(
                policy,
                &policy.capacities(),
                &text,
                out,
                scope.child("file"),
            )
        })
        .0
        .unwrap()
        .root;
    }
    let mut builder = ExtentBuilder::new(&policy.capacities());
    match shape {
        "fragmented" | "full" => {
            let size = if shape == "full" { 32_768 } else { 2_048 };
            for index in 0..bytes / size {
                builder
                    .push_chunk(&piece(index, size, marked, noise), None, out)
                    .unwrap();
            }
        }
        "sliced" => {
            for index in 0..bytes / 2_048 {
                let mut raw = piece(index, 8_192, marked, noise);
                let at = 2_048 * (index % 4);
                if at > 0 {
                    raw[at..at + 2_048].copy_from_slice(&piece(index, 2_048, false, noise));
                }
                let object =
                    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(&raw).unwrap())
                        .unwrap();
                let id = object.id();
                out.accept(object).unwrap();
                builder
                    .push_extent(ExtentSlice::new(id, at as u32, 2_048).unwrap(), out)
                    .unwrap();
            }
        }
        other => panic!("unknown shape {other}"),
    }
    let mapping = builder.finish(out).unwrap().root.unwrap();
    emit_file_state(out, mapping).unwrap()
}

pub(super) fn value(kind: InodeKind, content_root: ObjectId) -> InodeValue {
    InodeValue {
        kind,
        namespace_ref_count: 0,
        content_root,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: if kind == InodeKind::Directory {
                0o755
            } else {
                0o644
            },
            mtime_seconds: 1_700_000_000,
            mtime_nanoseconds: 0,
        }),
    }
}

pub(super) fn storage(handles: &Handles) -> Storage {
    match handles {
        Handles::Sqlite(handles) => Storage::new(handles.storage.clone()).unwrap(),
        Handles::Postgres(handles) => Storage::new(handles.storage.clone()).unwrap(),
    }
}

/// Saves one root holding `/<shape>-<marked|resolved>` for every case, in
/// one Save, and returns it with the case names.
fn save_files(store: &Store, shapes: &[&str], bytes: usize) -> (ObjectId, Vec<String>) {
    let noise = std::env::var("MARKER_SCAN_TEXT").is_ok_and(|text| text == "noise");
    let mut emitted = Emitted::default();
    let mut files = Vec::new();
    for shape in shapes {
        for marked in [true, false] {
            let name = format!("{shape}-{}", if marked { "marked" } else { "resolved" });
            files.push((name, build(&mut emitted, shape, bytes, marked, noise)));
        }
    }
    files.sort();
    let root = save_named(store, emitted, &files);
    (root, files.into_iter().map(|(name, _)| name).collect())
}

/// Saves `emitted` and one root holding `/<name>` for each of `files`
/// (sorted by name), in one Save, and returns the root.
pub(super) fn save_named(
    store: &Store,
    mut emitted: Emitted,
    files: &[(String, ObjectId)],
) -> ObjectId {
    let handles = Handles::open_writable(&store.selection(), BINDING, CURSOR).unwrap();
    let storage = storage(&handles);
    let mut changes = Vec::new();
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: value(InodeKind::Directory, ObjectId::for_bytes(b"root")),
    }];
    for (index, (name, root)) in files.iter().enumerate() {
        let serial = index as u64 + 2;
        changes.push((PathName::new(name).unwrap(), Some(serial)));
        inodes.push(InodeUpdate {
            serial,
            value: value(InodeKind::RegularFile, *root),
        });
    }
    let new: Vec<u64> = (1..=files.len() as u64 + 1).collect();
    let directories = [DirectoryUpdate { parent: 1, changes }];
    let input = FilesystemInput {
        base: None,
        scope: scope_for_seed([0x72; 32]),
        root_serial: 1,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &new,
        resources: FilesystemResources::default(),
    };
    let reader = storage.reader().unwrap();
    let root = {
        let mut objects = FilesystemObjects::new(&reader, &mut emitted);
        build_filesystem(&mut objects, &input, None).unwrap().root.0
    };
    drop(reader);
    let save = storage.begin_save().unwrap();
    for object in emitted.0 {
        save.accept(object).unwrap();
    }
    save.finish().unwrap();
    drop(storage);
    handles.close();
    root
}

/// Counts every Content demand the scan makes of the Save.
struct Counted<'a, 'b> {
    inner: &'a layerfs_storage::Save<'b>,
    calls: Cell<u64>,
    ids: Cell<u64>,
    bytes: Cell<u64>,
    max_ids: Cell<u64>,
    max_bytes: Cell<u64>,
    lookups: Cell<u64>,
    looked_up: Cell<u64>,
}
impl Counted<'_, '_> {
    fn count(&self, ids: &[ObjectId], values: &[Vec<u8>]) {
        let bytes: u64 = values.iter().map(|value| value.len() as u64).sum();
        self.calls.set(self.calls.get() + 1);
        self.ids.set(self.ids.get() + ids.len() as u64);
        self.bytes.set(self.bytes.get() + bytes);
        self.max_ids.set(self.max_ids.get().max(ids.len() as u64));
        self.max_bytes.set(self.max_bytes.get().max(bytes));
    }
}
impl AuthenticatedObjects for Counted<'_, '_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let values = self.inner.read_canonical_batch(ids)?;
        self.count(ids, &values);
        Ok(values)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        self.lookups.set(self.lookups.get() + 1);
        self.looked_up.set(self.looked_up.get() + ids.len() as u64);
        AuthenticatedObjects::canonical_lengths(self.inner, ids)
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let values = self.inner.read_canonical_batch_within(ids, bytes, scope)?;
        self.count(ids, &values);
        Ok(values)
    }
}

/// `VmHWM` and `VmRSS` in KiB (Linux); the peak is reset first by `reset`.
pub(super) fn memory(reset: bool) -> Option<(u64, u64)> {
    if reset {
        std::fs::write("/proc/self/clear_refs", "5").ok()?;
    }
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |key: &str| {
        status
            .lines()
            .find(|line| line.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    Some((field("VmHWM:")?, field("VmRSS:")?))
}

pub(super) fn diagnostics_json(d: &Diagnostics, before: &Diagnostics) -> String {
    format!(
        "{{\"locate\":{},\"locator_misses\":{},\"locator_hits\":{},\"group_reads\":{},\"group_read_bytes\":{},\"read_packs\":{},\"pack_read_bytes\":{},\"whole_selected\":{},\"range_selected\":{},\"payload_reads\":{},\"pack_hits\":{},\"pack_misses\":{}}}",
        d.locate - before.locate,
        d.locator_misses - before.locator_misses,
        d.locator_hits - before.locator_hits,
        d.group_reads - before.group_reads,
        d.group_read_bytes - before.group_read_bytes,
        d.read_packs - before.read_packs,
        d.pack_read_bytes - before.pack_read_bytes,
        d.whole_selected - before.whole_selected,
        d.range_selected - before.range_selected,
        d.payload_reads - before.payload_reads,
        d.pack_hits - before.pack_hits,
        d.pack_misses - before.pack_misses,
    )
}

fn scenarios(store: &mut Store) {
    let mib: usize = std::env::var("MARKER_SCAN_MIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(16);
    let shapes = std::env::var("MARKER_SCAN_SHAPES")
        .unwrap_or_else(|_| "fragmented,sliced,full,normal".to_owned());
    let shapes: Vec<&str> = shapes.split(',').collect();
    let source = store.dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
    store.init(&source, &mut |_, _| {});
    let (root, names) = save_files(store, &shapes, mib << 20);
    let mut known = Vec::new();
    for (name, retry) in names.iter().flat_map(|name| [(name, false), (name, true)]) {
        let case = if retry {
            format!("{name}.retry")
        } else {
            name.clone()
        };
        let given = if retry {
            std::mem::take(&mut known)
        } else {
            Vec::new()
        };
        // A new Store open per case: no locator, pack or group is cached.
        let handles = Handles::open_writable(&store.selection(), BINDING, CURSOR).unwrap();
        let storage = storage(&handles);
        let save = storage
            .begin_save()
            .map(layerfs_storage::Save::joining_metadata_reads)
            .unwrap();
        let counted = Counted {
            inner: &save,
            calls: Cell::new(0),
            ids: Cell::new(0),
            bytes: Cell::new(0),
            max_ids: Cell::new(0),
            max_bytes: Cell::new(0),
            lookups: Cell::new(0),
            looked_up: Cell::new(0),
        };
        let sql_before: SqlWork = handles.diagnostics().unwrap();
        let store_before = storage.diagnostics();
        let server_before = store.snapshot();
        let rss_before = memory(true);
        let started = Instant::now();
        let found = Timing::disabled("markers", |scope| {
            paths_with_markers(
                &counted,
                FilesystemRootId(root),
                &[format!("/{name}")],
                &given,
                scope,
            )
        })
        .0
        .unwrap();
        let ms = started.elapsed().as_secs_f64() * 1e3;
        let rss_after = memory(false);
        let sql = handles.diagnostics().unwrap().since(&sql_before);
        let store_work = diagnostics_json(&storage.diagnostics(), &store_before);
        let server = store
            .server_delta(server_before)
            .map_or("null".to_owned(), |delta| delta.json(6));
        assert_eq!(
            found.iter().filter(|f| f.2).count(),
            usize::from(name.ends_with("-marked")),
            "{name}"
        );
        known = found
            .iter()
            .map(|&(_, root, marked)| (root, marked))
            .collect();
        let peak = match (rss_before, rss_after) {
            (Some((_, start)), Some((peak, _))) => peak.saturating_sub(start).to_string(),
            _ => "null".to_owned(),
        };
        println!(
            "MARKER_SCAN {{\"backend\":\"{}\",\"case\":\"{case}\",\"mib\":{mib},\"content_calls\":{},\"content_ids\":{},\"content_bytes\":{},\"max_ids\":{},\"max_bytes\":{},\"lookups\":{},\"looked_up\":{},\"sql\":{},\"store\":{store_work},\"ms\":{ms:.1},\"peak_above_start_kib\":{peak},\"server\":{server}}}",
            store.backend.name(),
            counted.calls.get(),
            counted.ids.get(),
            counted.bytes.get(),
            counted.max_ids.get(),
            counted.max_bytes.get(),
            counted.lookups.get(),
            counted.looked_up.get(),
            rt::work_json(&sql),
        );
        drop(save);
        drop(storage);
        handles.close();
    }
}

#[test]
#[ignore = "#272 probe: run by hand"]
fn marker_scan_sqlite() {
    let mut store = Store::sqlite("marker-scan");
    scenarios(&mut store);
}

#[test]
#[ignore = "#272 probe: run by hand"]
fn marker_scan_postgresql() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("marker_scan") else {
        return;
    };
    scenarios(&mut store);
    assert_eq!(store.backend, Backend::Postgresql);
}
