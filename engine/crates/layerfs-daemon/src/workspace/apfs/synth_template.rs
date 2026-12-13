//! Parsed blank APFSX template (`template.raw`) and synthesized virtual/local
//! image backing types shared by `synth.rs` and `lazy_http.rs`.
use super::{
    manifest::Manifest,
    oracle::LazyDirOracleSpec,
    synth_btree::{seal_block, BLK_SIZE},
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
/// XID separation between synthesized B-tree nodes (`template.xid`) and the
/// latest checkpoint so kernel APFS skips walking the full tree on mount.
const CKPT_XID_GAP: u64 = 16;

/// Opens a reusable slice of independent read-only Store connections once per
/// cold synthesis so BFS directory waves and parallel extent writes share
/// warm SQLite connections, memory mappings, and pack caches.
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

/// Parsed non-zero blocks and layout parameters of Apple's blank 64 GiB `template.raw`.
#[derive(Clone)]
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
    /// Reads only the sparse non-zero 4 KiB blocks of `template_raw` via
    /// `SEEK_DATA`/`SEEK_HOLE` and validates APFS container/volume headers.
    pub(crate) fn load(template_raw: &Path) -> Result<Self, String> {
        let file = File::open(template_raw).map_err(|e| format!("open template: {e}"))?;
        let total_bytes = file
            .metadata()
            .map_err(|e| format!("stat template: {e}"))?
            .len();
        if total_bytes == 0 || total_bytes % (BLK_SIZE as u64) != 0 {
            return Err("template size not block-aligned".to_owned());
        }
        let extents = layerfs_os::process::sparse_data_extents(&file)
            .map_err(|e| format!("template sparse extents: {e}"))?;

        let mut blocks: BTreeMap<u64, [u8; BLK_SIZE]> = BTreeMap::new();
        let mut buf = [0u8; BLK_SIZE];
        for (off, len) in extents {
            let start_blk = off / (BLK_SIZE as u64);
            let end_blk = (off + len).div_ceil(BLK_SIZE as u64);
            for blk_idx in start_blk..end_blk {
                file.read_exact_at(&mut buf, blk_idx * (BLK_SIZE as u64))
                    .map_err(|e| format!("read template blk {blk_idx}: {e}"))?;
                if buf.iter().any(|&b| b != 0) {
                    blocks.insert(blk_idx, buf);
                }
            }
        }

        let b0 = blocks.get(&0).ok_or("template missing NXSB block 0")?;
        if &b0[32..36] != b"NXSB" {
            return Err("template block 0 is not NXSB".to_owned());
        }
        if r_u32(b0, 36) != BLK_SIZE as u32 {
            return Err("template block size != 4096".to_owned());
        }
        let bcount = r_u64(b0, 40);
        if bcount != total_bytes / (BLK_SIZE as u64) {
            return Err("template block count mismatch".to_owned());
        }
        let xid = r_u64(b0, 16);
        let nx_next_oid_start = r_u64(b0, 88);
        let raw_desc_blocks = r_u32(b0, 104);
        let nx_xp_desc_blocks = u64::from(raw_desc_blocks & 0x7fff_ffff);
        if raw_desc_blocks & 0x8000_0000 != 0 || nx_xp_desc_blocks == 0 {
            return Err("template checkpoint descriptor area not contiguous".to_owned());
        }
        let nx_xp_desc_base = r_u64(b0, 112);
        let nx_xp_desc_index = u64::from(r_u32(b0, 136));
        let nx_xp_desc_len = u64::from(r_u32(b0, 140));
        if nx_xp_desc_len < 2 || nx_xp_desc_len > nx_xp_desc_blocks {
            return Err("template checkpoint descriptor len invalid".to_owned());
        }
        let nx_sm_oid = r_u64(b0, 152);
        let nx_omap_paddr = r_u64(b0, 160);
        let nx_fs_oid = r_u64(b0, 184);
        let nxsb_cp_paddr =
            nx_xp_desc_base + (nx_xp_desc_index + nx_xp_desc_len - 1) % nx_xp_desc_blocks;
        if !blocks.contains_key(&nxsb_cp_paddr) {
            return Err("template missing checkpoint NXSB copy".to_owned());
        }

        let cpm = blocks
            .get(&(nx_xp_desc_base + nx_xp_desc_index % nx_xp_desc_blocks))
            .ok_or("template missing CPM")?;
        let cpm_cnt = r_u32(cpm, 36) as usize;
        let mut sm_paddr = None;
        for i in 0..cpm_cnt {
            let off = 40 + i * 40;
            if off + 40 > BLK_SIZE {
                break;
            }
            if r_u64(cpm, off + 24) == nx_sm_oid {
                sm_paddr = Some(r_u64(cpm, off + 32));
                break;
            }
        }
        let sm_paddr = sm_paddr.ok_or("template CPM missing SPACEMAN")?;
        let sm = blocks.get(&sm_paddr).ok_or("template missing SPACEMAN")?;
        if u64::from(r_u32(sm, 36)) != BLOCKS_PER_CHUNK {
            return Err("template blocks_per_chunk != 32768".to_owned());
        }
        let chunks_per_cib = u64::from(r_u32(sm, 40));
        let total_chunks = r_u64(sm, 56);
        let cib_count = r_u32(sm, 64) as usize;
        let sm_free_count = r_u64(sm, 72);
        let sm_addr_off = r_u64(sm, 80) as usize;
        let sm_ip_block_count = r_u64(sm, 152);
        let sm_ip_bm_base = r_u64(sm, 168);
        let sm_ip_base = r_u64(sm, 176);
        let boff = r_u32(sm, 328) as usize;
        if boff + 2 > BLK_SIZE || sm_addr_off + cib_count * 8 > BLK_SIZE {
            return Err("template SPACEMAN offsets out of range".to_owned());
        }
        let ip_bm_idx = u64::from(r_u16(sm, boff));
        let sm_ip_bm_paddr = sm_ip_bm_base + ip_bm_idx;
        let ip_bm = blocks
            .get(&sm_ip_bm_paddr)
            .ok_or("template missing active IP bitmap")?;
        let mut next_ip_off = 0u64;
        for bit in 0..sm_ip_block_count.min((BLK_SIZE * 8) as u64) {
            if ip_bm[(bit / 8) as usize] & (1 << (bit % 8)) != 0 {
                next_ip_off = bit + 1;
            }
        }
        let mut cib_addrs = Vec::with_capacity(cib_count);
        for i in 0..cib_count {
            let addr = r_u64(sm, sm_addr_off + i * 8);
            if !blocks.contains_key(&addr) {
                return Err(format!("template missing CIB {i} at {addr}"));
            }
            cib_addrs.push(addr);
        }

        let c_omap_hdr = blocks
            .get(&nx_omap_paddr)
            .ok_or("template missing container OMAP")?;
        let c_omap_root = blocks
            .get(&r_u64(c_omap_hdr, 48))
            .ok_or("template missing container OMAP root")?;
        let apsb_paddr = omap_lookup_leaf(c_omap_root, nx_fs_oid)
            .ok_or("template container OMAP missing APSB")?;
        let apsb = blocks.get(&apsb_paddr).ok_or("template missing APSB")?;
        if &apsb[32..36] != b"APSB" {
            return Err("template APSB magic mismatch".to_owned());
        }
        let vom_hdr_paddr = r_u64(apsb, 128);
        let old_root_void = r_u64(apsb, 136);
        let old_extref_paddr = r_u64(apsb, 144);
        let snap_paddr = r_u64(apsb, 152);

        let vom_hdr = blocks
            .get(&vom_hdr_paddr)
            .ok_or("template missing Vol OMAP header")?;
        let old_vom_root_paddr = r_u64(vom_hdr, 48);
        let old_vom_root = blocks
            .get(&old_vom_root_paddr)
            .ok_or("template missing Vol OMAP root")?;
        let old_fsroot_paddr = omap_lookup_leaf(old_vom_root, old_root_void)
            .ok_or("template Vol OMAP missing old FSROOT")?;

        let meta_chunk = apsb_paddr / BLOCKS_PER_CHUNK;
        if meta_chunk >= chunks_per_cib || meta_chunk >= DATA_START_CHUNK {
            return Err("template meta chunk out of expected range".to_owned());
        }
        let cib0 = blocks.get(&cib_addrs[0]).ok_or("template missing CIB0")?;
        let chunk_entry_off = 40 + (meta_chunk as usize) * 32;
        let meta_bm_paddr = r_u64(cib0, chunk_entry_off + 24);
        let meta_bm = blocks
            .get(&meta_bm_paddr)
            .ok_or("template missing meta chunk bitmap")?;
        let meta_base = meta_chunk * BLOCKS_PER_CHUNK;
        let freed_meta_paddrs = vec![old_vom_root_paddr, old_fsroot_paddr, old_extref_paddr];
        for &p in &freed_meta_paddrs {
            if p < meta_base || p >= meta_base + BLOCKS_PER_CHUNK {
                return Err("template old volume tree outside meta chunk".to_owned());
            }
        }
        let mut highest_bit = 0u64;
        let mut total_set = 0u64;
        for bit in 0..BLOCKS_PER_CHUNK {
            if meta_bm[(bit / 8) as usize] & (1 << (bit % 8)) != 0 {
                highest_bit = bit;
                total_set += 1;
            }
        }
        let meta_alloc_start = meta_base + highest_bit + 1;
        let meta_kept_used = total_set.saturating_sub(freed_meta_paddrs.len() as u64);

        bump_checkpoint_xid(
            &mut blocks,
            xid,
            xid + CKPT_XID_GAP,
            nx_xp_desc_base,
            nx_xp_desc_blocks,
            nx_xp_desc_index,
            nx_xp_desc_len,
        )?;

        Ok(Self {
            total_bytes,
            blocks,
            xid,
            nx_next_oid_start,
            nxsb_cp_paddr,
            sm_paddr,
            sm_free_count,
            sm_ip_base,
            sm_ip_block_count,
            sm_ip_bm_paddr,
            next_ip_off,
            chunks_per_cib,
            total_chunks,
            cib_addrs,
            meta_chunk,
            meta_bm_paddr,
            meta_alloc_start,
            meta_kept_used,
            freed_meta_paddrs,
            vom_hdr_paddr,
            apsb_paddr,
            snap_paddr,
        })
    }
}

/// Source of bytes for one contiguous APFS file extent in a virtual image.
#[derive(Clone)]
pub(crate) enum LazyFileSource {
    /// File served on demand from the LayerFS Store by its content root `ObjectId`.
    StoreRoot(ObjectId),
}

/// One contiguous range of 4 KiB blocks belonging to a file in the synthetic image.
#[derive(Clone)]
pub(crate) struct LazyExtent {
    pub(crate) start_block: u64,
    pub(crate) num_blocks: u64,
    pub(crate) file_offset: u64,
    pub(crate) file_size: u64,
    pub(crate) source: LazyFileSource,
}

/// Complete virtual 64 GiB raw APFSX disk image backing for `LazyHttpServer`.
pub(crate) struct LazyImageBacking {
    pub(crate) total_bytes: u64,
    /// Sorted ascending by physical block number `paddr`, unique.
    pub(crate) meta_blocks: Vec<(u64, [u8; BLK_SIZE])>,
    /// Sorted by `start_block`, non-overlapping.
    pub(crate) extents: Vec<LazyExtent>,
}

/// A synthesized APFSX image plus its exact on-disk `Manifest`.
pub(crate) struct SynthesizedImage {
    pub(crate) manifest: Manifest,
    pub(crate) total_data_bytes: u64,
    pub(crate) backing: LazyImageBacking,
    pub(crate) lazy_oracle: Option<LazyDirOracleSpec>,
}

impl SynthesizedImage {
    /// True when writing a contiguous local `.raw` file is cheap and avoids any
    /// HTTP hop (small/medium repos up to `LOCAL_SYNTH_MAX_BYTES`).
    pub(crate) fn prefers_local_raw(&self) -> bool {
        self.total_data_bytes <= LOCAL_SYNTH_MAX_BYTES
    }

    fn write_meta_except_block0(&self, dst_raw: &Path) -> Result<(File, [u8; BLK_SIZE]), String> {
        let blk0 = self
            .backing
            .meta_blocks
            .first()
            .filter(|&&(blk, _)| blk == 0)
            .map(|(_, data)| *data)
            .ok_or_else(|| "synthesized image missing NXSB block 0".to_owned())?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dst_raw)
            .map_err(|e| format!("open synth raw: {e}"))?;

        let mut run_start: Option<u64> = None;
        let mut run_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let flush_run = |start: Option<u64>, buf: &mut Vec<u8>| -> Result<(), String> {
            if let Some(s) = start {
                if !buf.is_empty() {
                    file.write_all_at(buf, s * (BLK_SIZE as u64))
                        .map_err(|e| format!("write synth meta at blk {s}: {e}"))?;
                    buf.clear();
                }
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
        Ok((file, blk0))
    }

    /// Writes all file data extents (`>= DATA_START_CHUNK`, disjoint from metadata)
    /// into `file`, parallelizing across pre-opened `aux_pool` Store readers.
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
        let want_workers = if extents.len() >= 16 || self.total_data_bytes >= 512 * 1024 {
            aux_pool.len().min(extents.len())
        } else {
            1
        };
        if want_workers <= 1 {
            let reader: &dyn AuthenticatedObjects = match aux_pool.first() {
                Some(aux) => aux,
                None => objects,
            };
            return write_extent_slice(file, extents, reader);
        }

        let total_blocks: u64 = extents.iter().map(|e| e.num_blocks).sum();
        let target_per_worker = total_blocks.div_ceil(want_workers as u64).max(1);
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(want_workers);
        let mut start_idx = 0usize;
        for w in 0..want_workers {
            if start_idx >= extents.len() {
                break;
            }
            if w + 1 == want_workers {
                ranges.push((start_idx, extents.len()));
                break;
            }
            let mut acc = 0u64;
            let mut end_idx = start_idx;
            while end_idx < extents.len() && (acc < target_per_worker || end_idx == start_idx) {
                acc += extents[end_idx].num_blocks;
                end_idx += 1;
            }
            ranges.push((start_idx, end_idx));
            start_idx = end_idx;
        }

        std::thread::scope(|scope| -> Result<(), String> {
            let mut handles = Vec::with_capacity(ranges.len());
            for (idx, (s, e)) in ranges.into_iter().enumerate() {
                let slice = &extents[s..e];
                let reader = &aux_pool[idx];
                let h = std::thread::Builder::new()
                    .name(format!("layerfs-synth-write-{idx}"))
                    .spawn_scoped(scope, move || write_extent_slice(file, slice, reader))
                    .map_err(|err| format!("spawn synth writer: {err}"))?;
                handles.push(h);
            }
            let mut first_err = None;
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                    Ok(Err(_)) => {}
                    Err(_) if first_err.is_none() => {
                        first_err = Some("synth writer thread panicked".to_owned())
                    }
                    Err(_) => {}
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })
    }

    /// Clones `template_path` to `dst_raw` and writes every synthesized metadata
    /// block plus all file data extents into `dst_raw` across `aux_pool`.
    pub(crate) fn write_local_raw(
        &self,
        template_path: &Path,
        dst_raw: &Path,
        aux_pool: &[AuxStoreReader],
        objects: &dyn AuthenticatedObjects,
    ) -> Result<(), String> {
        if let Some(parent) = dst_raw.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(dst_raw);
        layerfs_os::process::clonefile(template_path, dst_raw)
            .map_err(|e| format!("clonefile template for synth: {e}"))?;
        let (file, blk0) = self.write_meta_except_block0(dst_raw)?;
        file.write_all_at(&blk0, 0)
            .map_err(|e| format!("write synth blk0: {e}"))?;
        self.write_data_extents(&file, aux_pool, objects)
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
    let mut data_buf: Vec<u8> = Vec::with_capacity(1024 * 1024);
    let mut cur_end_blk = 0u64;
    let mut pages = PageCache::new();
    let flush = |start: Option<u64>, buf: &mut Vec<u8>| -> Result<(), String> {
        if let Some(s) = start {
            if !buf.is_empty() {
                file.write_all_at(buf, s * (BLK_SIZE as u64))
                    .map_err(|e| format!("write synth data at blk {s}: {e}"))?;
                buf.clear();
            }
        }
        Ok(())
    };

    let mut pos = 0usize;
    while pos < extents.len() {
        // Prefetch one bounded wave of distinct Store roots in one batched call.
        let mut wave_ids: Vec<ObjectId> = Vec::new();
        let mut wave_seen: HashMap<ObjectId, usize> = HashMap::new();
        let mut wave_bytes = 0u64;
        let mut end = pos;
        while end < extents.len() && wave_ids.len() < ROOT_WAVE_MAX {
            let ext = &extents[end];
            let LazyFileSource::StoreRoot(root) = ext.source;
            if let std::collections::hash_map::Entry::Vacant(e) = wave_seen.entry(root) {
                let est = ext.file_size.min(256 * 1024);
                if !wave_ids.is_empty() && wave_bytes.saturating_add(est) > ROOT_WAVE_BYTES {
                    break;
                }
                let idx = wave_ids.len();
                e.insert(idx);
                wave_ids.push(root);
                wave_bytes = wave_bytes.saturating_add(est);
            }
            end += 1;
        }
        let mut views: Vec<Option<FileView>> = Vec::with_capacity(wave_ids.len());
        if !wave_ids.is_empty() {
            let raws = objects
                .read_canonical_batch(&wave_ids)
                .map_err(|err| format!("read synth file roots: {err}"))?;
            for (root, canonical) in wave_ids.into_iter().zip(raws) {
                let v = FileView::from_canonical(root, canonical)
                    .map_err(|err| format!("classify synth file root: {err}"))?;
                views.push(Some(v));
            }
        }
        for ext in &extents[pos..end] {
            let ext_bytes = (ext.num_blocks as usize) * BLK_SIZE;
            if data_start.is_some()
                && (ext.start_block != cur_end_blk || data_buf.len() + ext_bytes > WRITE_BUF_MAX)
            {
                flush(data_start, &mut data_buf)?;
                data_start = None;
            }
            if data_start.is_none() {
                data_start = Some(ext.start_block);
            }
            let valid_len = ext
                .file_size
                .saturating_sub(ext.file_offset)
                .min(ext_bytes as u64) as usize;
            let before = data_buf.len();
            let LazyFileSource::StoreRoot(root) = &ext.source;
            let idx = wave_seen[root];
            let view = views[idx].as_ref().expect("prefetched view");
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
            let written = data_buf.len() - before;
            if written < ext_bytes {
                data_buf.resize(before + ext_bytes, 0);
            }
            cur_end_blk = ext.start_block + ext.num_blocks;
        }
        pos = end;
    }
    flush(data_start, &mut data_buf)?;
    Ok(())
}

fn omap_lookup_leaf(blk: &[u8; BLK_SIZE], target_oid: u64) -> Option<u64> {
    let flags = r_u16(blk, 32);
    let nkeys = r_u32(blk, 36) as usize;
    let toc_len = r_u16(blk, 42) as usize;
    let end_off = if flags & 1 != 0 {
        BLK_SIZE - 40
    } else {
        BLK_SIZE
    };
    let key_base = 56 + toc_len;
    let fixed = flags & 4 != 0;
    for i in 0..nkeys {
        let (k_off, v_off) = if fixed {
            (
                r_u16(blk, 56 + i * 4) as usize,
                r_u16(blk, 56 + i * 4 + 2) as usize,
            )
        } else {
            (
                r_u16(blk, 56 + i * 8) as usize,
                r_u16(blk, 56 + i * 8 + 4) as usize,
            )
        };
        let oid = r_u64(blk, key_base + k_off);
        if oid == target_oid {
            return Some(r_u64(blk, end_off - v_off + 8));
        }
    }
    None
}

pub(super) fn r_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

pub(super) fn r_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

pub(super) fn r_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

pub(super) fn w_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

pub(super) fn w_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Synthesizes `base` onto `template-16g.raw` and writes the resulting pre-mount
/// APFSX image to `dst_raw` without attaching or mounting it. Returns `Ok(false)`
/// if `base` falls outside the synthetic subset.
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
    let (tpl_path, template) = cache.load_template()?;
    match super::synth::synthesize_root(&template, base, &[], ports, LOCAL_SYNTH_MAX_BYTES)? {
        super::synth::SynthOutcome::Synthesized(img) => {
            img.write_local_raw(&tpl_path, dst_raw, &[], ports)?;
            Ok(true)
        }
        super::synth::SynthOutcome::NeedsLargerTemplate
        | super::synth::SynthOutcome::Unsupported(_) => Ok(false),
    }
}

fn bump_checkpoint_xid(
    blocks: &mut BTreeMap<u64, [u8; BLK_SIZE]>,
    old_xid: u64,
    new_xid: u64,
    desc_base: u64,
    desc_blocks: u64,
    desc_index: u64,
    desc_len: u64,
) -> Result<(), String> {
    let mut targets = vec![0u64];
    for i in 0..desc_len {
        let p = desc_base + (desc_index + i) % desc_blocks;
        targets.push(p);
        let blk = blocks.get(&p).ok_or("template missing checkpoint block")?;
        if r_u32(blk, 24) & 0xffff == 0xc {
            let cnt = r_u32(blk, 36) as usize;
            for e in 0..cnt {
                let off = 40 + e * 40;
                if off + 40 > BLK_SIZE {
                    break;
                }
                targets.push(r_u64(blk, off + 32));
            }
        }
    }
    targets.sort_unstable();
    targets.dedup();
    for p in targets {
        let blk = blocks
            .get_mut(&p)
            .ok_or_else(|| format!("template missing checkpoint object {p}"))?;
        if r_u64(blk, 16) != old_xid {
            return Err(format!("checkpoint object {p} xid != {old_xid}"));
        }
        w_u64(blk, 16, new_xid);
        if r_u32(blk, 24) & 0xffff == 1 {
            w_u64(blk, 96, new_xid + 1);
        }
        seal_block(blk);
    }
    Ok(())
}
