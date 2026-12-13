//! Synthetic Case-Sensitive APFS (`APFSX`) filesystem tree builder over blank
//! `template.raw` / `template-16g.raw`.
//!
//! Builds valid multi-level `FSROOT`, `Volume OMAP`, and `EXTENTREF` B-trees
//! directly from a committed LayerFS `BaseView` without POSIX materialization,
//! using a flat byte arena (`KvArena`), parallel Store readers, parallel leaf
//! Fletcher-64 sealing, and a per-directory `LazyDirOracleSpec`.
pub(crate) use super::synth_template::{
    open_aux_pool, LazyExtent, LazyFileSource, LazyImageBacking, SynthesizedImage,
    LOCAL_SYNTH_MAX_BYTES,
};
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::join_rel,
    oracle::{compact_intervals, DirOracleEntry, LazyDirOracleSpec},
    synth_btree::{
        apfs_utf8_name_hash, build_fixed_omap_btree, build_var_btree_arena,
        has_canonical_drec_collision, push_xfields_into, seal_block, sort_fsroot_arena, KvArena,
        VarBtreeSpec, BLK_SIZE, SUBTYPE_EXTENTREF, SUBTYPE_FSROOT,
    },
    synth_template::{w_u32, w_u64, ApfsTemplate, BLOCKS_PER_CHUNK, DATA_START_CHUNK},
    synth_walk::{
        expand_frontier_wave, order_files_for_apfs_readdir, portable_of, resolve_file_lengths,
        SynthUnsupported, WaveOutcome, ROOT_BATCH,
    },
};
use crate::store::{AuxStoreReader, StorePorts};
use layerfs_content::{
    filesystem::{
        tree::{attribute::AttributeReadWork, inode::InodeTable},
        SymlinkTarget,
    },
    object::inode_leaf::InodeKind,
    AuthenticatedObjects, ObjectId,
};
use layerfs_vfs::BaseView;
use std::{
    collections::{BTreeMap, HashMap},
    time::{SystemTime, UNIX_EPOCH},
};

const DIR_FRONTIER_WAVE: usize = 512;
const MAX_SYMLINK_BYTES: usize = 2048;
const MAX_META_BLOCKS: u64 = 32_000;
/// A synthesized non-root inode's number is `APFS_INO_OFFSET + serial`
/// (APFS reserves the numbers below 16).
pub(crate) const APFS_INO_OFFSET: u64 = 16;

/// Result of [`synthesize_root`].
pub(crate) enum SynthOutcome {
    Synthesized(Box<SynthesizedImage>),
    NeedsLargerTemplate,
    Unsupported(SynthUnsupported),
}

struct DirNode {
    serial: u64,
    apfs_ino: u64,
    parent_ino: u64,
    parent_dir_idx: usize,
    name: Vec<u8>,
    rel: Vec<u8>,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    children: u32,
}

struct FileLink {
    parent_ino: u64,
    parent_dir_idx: usize,
    name: Vec<u8>,
    rel: Vec<u8>,
}

struct FileNode {
    serial: u64,
    apfs_ino: u64,
    content_root: ObjectId,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    links: Vec<FileLink>,
}

struct SymNode {
    serial: u64,
    apfs_ino: u64,
    parent_ino: u64,
    parent_dir_idx: usize,
    name: Vec<u8>,
    rel: Vec<u8>,
    content_root: ObjectId,
    mtime_sec: i64,
    mtime_nsec: u32,
}

/// Synthesizes a complete Case-Sensitive APFS (`APFSX`) image directly from
/// `base` + `template`. Returns `NeedsLargerTemplate` when data/bitmap capacity
/// exceeds `template`, or `Unsupported` for entries outside the synthetic subset.
pub(crate) fn synthesize_root(
    template: &ApfsTemplate,
    base: &BaseView,
    aux_pool: &[AuxStoreReader],
    ports: &StorePorts,
    _inline_budget_bytes: u64,
) -> Result<SynthOutcome, String> {
    let objects: &dyn AuthenticatedObjects = ports;
    let root_serial = base.root().root_inode().serial();
    let table = InodeTable {
        root: base.root().inode_table(),
        root_serial,
    };
    let root_val = base
        .inode(root_serial)
        .map_err(|e| format!("synth root inode: {e}"))?
        .value;
    let mut attr_work = AttributeReadWork::default();
    let root_meta = portable_of(objects, root_val, &mut attr_work)?;
    if root_meta.mtime_seconds < 0 {
        return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable));
    }

    let now_dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let build_sec = (now_dur.as_secs() as i64).saturating_sub(2).max(1);
    let build_nsec = now_dur.subsec_nanos();
    let build_ns = (build_sec as u64) * 1_000_000_000 + u64::from(build_nsec);

    let uid = nix::unistd::geteuid().as_raw();
    let gid = nix::unistd::getegid().as_raw();

    let mut next_ino: u64 = 16;
    let mut dirs: Vec<DirNode> = Vec::new();
    let mut files: Vec<FileNode> = Vec::new();
    let mut symlinks: Vec<SymNode> = Vec::new();
    let mut file_idx_by_serial: HashMap<u64, usize> = HashMap::new();
    let mut seen_sym_serials: HashMap<u64, u64> = HashMap::new();

    dirs.push(DirNode {
        serial: root_serial,
        apfs_ino: 2,
        parent_ino: 1,
        parent_dir_idx: 0,
        name: b"root".to_vec(),
        rel: Vec::new(),
        mode: root_meta.mode & 0o1777,
        mtime_sec: root_meta.mtime_seconds,
        mtime_nsec: root_meta.mtime_nanoseconds,
        children: 0,
    });

    // 1. Walk BaseView metadata in BFS level-batched parallel waves.
    let mut frontier: Vec<(usize, ObjectId, Vec<u8>)> =
        vec![(0, root_val.content_root, Vec::new())];
    while !frontier.is_empty() {
        let mut next_frontier: Vec<(usize, ObjectId, Vec<u8>)> = Vec::new();
        for wave in frontier.chunks(DIR_FRONTIER_WAVE) {
            let expanded = match expand_frontier_wave(wave, table, aux_pool, objects)? {
                WaveOutcome::Entries(entries) => entries,
                WaveOutcome::Unsupported(reason) => return Ok(SynthOutcome::Unsupported(reason)),
            };
            for (&(dir_idx, _, ref dir_rel), entries) in wave.iter().zip(expanded) {
                let parent_ino = dirs[dir_idx].apfs_ino;
                dirs[dir_idx].children = u32::try_from(entries.len()).unwrap_or(u32::MAX);
                for entry in entries {
                    if entry.serial >= (1u64 << 58) {
                        return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable));
                    }
                    let ino = APFS_INO_OFFSET + entry.serial;
                    next_ino = next_ino.max(ino + 1);
                    let child_rel = join_rel(dir_rel, &entry.name);
                    match entry.value.kind {
                        InodeKind::Directory => {
                            let idx = dirs.len();
                            dirs.push(DirNode {
                                serial: entry.serial,
                                apfs_ino: ino,
                                parent_ino,
                                parent_dir_idx: dir_idx,
                                name: entry.name,
                                rel: child_rel.clone(),
                                mode: entry.meta.mode & 0o1777,
                                mtime_sec: entry.meta.mtime_seconds,
                                mtime_nsec: entry.meta.mtime_nanoseconds,
                                children: 0,
                            });
                            next_frontier.push((idx, entry.value.content_root, child_rel));
                        }
                        InodeKind::RegularFile => {
                            if let Some(&fidx) = file_idx_by_serial.get(&entry.serial) {
                                files[fidx].links.push(FileLink {
                                    parent_ino,
                                    parent_dir_idx: dir_idx,
                                    name: entry.name,
                                    rel: child_rel,
                                });
                            } else {
                                let fidx = files.len();
                                file_idx_by_serial.insert(entry.serial, fidx);
                                files.push(FileNode {
                                    serial: entry.serial,
                                    apfs_ino: ino,
                                    content_root: entry.value.content_root,
                                    mode: entry.meta.mode & 0o777,
                                    mtime_sec: entry.meta.mtime_seconds,
                                    mtime_nsec: entry.meta.mtime_nanoseconds,
                                    links: vec![FileLink {
                                        parent_ino,
                                        parent_dir_idx: dir_idx,
                                        name: entry.name,
                                        rel: child_rel,
                                    }],
                                });
                            }
                        }
                        InodeKind::Symlink => {
                            if seen_sym_serials.insert(entry.serial, ino).is_some() {
                                return Ok(SynthOutcome::Unsupported(
                                    SynthUnsupported::Materializable,
                                ));
                            }
                            symlinks.push(SymNode {
                                serial: entry.serial,
                                apfs_ino: ino,
                                parent_ino,
                                parent_dir_idx: dir_idx,
                                name: entry.name,
                                rel: child_rel,
                                content_root: entry.value.content_root,
                                mtime_sec: entry.meta.mtime_seconds,
                                mtime_nsec: entry.meta.mtime_nanoseconds,
                            });
                        }
                    }
                }
            }
        }
        frontier = next_frontier;
    }

    // 2. Read all symlink targets in batched waves.
    let mut sym_targets: Vec<Vec<u8>> = Vec::with_capacity(symlinks.len());
    for wave in symlinks.chunks(ROOT_BATCH) {
        let ids: Vec<ObjectId> = wave.iter().map(|s| s.content_root).collect();
        let raws = objects
            .read_canonical_batch(&ids)
            .map_err(|e| format!("synth readlink batch: {e}"))?;
        for canonical in raws {
            let target =
                SymlinkTarget::decode(&canonical).map_err(|e| format!("decode symlink: {e}"))?;
            let tb = target.as_bytes().to_vec();
            if tb.contains(&0) {
                return Ok(SynthOutcome::Unsupported(
                    SynthUnsupported::ApfsIncompatible,
                ));
            }
            if tb.len() > MAX_SYMLINK_BYTES {
                return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable));
            }
            sym_targets.push(tb);
        }
    }

    // 3. Resolve logical lengths of every unique file `content_root` in parallel
    //    across `aux_pool` (zero `WholeFile` pack reads, decompression, or BLAKE3).
    let mut unique_roots: Vec<ObjectId> = Vec::with_capacity(files.len());
    let mut root_sizes: HashMap<ObjectId, u64> = HashMap::with_capacity(files.len());
    for f in &files {
        if root_sizes.insert(f.content_root, 0).is_none() {
            unique_roots.push(f.content_root);
        }
    }
    let resolved_lens = resolve_file_lengths(&unique_roots, aux_pool, ports)?;
    for (&oid, len) in unique_roots.iter().zip(resolved_lens) {
        root_sizes.insert(oid, len);
    }

    // 4. Emit FSROOT records, EXTENTREF records, LazyExtents, and exact Manifest
    //    into flat `KvArena` buffers (zero per-record heap allocations).
    let est_fsr_recs = dirs.len() * 2 + files.len() * 4 + symlinks.len() * 3 + 4;
    let mut fsr_arena = KvArena::with_capacity(est_fsr_recs, est_fsr_recs * 72);
    let mut ext_arena = KvArena::with_capacity(files.len(), files.len() * 32);
    let mut lazy_extents: Vec<LazyExtent> = Vec::with_capacity(files.len());
    let mut manifest_entries: BTreeMap<Vec<u8>, ManifestEntry> = BTreeMap::new();

    push_drec(&mut fsr_arena, 1, b"root", 2, 4, build_ns, None);
    push_drec(&mut fsr_arena, 1, b"private-dir", 3, 4, build_ns, None);
    push_inode(
        &mut fsr_arena,
        3,
        1,
        b"private-dir",
        0o040744,
        0,
        0,
        build_ns,
        build_ns,
        0,
        0,
    );

    for dir in &dirs {
        let mod_ns = ts_ns(dir.mtime_sec, dir.mtime_nsec);
        let chg_ns = mod_ns.min(build_ns);
        let (chg_sec, chg_nsec) = ns_to_ts(chg_ns);
        push_inode(
            &mut fsr_arena,
            dir.apfs_ino,
            dir.parent_ino,
            &dir.name,
            0o040000 | (dir.mode as u16 & 0o1777),
            dir.children,
            0,
            mod_ns,
            chg_ns,
            uid,
            gid,
        );
        if dir.apfs_ino != 2 {
            push_drec(
                &mut fsr_arena,
                dir.parent_ino,
                &dir.name,
                dir.apfs_ino,
                4,
                chg_ns,
                None,
            );
            manifest_entries.insert(
                dir.rel.clone(),
                ManifestEntry {
                    serial: dir.serial,
                    kind: EntryKind::Dir,
                    mode: dir.mode & 0o1777,
                    size: 0,
                    mtime_sec: dir.mtime_sec,
                    mtime_nsec: dir.mtime_nsec,
                    ctime_sec: chg_sec,
                    ctime_nsec: chg_nsec,
                    apfs_ino: dir.apfs_ino,
                    link_target: None,
                },
            );
        }
    }

    let file_order = order_files_for_apfs_readdir(
        dirs.len(),
        dirs.iter()
            .enumerate()
            .skip(1)
            .map(|(i, d)| (d.parent_dir_idx, i, d.name.as_slice())),
        files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.links[0].parent_dir_idx, i, f.links[0].name.as_slice())),
        files.len(),
    );

    let mut next_data_blk = DATA_START_CHUNK * BLOCKS_PER_CHUNK;
    let max_data_blk = template.total_chunks * BLOCKS_PER_CHUNK;
    let mut total_data_bytes = 0u64;
    for &fi in &file_order {
        let f = &files[fi];
        let size = root_sizes[&f.content_root];
        let source = LazyFileSource::StoreRoot(f.content_root);
        total_data_bytes = total_data_bytes.saturating_add(size);
        let mod_ns = ts_ns(f.mtime_sec, f.mtime_nsec);
        let chg_ns = mod_ns.min(build_ns);
        let (chg_sec, chg_nsec) = ns_to_ts(chg_ns);
        let nlink = f.links.len() as u32;
        push_inode(
            &mut fsr_arena,
            f.apfs_ino,
            f.links[0].parent_ino,
            &f.links[0].name,
            0o100000 | (f.mode as u16 & 0o777),
            nlink,
            size,
            mod_ns,
            chg_ns,
            uid,
            gid,
        );
        if size > 0 {
            let mut rem_blks = size.div_ceil(BLK_SIZE as u64);
            if next_data_blk.saturating_add(rem_blks) > max_data_blk {
                return Ok(SynthOutcome::NeedsLargerTemplate);
            }
            let dstream_id = f.apfs_ino;
            fsr_arena.push_with(
                fsroot_sort_key(dstream_id, 6),
                |k| k.extend_from_slice(&(dstream_id | (6u64 << 60)).to_le_bytes()),
                |v| v.extend_from_slice(&1u32.to_le_bytes()),
            );
            let mut logical_off = 0u64;
            while rem_blks > 0 {
                let chunk = next_data_blk / BLOCKS_PER_CHUNK;
                let chunk_end = (chunk + 1) * BLOCKS_PER_CHUNK;
                let take = rem_blks.min(chunk_end - next_data_blk);
                let paddr = next_data_blk;
                next_data_blk += take;
                rem_blks -= take;

                fsr_arena.push_with(
                    fsroot_sort_key(dstream_id, 8),
                    |k| {
                        k.extend_from_slice(&(dstream_id | (8u64 << 60)).to_le_bytes());
                        k.extend_from_slice(&logical_off.to_le_bytes());
                    },
                    |v| {
                        v.extend_from_slice(&(take * (BLK_SIZE as u64)).to_le_bytes());
                        v.extend_from_slice(&paddr.to_le_bytes());
                        v.extend_from_slice(&0u64.to_le_bytes());
                    },
                );
                ext_arena.push_with(
                    paddr,
                    |k| k.extend_from_slice(&(paddr | (2u64 << 60)).to_le_bytes()),
                    |v| {
                        v.extend_from_slice(&(take | (1u64 << 60)).to_le_bytes());
                        v.extend_from_slice(&dstream_id.to_le_bytes());
                        v.extend_from_slice(&1u32.to_le_bytes());
                    },
                );
                lazy_extents.push(LazyExtent {
                    start_block: paddr,
                    num_blocks: take,
                    file_offset: logical_off,
                    file_size: size,
                    source: source.clone(),
                });
                logical_off += take * (BLK_SIZE as u64);
            }
        }
        if nlink == 1 {
            let lk = &f.links[0];
            push_drec(
                &mut fsr_arena,
                lk.parent_ino,
                &lk.name,
                f.apfs_ino,
                8,
                build_ns,
                None,
            );
        } else {
            for lk in &f.links {
                let sib_id = next_ino;
                next_ino += 1;
                push_drec(
                    &mut fsr_arena,
                    lk.parent_ino,
                    &lk.name,
                    f.apfs_ino,
                    8,
                    build_ns,
                    Some(sib_id),
                );
                let fino = f.apfs_ino;
                let pino = lk.parent_ino;
                let nm = &lk.name;
                fsr_arena.push_with(
                    fsroot_sort_key(fino, 5),
                    |k| {
                        k.extend_from_slice(&(fino | (5u64 << 60)).to_le_bytes());
                        k.extend_from_slice(&sib_id.to_le_bytes());
                    },
                    |v| {
                        v.extend_from_slice(&pino.to_le_bytes());
                        v.extend_from_slice(&((nm.len() + 1) as u16).to_le_bytes());
                        v.extend_from_slice(nm);
                        v.push(0);
                    },
                );
                fsr_arena.push_with(
                    fsroot_sort_key(sib_id, 12),
                    |k| k.extend_from_slice(&(sib_id | (12u64 << 60)).to_le_bytes()),
                    |v| v.extend_from_slice(&fino.to_le_bytes()),
                );
            }
        }
        for lk in &f.links {
            manifest_entries.insert(
                lk.rel.clone(),
                ManifestEntry {
                    serial: f.serial,
                    kind: EntryKind::File,
                    mode: f.mode & 0o777,
                    size,
                    mtime_sec: f.mtime_sec,
                    mtime_nsec: f.mtime_nsec,
                    ctime_sec: chg_sec,
                    ctime_nsec: chg_nsec,
                    apfs_ino: f.apfs_ino,
                    link_target: None,
                },
            );
        }
    }

    for (sym, target) in symlinks.iter().zip(sym_targets) {
        let mod_ns = ts_ns(sym.mtime_sec, sym.mtime_nsec);
        let chg_ns = mod_ns.min(build_ns);
        let (chg_sec, chg_nsec) = ns_to_ts(chg_ns);
        push_drec(
            &mut fsr_arena,
            sym.parent_ino,
            &sym.name,
            sym.apfs_ino,
            10,
            chg_ns,
            None,
        );
        push_inode(
            &mut fsr_arena,
            sym.apfs_ino,
            sym.parent_ino,
            &sym.name,
            0o120755,
            1,
            0,
            mod_ns,
            chg_ns,
            uid,
            gid,
        );
        const XATTR_SYM: &[u8] = b"com.apple.fs.symlink\0";
        let sino = sym.apfs_ino;
        fsr_arena.push_with(
            fsroot_sort_key(sino, 4),
            |k| {
                k.extend_from_slice(&(sino | (4u64 << 60)).to_le_bytes());
                k.extend_from_slice(&(XATTR_SYM.len() as u16).to_le_bytes());
                k.extend_from_slice(XATTR_SYM);
            },
            |v| {
                v.extend_from_slice(&6u16.to_le_bytes());
                v.extend_from_slice(&((target.len() + 1) as u16).to_le_bytes());
                v.extend_from_slice(&target);
                v.push(0);
            },
        );
        manifest_entries.insert(
            sym.rel.clone(),
            ManifestEntry {
                serial: sym.serial,
                kind: EntryKind::Symlink,
                mode: 0o755,
                size: 0,
                mtime_sec: sym.mtime_sec,
                mtime_nsec: sym.mtime_nsec,
                ctime_sec: chg_sec,
                ctime_nsec: chg_nsec,
                apfs_ino: sym.apfs_ino,
                link_target: Some(target),
            },
        );
    }

    // 5. Sort arena records using inline `sort_key` and build B-trees.
    sort_fsroot_arena(&mut fsr_arena);
    if has_canonical_drec_collision(&fsr_arena) {
        return Ok(SynthOutcome::Unsupported(
            SynthUnsupported::ApfsIncompatible,
        ));
    }
    ext_arena.recs.sort_unstable_by_key(|r| r.sort_key);

    let meta_base = template.meta_chunk * BLOCKS_PER_CHUNK;
    let meta_limit = meta_base + BLOCKS_PER_CHUNK.min(MAX_META_BLOCKS);
    let mut next_meta_blk = template.meta_alloc_start;
    let mut alloc_meta = || -> Result<u64, String> {
        if next_meta_blk >= meta_limit {
            return Err("meta chunk capacity exceeded".to_owned());
        }
        let b = next_meta_blk;
        next_meta_blk += 1;
        Ok(b)
    };
    let mut next_void = template.nx_next_oid_start;
    let mut alloc_void = || -> u64 {
        let o = next_void;
        next_void += 1;
        o
    };

    let fsr_spec = VarBtreeSpec {
        xid: template.xid,
        subtype: SUBTYPE_FSROOT,
        bt_flags: 66,
        is_virtual: true,
    };
    let fsr = match build_var_btree_arena(&fsr_spec, &fsr_arena, &mut alloc_meta, &mut alloc_void) {
        Ok(b) => b,
        Err(_) => return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable)),
    };
    let mut vom_pairs: Vec<(u64, u64)> = fsr.nodes.iter().map(|&(pa, oid, _)| (oid, pa)).collect();
    vom_pairs.sort_unstable_by_key(|&(oid, _)| oid);
    let vom = match build_fixed_omap_btree(template.xid, &vom_pairs, &mut alloc_meta) {
        Ok(b) => b,
        Err(_) => return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable)),
    };
    let ext_spec = VarBtreeSpec {
        xid: template.xid,
        subtype: SUBTYPE_EXTENTREF,
        bt_flags: 82,
        is_virtual: false,
    };
    let ext = match build_var_btree_arena(&ext_spec, &ext_arena, &mut alloc_meta, &mut alloc_void) {
        Ok(b) => b,
        Err(_) => return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable)),
    };

    // 6. Patch template header/bitmap/CIB/SPACEMAN blocks, then merge into a
    //    single sorted contiguous `Vec<(u64, [u8; BLK_SIZE])>` (zero BTree copy).
    let mut patched = template.blocks.clone();
    for &old_p in &template.freed_meta_paddrs {
        patched.remove(&old_p);
    }

    let vom_hdr = patched
        .get_mut(&template.vom_hdr_paddr)
        .ok_or("missing VOM hdr")?;
    w_u64(vom_hdr, 48, vom.root_paddr);
    seal_block(vom_hdr);

    let data_blks = next_data_blk - DATA_START_CHUNK * BLOCKS_PER_CHUNK;
    let meta_added = next_meta_blk - template.meta_alloc_start;
    let fs_alloc_cnt = 1
        + (vom.nodes.len() as u64)
        + (ext.nodes.len() as u64)
        + 1
        + (fsr.nodes.len() as u64)
        + data_blks;
    let apsb = patched
        .get_mut(&template.apsb_paddr)
        .ok_or("missing APSB")?;
    w_u64(apsb, 88, fs_alloc_cnt);
    w_u64(apsb, 136, fsr.root_oid);
    w_u64(apsb, 144, ext.root_paddr);
    w_u64(apsb, 152, template.snap_paddr);
    w_u64(apsb, 176, next_ino);
    w_u64(apsb, 184, files.len() as u64);
    w_u64(apsb, 192, dirs.len().saturating_sub(1) as u64);
    w_u64(apsb, 200, symlinks.len() as u64);
    seal_block(apsb);

    for nb in [0u64, template.nxsb_cp_paddr] {
        let nxb = patched.get_mut(&nb).ok_or("missing NXSB")?;
        w_u64(nxb, 88, next_void);
        seal_block(nxb);
    }

    let bmp_meta = patched
        .get_mut(&template.meta_bm_paddr)
        .ok_or("missing meta bitmap")?;
    for &old_p in &template.freed_meta_paddrs {
        let bit = (old_p - meta_base) as usize;
        bmp_meta[bit / 8] &= !(1 << (bit % 8));
    }
    for b in template.meta_alloc_start..next_meta_blk {
        let bit = (b - meta_base) as usize;
        bmp_meta[bit / 8] |= 1 << (bit % 8);
    }
    let meta_chunk_used = template.meta_kept_used + meta_added;
    let mut dirty_cibs: Vec<usize> = vec![0];
    {
        let cib0 = patched
            .get_mut(&template.cib_addrs[0])
            .ok_or("missing CIB0")?;
        w_u32(
            cib0,
            40 + (template.meta_chunk as usize) * 32 + 20,
            (BLOCKS_PER_CHUNK - meta_chunk_used) as u32,
        );
    }

    let mut next_ip = template.next_ip_off;
    let end_chunk = next_data_blk.div_ceil(BLOCKS_PER_CHUNK);
    if end_chunk > DATA_START_CHUNK {
        let need_ip = end_chunk - DATA_START_CHUNK;
        if next_ip + need_ip > (BLK_SIZE * 8) as u64 {
            return Ok(SynthOutcome::Unsupported(SynthUnsupported::Materializable));
        }
        if next_ip + need_ip > template.sm_ip_block_count {
            return Ok(SynthOutcome::NeedsLargerTemplate);
        }
        let mut ip_bm = *patched
            .get(&template.sm_ip_bm_paddr)
            .ok_or("missing IP bitmap")?;
        for c_idx in DATA_START_CHUNK..end_chunk {
            let c_start = c_idx * BLOCKS_PER_CHUNK;
            let c_used = (next_data_blk - c_start).min(BLOCKS_PER_CHUNK);
            let bmp_paddr = template.sm_ip_base + next_ip;
            ip_bm[(next_ip / 8) as usize] |= 1 << (next_ip % 8);
            next_ip += 1;

            let mut cbmp = [0u8; BLK_SIZE];
            let full_bytes = (c_used / 8) as usize;
            cbmp[..full_bytes].fill(0xFF);
            let rem_bits = (c_used % 8) as usize;
            if rem_bits > 0 {
                cbmp[full_bytes] = (1u8 << rem_bits) - 1;
            }
            patched.insert(bmp_paddr, cbmp);

            let cib_i = (c_idx / template.chunks_per_cib) as usize;
            let slot = (c_idx % template.chunks_per_cib) as usize;
            let cib_addr = *template
                .cib_addrs
                .get(cib_i)
                .ok_or("CIB index out of range")?;
            let cib = patched.get_mut(&cib_addr).ok_or("missing CIB block")?;
            let off = 40 + slot * 32;
            w_u64(cib, off, template.xid);
            w_u64(cib, off + 8, c_start);
            w_u32(cib, off + 16, BLOCKS_PER_CHUNK as u32);
            w_u32(cib, off + 20, (BLOCKS_PER_CHUNK - c_used) as u32);
            w_u64(cib, off + 24, bmp_paddr);
            if !dirty_cibs.contains(&cib_i) {
                dirty_cibs.push(cib_i);
            }
        }
        patched.insert(template.sm_ip_bm_paddr, ip_bm);
    }
    for cib_i in dirty_cibs {
        let cib = patched
            .get_mut(&template.cib_addrs[cib_i])
            .ok_or("missing dirty CIB")?;
        seal_block(cib);
    }

    let freed_cnt = template.freed_meta_paddrs.len() as u64;
    let new_free = template
        .sm_free_count
        .saturating_add(freed_cnt)
        .saturating_sub(meta_added + data_blks);
    let sm = patched
        .get_mut(&template.sm_paddr)
        .ok_or("missing SPACEMAN")?;
    w_u64(sm, 72, new_free);
    seal_block(sm);

    let total_meta = patched.len() + fsr.nodes.len() + vom.nodes.len() + ext.nodes.len();
    let mut meta_blocks: Vec<(u64, [u8; BLK_SIZE])> = Vec::with_capacity(total_meta);
    meta_blocks.extend(patched);
    meta_blocks.extend(fsr.nodes.into_iter().map(|(pa, _, blk)| (pa, blk)));
    meta_blocks.extend(vom.nodes.into_iter().map(|(pa, _, blk)| (pa, blk)));
    meta_blocks.extend(ext.nodes.into_iter().map(|(pa, _, blk)| (pa, blk)));
    meta_blocks.sort_unstable_by_key(|&(pa, _)| pa);

    // 7. Build Lazy Block-Access Oracle spec mapping each non-root directory
    //    to the exact `meta_blocks` index ranges of all FSROOT leaf blocks
    //    covering its subtree (including cross-directory hardlinked inodes).
    let lazy_oracle = if dirs.len() > 1 {
        Some(build_lazy_oracle_spec(
            &meta_blocks,
            &fsr.leaf_spans,
            &fsr_arena,
            &dirs,
            &files,
            &symlinks,
        ))
    } else {
        None
    };

    Ok(SynthOutcome::Synthesized(Box::new(SynthesizedImage {
        manifest: Manifest {
            root_serial,
            root_mode: dirs[0].mode,
            root_mtime_sec: dirs[0].mtime_sec,
            root_mtime_nsec: dirs[0].mtime_nsec,
            entries: manifest_entries,
        },
        total_data_bytes,
        backing: LazyImageBacking {
            total_bytes: template.total_bytes,
            meta_blocks,
            extents: lazy_extents,
        },
        lazy_oracle,
    })))
}

fn build_lazy_oracle_spec(
    meta_blocks: &[(u64, [u8; BLK_SIZE])],
    leaf_spans: &[(u64, usize, usize)],
    fsr_arena: &KvArena,
    dirs: &[DirNode],
    files: &[FileNode],
    symlinks: &[SymNode],
) -> LazyDirOracleSpec {
    let mut ino_range: HashMap<u64, (u32, u32)> =
        HashMap::with_capacity(dirs.len() + files.len() + symlinks.len() + 4);
    for &(leaf_paddr, rec_start, rec_end) in leaf_spans {
        let Ok(idx) = meta_blocks.binary_search_by_key(&leaf_paddr, |&(b, _)| b) else {
            continue;
        };
        let idx = idx as u32;
        for rec in &fsr_arena.recs[rec_start..rec_end] {
            let oid = rec.sort_key >> 4;
            ino_range
                .entry(oid)
                .and_modify(|(lo, hi)| {
                    if idx < *lo {
                        *lo = idx;
                    }
                    if idx > *hi {
                        *hi = idx;
                    }
                })
                .or_insert((idx, idx));
        }
    }

    let mut dir_ranges: Vec<Option<Vec<(u32, u32)>>> =
        (0..dirs.len()).map(|_| Some(Vec::new())).collect();
    let mut dir_counts: Vec<usize> = vec![0; dirs.len()];
    let push_ino = |slot: &mut Option<Vec<(u32, u32)>>, ino: u64| {
        if let Some(vec) = slot.as_mut() {
            if let Some(&rng) = ino_range.get(&ino) {
                vec.push(rng);
            } else {
                // Unknown inode leaf -> conservative always-scan.
                *slot = None;
            }
        }
    };
    for (idx, d) in dirs.iter().enumerate() {
        push_ino(&mut dir_ranges[idx], d.apfs_ino);
    }
    for f in files {
        for lk in &f.links {
            push_ino(&mut dir_ranges[lk.parent_dir_idx], f.apfs_ino);
            dir_counts[lk.parent_dir_idx] += 1;
        }
    }
    for s in symlinks {
        push_ino(&mut dir_ranges[s.parent_dir_idx], s.apfs_ino);
        dir_counts[s.parent_dir_idx] += 1;
    }

    // `dirs` is in BFS order, so reverse iteration is exact bottom-up post-order.
    for idx in (1..dirs.len()).rev() {
        if let Some(ref mut v) = dir_ranges[idx] {
            if !compact_intervals(v) {
                dir_ranges[idx] = None;
            }
        }
        let pidx = dirs[idx].parent_dir_idx;
        dir_counts[pidx] += 1 + dir_counts[idx];
        match dir_ranges[idx].as_ref() {
            Some(child_v) => {
                let cloned = child_v.clone();
                if let Some(parent_v) = dir_ranges[pidx].as_mut() {
                    parent_v.extend_from_slice(&cloned);
                }
            }
            None => dir_ranges[pidx] = None,
        }
    }

    let mut map: HashMap<Vec<u8>, DirOracleEntry> = HashMap::with_capacity(dirs.len());
    for (idx, d) in dirs.iter().enumerate().skip(1) {
        if let Some(ranges) = dir_ranges[idx].take() {
            if !ranges.is_empty() {
                map.insert(
                    d.rel.clone(),
                    DirOracleEntry {
                        subtree_manifest_count: dir_counts[idx],
                        meta_idx_ranges: ranges,
                    },
                );
            }
        }
    }
    LazyDirOracleSpec::new(map)
}

#[inline]
fn fsroot_sort_key(oid: u64, rtype: u64) -> u64 {
    (oid << 4) | (rtype & 0xf)
}

fn ts_ns(sec: i64, nsec: u32) -> u64 {
    (sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(nsec))
}

fn ns_to_ts(ns: u64) -> (i64, u32) {
    ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as u32)
}

#[allow(clippy::too_many_arguments)]
fn push_inode(
    arena: &mut KvArena,
    oid: u64,
    parent_oid: u64,
    name: &[u8],
    mode: u16,
    nlink_or_children: u32,
    size: u64,
    mod_ns: u64,
    change_ns: u64,
    uid: u32,
    gid: u32,
) {
    let mut name_buf = [0u8; 256];
    let nlen = name.len().min(255);
    name_buf[..nlen].copy_from_slice(&name[..nlen]);
    name_buf[nlen] = 0;
    let name_nul = &name_buf[..nlen + 1];

    arena.push_with(
        fsroot_sort_key(oid, 3),
        |k| k.extend_from_slice(&(oid | (3u64 << 60)).to_le_bytes()),
        |val| {
            val.extend_from_slice(&parent_oid.to_le_bytes());
            val.extend_from_slice(&oid.to_le_bytes());
            val.extend_from_slice(&mod_ns.to_le_bytes());
            val.extend_from_slice(&mod_ns.to_le_bytes());
            val.extend_from_slice(&change_ns.to_le_bytes());
            val.extend_from_slice(&mod_ns.to_le_bytes());
            val.extend_from_slice(&0x8000u64.to_le_bytes());
            val.extend_from_slice(&nlink_or_children.to_le_bytes());
            val.extend_from_slice(&0u32.to_le_bytes());
            val.extend_from_slice(&1u32.to_le_bytes());
            val.extend_from_slice(&0u32.to_le_bytes());
            val.extend_from_slice(&uid.to_le_bytes());
            val.extend_from_slice(&gid.to_le_bytes());
            val.extend_from_slice(&mode.to_le_bytes());
            val.extend_from_slice(&0u16.to_le_bytes());
            val.extend_from_slice(&0u64.to_le_bytes());
            if (mode & 0o170000) == 0o100000 && size > 0 {
                let alloc_sz = size.div_ceil(BLK_SIZE as u64) * (BLK_SIZE as u64);
                let mut ds = [0u8; 40];
                ds[0..8].copy_from_slice(&size.to_le_bytes());
                ds[8..16].copy_from_slice(&alloc_sz.to_le_bytes());
                ds[24..32].copy_from_slice(&size.to_le_bytes());
                push_xfields_into(val, &[(4, 2, name_nul), (8, 0x20, &ds)]);
            } else {
                push_xfields_into(val, &[(4, 2, name_nul)]);
            }
        },
    );
}

fn push_drec(
    arena: &mut KvArena,
    parent_oid: u64,
    name: &[u8],
    child_oid: u64,
    dtype: u16,
    date_added: u64,
    sibling_id: Option<u64>,
) {
    let name_str = std::str::from_utf8(name).unwrap_or("");
    let nlen = name.len() + 1;
    let len_hash = ((nlen as u32) & 0x3FF) | (apfs_utf8_name_hash(name_str) << 10);
    arena.push_with(
        fsroot_sort_key(parent_oid, 9),
        |key| {
            key.extend_from_slice(&(parent_oid | (9u64 << 60)).to_le_bytes());
            key.extend_from_slice(&len_hash.to_le_bytes());
            key.extend_from_slice(name);
            key.push(0);
        },
        |val| {
            val.extend_from_slice(&child_oid.to_le_bytes());
            val.extend_from_slice(&date_added.to_le_bytes());
            val.extend_from_slice(&dtype.to_le_bytes());
            if let Some(sib) = sibling_id {
                let sb = sib.to_le_bytes();
                push_xfields_into(val, &[(1, 2, &sb)]);
            }
        },
    );
}
