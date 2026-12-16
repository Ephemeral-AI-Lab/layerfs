//! In-memory blank APFSX template layout and synthesized virtual/local image
//! backing types shared by `synth.rs` and `lazy_http.rs`.
use super::{
    manifest::Manifest,
    oracle::LazyDirOracleSpec,
    synth_blank::{build_blank_apfsx, XID_INIT},
    synth_btree::BLK_SIZE,
};
use crate::store::{AuxStoreReader, BoundWorkspace, StorePorts};
use layerfs_content::{
    file::{
        mapping::{PageCache, RangeCursor},
        FileView,
    },
    AuthenticatedObjects, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::BaseView;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    os::unix::fs::FileExt,
    path::Path,
    time::Duration,
};

pub(super) const BLOCKS_PER_CHUNK: u64 = 32_768;
pub(super) const DATA_START_CHUNK: u64 = 16;
/// Maximum total payload bytes written into a local `synth.raw` during cold mount;
/// larger trees use zero-materialization lazy HTTP + `.shadow`.
pub(crate) const LOCAL_SYNTH_MAX_BYTES: u64 = 160 * 1024 * 1024;
/// XID separation between synthesized B-tree nodes and the latest checkpoint so
/// kernel APFS skips walking the full tree on mount.
const CKPT_XID_GAP: u64 = 16;

/// Opens a reusable pool of independent read-only Store connections once per
/// cold synthesis so BFS directory waves and parallel extent writes share warm
/// SQLite connections, memory mappings, and pack caches.
pub(crate) fn open_aux_pool(workspace: &BoundWorkspace, max_readers: usize) -> Vec<AuxStoreReader> {
    let mut pool = Vec::with_capacity(max_readers);
    for _ in 0..max_readers {
        match workspace.open_aux_reader() {
            Ok(Some(r)) => pool.push(r),
            _ => break,
        }
    }
    pool
}

/// Blank 4 KiB APFSX container blocks and layout parameters built directly in RAM.
pub(crate) struct ApfsTemplate {
    pub(crate) total_bytes: u64,
    pub(crate) blocks: BTreeMap<u64, [u8; BLK_SIZE]>,
    pub(super) xid: u64,
    pub(super) nx_next_oid_start: u64,
    pub(super) nxsb_cp_paddr: u64,
    pub(super) sm_paddr: u64,
    pub(super) sm_free_count: u64,
    pub(super) sm_ip_base: u64,
    pub(super) sm_ip_block_count: u64,
    pub(super) sm_ip_bm_paddr: u64,
    pub(super) next_ip_off: u64,
    pub(super) chunks_per_cib: u64,
    pub(super) total_chunks: u64,
    pub(super) cib_addrs: Vec<u64>,
    pub(super) meta_chunk: u64,
    pub(super) meta_bm_paddr: u64,
    pub(super) meta_alloc_start: u64,
    pub(super) meta_kept_used: u64,
    pub(super) freed_meta_paddrs: Vec<u64>,
    pub(super) vom_hdr_paddr: u64,
    pub(super) apsb_paddr: u64,
    pub(super) snap_paddr: u64,
}

impl ApfsTemplate {
    /// Builds a fresh 4 KiB blank APFSX layout of `total_bytes` directly in RAM
    /// (with checkpoint XID leading by `CKPT_XID_GAP`), avoiding any disk
    /// template parsing round-trip.
    pub(crate) fn from_capacity(total_bytes: u64) -> Result<Self, String> {
        let blank = build_blank_apfsx(BLK_SIZE, total_bytes, XID_INIT + CKPT_XID_GAP)?;
        let blocks = blank
            .blocks
            .into_iter()
            .map(|(paddr, v)| {
                let arr: [u8; BLK_SIZE] = v
                    .try_into()
                    .map_err(|_| "blank apfs block size mismatch".to_owned())?;
                Ok((paddr, arr))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        Ok(Self {
            total_bytes: blank.total_bytes,
            blocks,
            xid: blank.xid,
            nx_next_oid_start: blank.nx_next_oid_start,
            nxsb_cp_paddr: blank.nxsb_cp_paddr,
            sm_paddr: blank.sm_paddr,
            sm_free_count: blank.sm_free_count,
            sm_ip_base: blank.sm_ip_base,
            sm_ip_block_count: blank.sm_ip_block_count,
            sm_ip_bm_paddr: blank.sm_ip_bm_paddr,
            next_ip_off: blank.next_ip_off,
            chunks_per_cib: blank.chunks_per_cib,
            total_chunks: blank.total_chunks,
            cib_addrs: blank.cib_addrs,
            meta_chunk: blank.meta_chunk,
            meta_bm_paddr: blank.meta_bm_paddr,
            meta_alloc_start: blank.meta_alloc_start,
            meta_kept_used: blank.meta_kept_used,
            freed_meta_paddrs: blank.freed_meta_paddrs,
            vom_hdr_paddr: blank.vom_hdr_paddr,
            apsb_paddr: blank.apsb_paddr,
            snap_paddr: blank.snap_paddr,
        })
    }
}

#[derive(Clone)]
pub(crate) enum LazyFileSource {
    StoreRoot(ObjectId),
}

#[derive(Clone)]
pub(crate) struct LazyExtent {
    pub(crate) start_block: u64,
    pub(crate) num_blocks: u64,
    pub(crate) file_offset: u64,
    pub(crate) file_size: u64,
    pub(crate) source: LazyFileSource,
}

pub(crate) struct LazyImageBacking {
    pub(crate) total_bytes: u64,
    pub(crate) meta_blocks: Vec<(u64, [u8; BLK_SIZE])>,
    pub(crate) extents: Vec<LazyExtent>,
}

pub(crate) struct SynthesizedImage {
    pub(crate) manifest: Manifest,
    pub(crate) total_data_bytes: u64,
    pub(crate) backing: LazyImageBacking,
    pub(crate) lazy_oracle: Option<LazyDirOracleSpec>,
}

impl SynthesizedImage {
    pub(crate) fn prefers_local_raw(&self) -> bool {
        self.total_data_bytes <= LOCAL_SYNTH_MAX_BYTES
    }

    /// Creates a fresh sparse `dst_raw` and writes every synthesized metadata
    /// block plus all file data extents across `aux_pool`.
    pub(crate) fn write_local_raw(
        &self,
        dst_raw: &Path,
        aux_pool: &[AuxStoreReader],
        objects: &dyn AuthenticatedObjects,
    ) -> Result<(), String> {
        let blk0 = self
            .backing
            .meta_blocks
            .first()
            .filter(|&&(blk, _)| blk == 0)
            .map(|(_, data)| *data)
            .ok_or_else(|| "synthesized image missing NXSB block 0".to_owned())?;
        if let Some(parent) = dst_raw.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(dst_raw);
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(dst_raw)
            .map_err(|e| format!("create synth raw: {e}"))?;
        file.set_len(self.backing.total_bytes)
            .map_err(|e| format!("size synth raw: {e}"))?;

        let mut run_start: Option<u64> = None;
        let mut run_buf = Vec::with_capacity(256 * 1024);
        let flush_run = |start: Option<u64>, buf: &mut Vec<u8>| -> Result<(), String> {
            if let Some(s) = start.filter(|_| !buf.is_empty()) {
                file.write_all_at(buf, s * (BLK_SIZE as u64))
                    .map_err(|e| format!("write synth meta at blk {s}: {e}"))?;
                buf.clear();
            }
            Ok(())
        };
        let mut prev_blk = 0u64;
        for &(blk, ref data) in &self.backing.meta_blocks {
            if blk == 0 {
                continue;
            }
            if run_start.is_some() && blk == prev_blk + 1 && run_buf.len() < 1024 * 1024 {
                run_buf.extend_from_slice(data);
            } else {
                flush_run(run_start, &mut run_buf)?;
                run_start = Some(blk);
                run_buf.extend_from_slice(data);
            }
            prev_blk = blk;
        }
        flush_run(run_start, &mut run_buf)?;
        file.write_all_at(&blk0, 0)
            .map_err(|e| format!("write synth blk0: {e}"))?;
        self.write_data_extents(&file, aux_pool, objects)
    }

    fn write_data_extents(
        &self,
        file: &File,
        aux_pool: &[AuxStoreReader],
        objects: &dyn AuthenticatedObjects,
    ) -> Result<(), String> {
        let extents = &self.backing.extents;
        if extents.is_empty() {
            return Ok(());
        }
        let workers = if extents.len() >= 16 || self.total_data_bytes >= 512 * 1024 {
            aux_pool.len().min(extents.len())
        } else {
            1
        };
        if workers <= 1 {
            let reader: &dyn AuthenticatedObjects = aux_pool.first().map_or(objects, |a| a);
            return write_extent_slice(file, extents, reader);
        }
        let chunk_sz = extents.len().div_ceil(workers);
        std::thread::scope(|scope| -> Result<(), String> {
            let mut handles = Vec::with_capacity(workers);
            for (idx, slice) in extents.chunks(chunk_sz).enumerate() {
                let reader = &aux_pool[idx];
                handles.push(
                    std::thread::Builder::new()
                        .name(format!("layerfs-synth-write-{idx}"))
                        .spawn_scoped(scope, move || write_extent_slice(file, slice, reader))
                        .map_err(|err| format!("spawn synth writer: {err}"))?,
                );
            }
            let mut first_err = None;
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                    Err(_) if first_err.is_none() => {
                        first_err = Some("synth writer thread panicked".to_owned())
                    }
                    _ => {}
                }
            }
            first_err.map_or(Ok(()), Err)
        })
    }
}

fn write_extent_slice(
    file: &File,
    extents: &[LazyExtent],
    objects: &dyn AuthenticatedObjects,
) -> Result<(), String> {
    const ROOT_WAVE_MAX: usize = 512;
    const ROOT_WAVE_BYTES: u64 = 8 * 1024 * 1024;
    const WRITE_BUF_MAX: usize = 4 * 1024 * 1024;

    let mut data_start: Option<u64> = None;
    let mut data_buf = Vec::with_capacity(1024 * 1024);
    let mut cur_end_blk = 0u64;
    let mut pages = PageCache::new();
    let flush = |start: Option<u64>, buf: &mut Vec<u8>| -> Result<(), String> {
        if let Some(s) = start.filter(|_| !buf.is_empty()) {
            file.write_all_at(buf, s * (BLK_SIZE as u64))
                .map_err(|e| format!("write synth data at blk {s}: {e}"))?;
            buf.clear();
        }
        Ok(())
    };

    let mut pos = 0usize;
    while pos < extents.len() {
        let mut wave_ids = Vec::new();
        let mut wave_seen: HashMap<ObjectId, usize> = HashMap::new();
        let (mut wave_bytes, mut end) = (0u64, pos);
        while end < extents.len() && wave_ids.len() < ROOT_WAVE_MAX {
            let ext = &extents[end];
            let LazyFileSource::StoreRoot(root) = ext.source;
            if let std::collections::hash_map::Entry::Vacant(e) = wave_seen.entry(root) {
                let est = ext.file_size.min(256 * 1024);
                if !wave_ids.is_empty() && wave_bytes.saturating_add(est) > ROOT_WAVE_BYTES {
                    break;
                }
                e.insert(wave_ids.len());
                wave_ids.push(root);
                wave_bytes = wave_bytes.saturating_add(est);
            }
            end += 1;
        }
        let raws = objects
            .read_canonical_batch(&wave_ids)
            .map_err(|err| format!("read synth file roots: {err}"))?;
        let views: Vec<FileView> = wave_ids
            .into_iter()
            .zip(raws)
            .map(|(root, canonical)| {
                FileView::from_canonical(root, canonical)
                    .map_err(|err| format!("classify synth file root: {err}"))
            })
            .collect::<Result<_, _>>()?;

        for ext in &extents[pos..end] {
            let ext_bytes = (ext.num_blocks as usize) * BLK_SIZE;
            if data_start.is_some()
                && (ext.start_block != cur_end_blk || data_buf.len() + ext_bytes > WRITE_BUF_MAX)
            {
                flush(data_start, &mut data_buf)?;
                data_start = None;
            }
            data_start.get_or_insert(ext.start_block);
            let valid_len = ext
                .file_size
                .saturating_sub(ext.file_offset)
                .min(ext_bytes as u64) as usize;
            let before = data_buf.len();
            let LazyFileSource::StoreRoot(root) = ext.source;
            let view = &views[wave_seen[&root]];
            if let Ok(Some(whole)) = view.whole_file_bytes() {
                let s = usize::try_from(ext.file_offset)
                    .unwrap_or(whole.len())
                    .min(whole.len());
                let e = s.saturating_add(valid_len).min(whole.len());
                data_buf.extend_from_slice(&whole[s..e]);
            } else if let Ok(Some(state)) = view.file_state() {
                let range = ext.file_offset..ext.file_offset + valid_len as u64;
                Timing::disabled("apfs.synth.read", |scope| {
                    let mut cursor = RangeCursor::new(objects, state, &mut pages, scope)?;
                    cursor.read_ahead_to(ext.file_size);
                    cursor.read_segment(range, &mut data_buf, &mut pages)?;
                    Ok::<(), layerfs_content::ContentError>(())
                })
                .0
                .map_err(|err| format!("read synth chunked range: {err}"))?;
            } else {
                let range = ext.file_offset..ext.file_offset + valid_len as u64;
                Timing::disabled("apfs.synth.read", |scope| {
                    view.read_range(objects, range, &mut data_buf, scope)
                })
                .0
                .map_err(|err| format!("read synth file range: {err}"))?;
            }
            if data_buf.len() - before < ext_bytes {
                data_buf.resize(before + ext_bytes, 0);
            }
            cur_end_blk = ext.start_block + ext.num_blocks;
        }
        pos = end;
    }
    flush(data_start, &mut data_buf)
}

/// Synthesizes `base` and writes the resulting pre-mount APFSX image to
/// `dst_raw` without attaching or mounting it.
pub fn synthesize_to_raw(
    apfs_cache: &Path,
    apfs_work: &Path,
    dst_raw: &Path,
    base: &BaseView,
    ports: &StorePorts,
) -> Result<bool, String> {
    let cache = super::image::ApfsCache::new(
        apfs_cache.to_path_buf(),
        apfs_work.to_path_buf(),
        Duration::from_secs(30),
    );
    let template = cache.load_64g_template()?;
    match super::synth::synthesize_root(&template, base, &[], ports, LOCAL_SYNTH_MAX_BYTES)? {
        super::synth::SynthOutcome::Synthesized(img) => {
            img.write_local_raw(dst_raw, &[], ports)?;
            Ok(true)
        }
        super::synth::SynthOutcome::NeedsLargerTemplate
        | super::synth::SynthOutcome::Unsupported(_) => Ok(false),
    }
}
