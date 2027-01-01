//! Bounded per-wave object prefetch for `project.export` (#405).
//!
//! Fetches metadata roots, symlink targets, directory roots, and bounded
//! small-file / `FileState` content roots in grouped demands via
//! `Cached::objects_each_wave` and `Cached::lengths_each_wave`. Holds at most
//! [`WAVE_MAX_BYTES`] of canonical bytes and [`WAVE_MAX_OBJECTS`] entries in
//! `objects`; deferred per-object errors live in a separate map bounded by
//! `MEMO` so `clear()` never drops an error or causes a retry.
use layerfs_content::file::mapping::{decode_file_state, FILE_STATE_CANONICAL_BYTES};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::policy::WHOLE_FILE_CANONICAL_OVERHEAD;
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_store_service::filesystem::cache::{Cached, WaveReader, MEMO, ROOT_BYTES};
use layerfs_store_service::lookup;
use std::collections::{HashMap, HashSet};

/// Hard ceiling on canonical bytes held in one export prefetch wave (4 MiB).
pub(super) const WAVE_MAX_BYTES: usize = ROOT_BYTES;
/// Hard ceiling on objects held in one export prefetch wave.
pub(super) const WAVE_MAX_OBJECTS: usize = 2_048;
/// Maximum ids passed to one `objects_each_wave` / `lengths_each_wave` demand.
pub(super) const WAVE_BATCH_IDS: usize = 1_024;
/// Maximum entries preloaded across upcoming sibling directories.
pub(super) const FRONTIER_ENTRIES: usize = 1_024;
/// Maximum directories peeked ahead in one frontier preload wave.
pub(super) const FRONTIER_DIRS: usize = 128;
/// Conservative byte estimate per eager metadata/dir/symlink root when planning.
const EAGER_ENTRY_ESTIMATE: usize = 256;

/// Bounded canonical-object buffer layered over `Cached` for one export wave.
pub(super) struct Wave<'a> {
    cached: &'a Cached<'a>,
    objects: HashMap<ObjectId, Vec<u8>>,
    /// Deferred per-object errors kept across `clear()` up to `MEMO` so a failed
    /// object is never read from the Store a second time.
    failed: HashMap<ObjectId, ContentError>,
    bytes: usize,
    generation: u64,
    threshold: u64,
}

impl<'a> Wave<'a> {
    pub(super) fn new(cached: &'a Cached<'a>, threshold: u64) -> Self {
        Self {
            cached,
            objects: HashMap::new(),
            failed: HashMap::new(),
            bytes: 0,
            generation: 0,
            threshold,
        }
    }

    pub(super) fn reader<'b>(&'b self, fallback: &'b dyn AuthenticatedObjects) -> WaveReader<'b> {
        WaveReader::new(&self.objects, &self.failed, fallback)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    /// Releases buffered `Ok` objects for the next frontier while keeping
    /// deferred per-object errors so failed objects are never retried.
    pub(super) fn clear(&mut self) {
        self.objects.clear();
        self.bytes = 0;
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn has_room(&self) -> bool {
        self.bytes < WAVE_MAX_BYTES
            && self.objects.len() < WAVE_MAX_OBJECTS
            && self.failed.len() < MEMO
    }

    fn contains(&self, id: &ObjectId) -> bool {
        self.objects.contains_key(id) || self.failed.contains_key(id)
    }

    pub(super) fn covers_entries(&self, values: &[InodeValue]) -> bool {
        values.iter().all(|value| {
            value
                .metadata_root
                .root()
                .is_none_or(|meta| self.contains(&meta))
                && self.contains(&value.content_root)
        })
    }

    fn record_error(&mut self, id: ObjectId, error: ContentError) {
        if self.failed.len() < MEMO {
            self.failed.insert(id, error);
        }
    }

    /// Prefetches `ids` in bounded waves, storing per-object results without
    /// exceeding [`WAVE_MAX_BYTES`], [`WAVE_MAX_OBJECTS`], or `MEMO` errors.
    /// Demand-wide errors fail immediately (no retry).
    pub(super) fn fetch(&mut self, ids: &[ObjectId]) -> ContentResult<()> {
        let mut wanted = Vec::new();
        let mut seen = HashSet::new();
        for &id in ids {
            if !self.contains(&id) && seen.insert(id) {
                wanted.push(id);
            }
        }
        for chunk in wanted.chunks(WAVE_BATCH_IDS) {
            if !self.has_room() {
                break;
            }
            let obj_room = WAVE_MAX_OBJECTS.saturating_sub(self.objects.len());
            let err_room = MEMO.saturating_sub(self.failed.len());
            let slice = &chunk[..chunk.len().min(obj_room).min(err_room)];
            if slice.is_empty() {
                break;
            }
            let fetched = self.cached.objects_each_wave(slice)?;
            for (&id, result) in slice.iter().zip(fetched) {
                match result {
                    Ok(body) => {
                        if self.bytes.saturating_add(body.len()) <= WAVE_MAX_BYTES {
                            self.bytes += body.len();
                            self.objects.insert(id, body);
                        }
                    }
                    Err(error) => self.record_error(id, error),
                }
            }
        }
        Ok(())
    }

    /// Prefetches metadata roots, directory roots, symlink targets, and
    /// bounded regular-file roots (whole-files within remaining wave budget and
    /// `FileState` roots of chunked files) for `values`.
    pub(super) fn prefetch_entries(&mut self, values: &[InodeValue]) -> Result<(), SdkRefusal> {
        if !self.has_room() {
            return Ok(());
        }
        let mut eager = Vec::new();
        let mut file_roots = Vec::new();
        let mut seen_eager = HashSet::new();
        let mut seen_files = HashSet::new();
        for value in values {
            if let Some(meta) = value.metadata_root.root() {
                if !self.contains(&meta) && seen_eager.insert(meta) {
                    eager.push(meta);
                }
            }
            match value.kind {
                InodeKind::Directory | InodeKind::Symlink => {
                    if !self.contains(&value.content_root) && seen_eager.insert(value.content_root)
                    {
                        eager.push(value.content_root);
                    }
                }
                InodeKind::RegularFile => {
                    if !self.contains(&value.content_root) && seen_files.insert(value.content_root)
                    {
                        file_roots.push(value.content_root);
                    }
                }
            }
        }
        let mut combined = eager;
        let obj_budget = WAVE_MAX_OBJECTS.saturating_sub(self.objects.len());
        combined.truncate(obj_budget);
        let mut planned = self
            .bytes
            .saturating_add(combined.len().saturating_mul(EAGER_ENTRY_ESTIMATE));
        let mut fetched_files = Vec::new();
        // Skip the extra length round trip when only one regular file is present.
        let file_batches: &[ObjectId] = if file_roots.len() == 1 || combined.len() >= obj_budget {
            &[]
        } else {
            &file_roots
        };
        'outer: for chunk in file_batches.chunks(WAVE_BATCH_IDS) {
            if planned >= WAVE_MAX_BYTES
                || combined.len() >= obj_budget
                || self.failed.len() >= MEMO
            {
                break;
            }
            let err_room = MEMO.saturating_sub(self.failed.len());
            let slice = &chunk[..chunk.len().min(err_room)];
            let lengths = self.cached.lengths_each_wave(slice)?;
            for (&id, len) in slice.iter().zip(lengths) {
                let len = match len {
                    Ok(len) => len,
                    Err(port_err) => {
                        self.record_error(id, port_err.object_demand());
                        continue;
                    }
                };
                let bound = if len <= self.threshold {
                    usize::try_from(len)
                        .unwrap_or(usize::MAX)
                        .saturating_add(WHOLE_FILE_CANONICAL_OVERHEAD)
                        .max(FILE_STATE_CANONICAL_BYTES)
                } else {
                    FILE_STATE_CANONICAL_BYTES
                };
                if bound > WAVE_MAX_BYTES {
                    continue;
                }
                if planned.saturating_add(bound) > WAVE_MAX_BYTES || combined.len() >= obj_budget {
                    break 'outer;
                }
                planned += bound;
                combined.push(id);
                if len > self.threshold {
                    fetched_files.push(id);
                }
            }
        }
        if !combined.is_empty() {
            self.fetch(&combined).map_err(lookup::content)?;
        }
        // Batch root mapping pages for all chunked files discovered in this wave
        // so opening their range reads avoids one round trip per large file.
        if !fetched_files.is_empty() && self.has_room() {
            let mut mapping_roots = Vec::with_capacity(fetched_files.len());
            for id in fetched_files {
                if let Some(body) = self.objects.get(&id) {
                    if let Ok(state) = decode_file_state(body) {
                        if !self.contains(&state.mapping_root) {
                            mapping_roots.push(state.mapping_root);
                        }
                    }
                }
            }
            if !mapping_roots.is_empty() {
                self.fetch(&mapping_roots).map_err(lookup::content)?;
            }
        }
        Ok(())
    }

    /// Reads `id` from the wave buffer or deferred errors, else falls through to `fallback`.
    pub(super) fn read_one(
        &self,
        fallback: &dyn AuthenticatedObjects,
        id: ObjectId,
    ) -> ContentResult<Vec<u8>> {
        if let Some(error) = self.failed.get(&id) {
            return Err(error.clone());
        }
        if let Some(body) = self.objects.get(&id) {
            return Ok(body.clone());
        }
        fallback.read_canonical(id)
    }
}
