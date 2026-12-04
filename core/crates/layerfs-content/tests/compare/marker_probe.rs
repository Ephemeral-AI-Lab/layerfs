//! #272 P0 probe: the oversized pending-conflict scan (`paths_with_markers`)
//! over in-memory files of several shapes, counting the Content demands it
//! makes. Ignored: run by hand, one cold sample per case,
//!
//! ```text
//! cargo test -p layerfs-content --test compare marker_probe -- --ignored --nocapture
//! ```
//!
//! `MARKER_PROBE_MIB` (default `16`), `MARKER_PROBE_SHAPES` (default every
//! shape) and `MARKER_PROBE_PROVIDERS` (`plain`, a provider with no lengths,
//! and `sized`, one that answers them; default both) select the cases. Each case prints one `MARKER_PROBE` JSON line:
//! provider calls, ids, canonical bytes, the largest call, wall time and, on
//! Linux, the scan's resident peak above the resident size it started at.
//!
//! Shapes, each a text file with no NUL, marked (a complete block in its first
//! line) or resolved:
//! - `fragmented`: distinct 2 KiB chunks, one extent each (#246's fixture);
//! - `sliced`: 2 KiB extents, each a slice of its own distinct 8 KiB chunk, so
//!   a read fetches four times the bytes it emits;
//! - `full`: distinct 32 KiB chunks, one extent each;
//! - `normal`: the same kind of text constructed by content-defined chunking.
use crate::support::{
    disabled_scope,
    filesystem::TreeStore,
    topology::{update_resident, Rowset, Shape, ROOT},
};
use layerfs_content::file::mapping::{
    emit_file_state, encode_chunk_object, ExtentBuilder, ExtentSlice,
};
use layerfs_content::filesystem::{FilesystemResources, FilesystemRootId};
use layerfs_content::merge::paths_with_markers;
use layerfs_content::{
    construct_bytes, AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult,
    FinalizedObject, ObjectId, ObjectRole,
};
use std::cell::Cell;
use std::time::Instant;

const BLOCK: &[u8] = b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n";

/// Distinct text of `len` bytes for piece `index`; piece 0 of a marked file
/// opens with a complete block.
fn piece(index: usize, len: usize, marked: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 64);
    if index == 0 && marked {
        out.extend_from_slice(BLOCK);
    }
    out.extend_from_slice(format!("piece {index:09}\n").as_bytes());
    let mut line = 0_usize;
    while out.len() < len {
        out.extend_from_slice(format!("{index:09}.{line:04} the quick brown fox\n").as_bytes());
        line += 1;
    }
    out.truncate(len);
    out.pop();
    out.push(b'\n');
    out
}

/// Builds one file of `bytes` logical bytes in `shape` into `store`.
fn build(store: &mut TreeStore, shape: &str, bytes: usize, marked: bool) -> ObjectId {
    let policy = ConstructionPolicy::frozen_default();
    if shape == "normal" {
        let text: Vec<u8> = (0..bytes / 32_768)
            .flat_map(|index| piece(index, 32_768, marked))
            .collect();
        return disabled_scope(|scope| {
            construct_bytes(
                policy,
                &policy.capacities(),
                &text,
                store,
                scope.child("file"),
            )
        })
        .unwrap()
        .root;
    }
    let mut builder = ExtentBuilder::new(&policy.capacities());
    match shape {
        "fragmented" | "full" => {
            let size = if shape == "full" { 32_768 } else { 2_048 };
            for index in 0..bytes / size {
                builder
                    .push_chunk(&piece(index, size, marked), None, store)
                    .unwrap();
            }
        }
        "sliced" => {
            for index in 0..bytes / 2_048 {
                let mut raw = piece(index, 8_192, marked);
                let at = 2_048 * (index % 4);
                if at > 0 {
                    // The emitted slice is text and starts the piece's lines.
                    raw[at..at + 2_048].copy_from_slice(&piece(index, 2_048, false));
                }
                let object =
                    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(&raw).unwrap())
                        .unwrap();
                let id = object.id();
                layerfs_content::FinalizedConsumer::accept(store, object).unwrap();
                builder
                    .push_extent(ExtentSlice::new(id, at as u32, 2_048).unwrap(), store)
                    .unwrap();
            }
        }
        other => panic!("unknown shape {other}"),
    }
    let mapping = builder.finish(store).unwrap().root.unwrap();
    emit_file_state(store, mapping).unwrap()
}

/// A root holding `/f` with `content`.
fn tree_with(store_of: impl FnOnce(&mut TreeStore) -> ObjectId) -> (TreeStore, FilesystemRootId) {
    let mut shape = Shape::new();
    let serial = shape.file(ROOT, "f");
    let mut tree = shape.build();
    let content = store_of(&mut tree.store);
    let mut inode = tree.stored(serial);
    inode.content_root = content;
    let rows = Rowset::new().value(serial, inode);
    let (saved, emitted) = update_resident(&tree, &rows, FilesystemResources::default());
    tree.store.absorb(&emitted);
    (tree.store, saved.unwrap().root)
}

/// Counts every provider call the scan makes. A `sized` one also answers
/// canonical lengths, from the bytes it holds (a Store's catalogue lookup
/// modelled at no cost), and counts each lookup.
struct Counted<'a> {
    inner: &'a TreeStore,
    sized: bool,
    calls: Cell<u64>,
    ids: Cell<u64>,
    bytes: Cell<u64>,
    max_ids: Cell<u64>,
    max_bytes: Cell<u64>,
    lookups: Cell<u64>,
}
impl Counted<'_> {
    fn count(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let values = self.inner.read_canonical_batch(ids)?;
        let bytes: u64 = values.iter().map(|value| value.len() as u64).sum();
        self.calls.set(self.calls.get() + 1);
        self.ids.set(self.ids.get() + ids.len() as u64);
        self.bytes.set(self.bytes.get() + bytes);
        self.max_ids.set(self.max_ids.get().max(ids.len() as u64));
        self.max_bytes.set(self.max_bytes.get().max(bytes));
        Ok(values)
    }
}
impl AuthenticatedObjects for Counted<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.count(ids)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        if !self.sized {
            return Ok(None);
        }
        self.lookups.set(self.lookups.get() + 1);
        // Lengths without bodies, as a Store answers them.
        ids.iter()
            .map(|id| {
                self.inner
                    .canonical(*id)
                    .map(<[u8]>::len)
                    .ok_or(ContentError::MissingObject)
            })
            .collect::<ContentResult<Vec<usize>>>()
            .map(Some)
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let values = self.count(ids)?;
        assert!(values.iter().map(Vec::len).sum::<usize>() <= bytes);
        Ok(values)
    }
}

/// `VmHWM` and `VmRSS` in KiB (Linux); the peak is reset first by `reset`.
fn memory(reset: bool) -> Option<(u64, u64)> {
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

#[test]
#[ignore = "#272 probe: run by hand"]
fn marker_probe() {
    let mib: usize = std::env::var("MARKER_PROBE_MIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(16);
    let shapes = std::env::var("MARKER_PROBE_SHAPES")
        .unwrap_or_else(|_| "fragmented,sliced,full,normal".to_owned());
    let providers =
        std::env::var("MARKER_PROBE_PROVIDERS").unwrap_or_else(|_| "plain,sized".to_owned());
    for shape in shapes.split(',') {
        for (sized, marked) in providers
            .split(',')
            .flat_map(|provider| [(provider == "sized", true), (provider == "sized", false)])
        {
            let (store, root) = tree_with(|store| build(store, shape, mib << 20, marked));
            let counted = Counted {
                inner: &store,
                sized,
                calls: Cell::new(0),
                ids: Cell::new(0),
                bytes: Cell::new(0),
                max_ids: Cell::new(0),
                max_bytes: Cell::new(0),
                lookups: Cell::new(0),
            };
            let before = memory(true);
            let started = Instant::now();
            let found = disabled_scope(|scope| {
                paths_with_markers(&counted, root, &["/f".to_owned()], &[], scope)
            })
            .unwrap();
            let ms = started.elapsed().as_secs_f64() * 1e3;
            let after = memory(false);
            let found = found.iter().filter(|f| f.2).count();
            assert_eq!(found, usize::from(marked), "{shape}");
            let peak = match (before, after) {
                (Some((_, start)), Some((peak, _))) => (peak.saturating_sub(start)).to_string(),
                _ => "null".to_owned(),
            };
            println!(
                "MARKER_PROBE {{\"shape\":\"{shape}\",\"sized\":{sized},\"lookups\":{},\"mib\":{mib},\"marked\":{marked},\"calls\":{},\"ids\":{},\"bytes\":{},\"max_ids\":{},\"max_bytes\":{},\"ms\":{ms:.1},\"peak_above_start_kib\":{peak}}}",
                counted.lookups.get(),
                counted.calls.get(),
                counted.ids.get(),
                counted.bytes.get(),
                counted.max_ids.get(),
                counted.max_bytes.get(),
            );
        }
    }
}
