//! Synthetic Case-Sensitive APFS (`APFSX`) filesystem tree builder over Apple's
//! blank `template.raw`.
//!
//! Builds valid multi-level `FSROOT`, `Volume OMAP`, and `EXTENTREF` B-trees
//! directly from a committed LayerFS `BaseView` without POSIX materialization.
pub(crate) use super::synth_template::{
    LazyExtent, LazyFileSource, LazyImageBacking, SynthesizedImage, LOCAL_SYNTH_MAX_BYTES,
};
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::join_rel,
    synth_btree::{
        apfs_utf8_name_hash, build_fixed_omap_btree, build_var_btree, encode_xfields,
        is_nfd_invariant_utf8, seal_block, VarBtreeSpec, BLK_SIZE, SUBTYPE_EXTENTREF,
        SUBTYPE_FSROOT,
    },
    synth_template::{
        r_u32, r_u64, w_u32, w_u64, ApfsTemplate, BLOCKS_PER_CHUNK, DATA_START_CHUNK,
    },
};
use crate::store::{BoundWorkspace, StorePorts};
use layerfs_content::{
    filesystem::{
        objects::MAXIMUM_READ_DEMANDS,
        tree::{
            attribute::{read_portable, AttributeReadWork, PortableMetadata},
            directory::read::{
                list_after_bytes as list_dir_after_bytes, root_shapes, DirectoryReadWork,
            },
            inode::{lookup_many, InodeReadWork, InodeTable},
        },
        DirectoryRoot, SymlinkTarget,
    },
    object::inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    AuthenticatedObjects, ObjectId,
};
use layerfs_vfs::BaseView;
use std::{
    collections::{BTreeMap, HashMap},
    time::{SystemTime, UNIX_EPOCH},
};

const LIST_ENTRIES: usize = 1024;
const LIST_BYTES: usize = 1024 * 1024;
const ROOT_BATCH: usize = 1024;
const INODE_WAVE: usize = 4096;
const DIR_FRONTIER_WAVE: usize = 512;
const PARALLEL_DIR_MIN: usize = 8;
const MAX_SYMLINK_BYTES: usize = 2048;
const MAX_META_BLOCKS: u64 = 32_000;

/// Result of [`synthesize_root`].
pub(crate) enum SynthOutcome {
    Synthesized(Box<SynthesizedImage>),
    Fallback,
}

struct DirNode {
    serial: u64,
    apfs_ino: u64,
    parent_ino: u64,
    name: Vec<u8>,
    rel: Vec<u8>,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    children: u32,
}

struct FileLink {
    parent_ino: u64,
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
    name: Vec<u8>,
    rel: Vec<u8>,
    content_root: ObjectId,
    mtime_sec: i64,
    mtime_nsec: u32,
}

struct DiscoveredEntry {
    name: Vec<u8>,
    serial: u64,
    value: InodeValue,
    meta: PortableMetadata,
}

/// Synthesizes a complete Case-Sensitive APFS (`APFSX`) image directly from
/// `base` + `template`. Returns `SynthOutcome::Fallback` cleanly when any entry
/// uses features outside the ASCII/62 GiB synthetic subset.
pub(crate) fn synthesize_root(
    template: &ApfsTemplate,
    base: &BaseView,
    workspace: &BoundWorkspace,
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
        return Ok(SynthOutcome::Fallback);
    }

    // Deterministic pre-mount ctime keeps APFSX stat fingerprints consistent
    // and preserves `.git/index` stat caches across cold synthesized mounts.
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
        name: b"root".to_vec(),
        rel: Vec::new(),
        mode: root_meta.mode & 0o1777,
        mtime_sec: root_meta.mtime_seconds,
        mtime_nsec: root_meta.mtime_nanoseconds,
        children: 0,
    });

    // 1. Walk BaseView metadata in BFS level-batched (and parallel AuxStoreReader)
    //    waves; map each non-root serial to `16 + serial` so `st_ino` stays fixed.
    let can_aux = matches!(workspace.open_aux_reader(), Ok(Some(_)));
    let mut frontier: Vec<(usize, ObjectId, Vec<u8>)> =
        vec![(0, root_val.content_root, Vec::new())];
    while !frontier.is_empty() {
        let mut next_frontier: Vec<(usize, ObjectId, Vec<u8>)> = Vec::new();
        for wave in frontier.chunks(DIR_FRONTIER_WAVE) {
            let Some(expanded) = expand_frontier_wave(wave, table, workspace, objects, can_aux)?
            else {
                return Ok(SynthOutcome::Fallback);
            };
            for (&(dir_idx, _, ref dir_rel), entries) in wave.iter().zip(expanded) {
                let parent_ino = dirs[dir_idx].apfs_ino;
                dirs[dir_idx].children = u32::try_from(entries.len()).unwrap_or(u32::MAX);
                for entry in entries {
                    if entry.serial >= (1u64 << 58) {
                        return Ok(SynthOutcome::Fallback);
                    }
                    let ino = 16 + entry.serial;
                    next_ino = next_ino.max(ino + 1);
                    let child_rel = join_rel(dir_rel, &entry.name);
                    match entry.value.kind {
                        InodeKind::Directory => {
                            let idx = dirs.len();
                            dirs.push(DirNode {
                                serial: entry.serial,
                                apfs_ino: ino,
                                parent_ino,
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
                                        name: entry.name,
                                        rel: child_rel,
                                    }],
                                });
                            }
                        }
                        InodeKind::Symlink => {
                            if seen_sym_serials.insert(entry.serial, ino).is_some() {
                                return Ok(SynthOutcome::Fallback);
                            }
                            symlinks.push(SymNode {
                                serial: entry.serial,
                                apfs_ino: ino,
                                parent_ino,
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
            if tb.len() > MAX_SYMLINK_BYTES || tb.contains(&0) {
                return Ok(SynthOutcome::Fallback);
            }
            sym_targets.push(tb);
        }
    }

    // 3. Resolve logical lengths of every unique file `content_root` via
    //    `file_lengths` metadata lookup (ZERO `WholeFile` pack reads, ZERO
    //    decompression, and ZERO BLAKE3!). Local `.raw` synthesis later reads
    //    and writes payloads in parallel across independent Store readers;
    //    lazy HTTP mounts read zero payloads until accessed.
    let mut unique_roots: Vec<ObjectId> = Vec::new();
    let mut root_sizes: HashMap<ObjectId, u64> = HashMap::new();
    for f in &files {
        if root_sizes.insert(f.content_root, 0).is_none() {
            unique_roots.push(f.content_root);
        }
    }
    for wave in unique_roots.chunks(ROOT_BATCH) {
        let lengths = ports
            .file_lengths(wave)
            .map_err(|e| format!("synth file_lengths: {e}"))?;
        if lengths.len() != wave.len() {
            return Err("synth file_lengths cardinality mismatch".to_owned());
        }
        for (&oid, len) in wave.iter().zip(lengths) {
            root_sizes.insert(oid, len);
        }
    }

    // 4. Emit FSROOT records, EXTENTREF records, LazyExtents, and exact Manifest.
    let mut fsroot_recs: Vec<(Vec<u8>, Vec<u8>)> =
        Vec::with_capacity(dirs.len() * 2 + files.len() * 4 + symlinks.len() * 3 + 4);
    let mut extref_recs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(files.len());
    let mut lazy_extents: Vec<LazyExtent> = Vec::with_capacity(files.len());
    let mut manifest_entries: BTreeMap<Vec<u8>, ManifestEntry> = BTreeMap::new();

    push_drec(&mut fsroot_recs, 1, b"root", 2, 4, build_ns, None);
    push_drec(&mut fsroot_recs, 1, b"private-dir", 3, 4, build_ns, None);
    push_inode(
        &mut fsroot_recs,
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
            &mut fsroot_recs,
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
                &mut fsroot_recs,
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

    let mut next_data_blk = DATA_START_CHUNK * BLOCKS_PER_CHUNK;
    let max_data_blk = template.total_chunks * BLOCKS_PER_CHUNK;
    let mut total_data_bytes = 0u64;
    for f in &files {
        let size = root_sizes[&f.content_root];
        let source = LazyFileSource::StoreRoot(f.content_root);
        total_data_bytes = total_data_bytes.saturating_add(size);
        let mod_ns = ts_ns(f.mtime_sec, f.mtime_nsec);
        let chg_ns = mod_ns.min(build_ns);
        let (chg_sec, chg_nsec) = ns_to_ts(chg_ns);
        let nlink = f.links.len() as u32;
        push_inode(
            &mut fsroot_recs,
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
                return Ok(SynthOutcome::Fallback);
            }
            fsroot_recs.push((
                (f.apfs_ino | (6u64 << 60)).to_le_bytes().to_vec(),
                1u32.to_le_bytes().to_vec(),
            ));
            let mut logical_off = 0u64;
            while rem_blks > 0 {
                let chunk = next_data_blk / BLOCKS_PER_CHUNK;
                let chunk_end = (chunk + 1) * BLOCKS_PER_CHUNK;
                let take = rem_blks.min(chunk_end - next_data_blk);
                let paddr = next_data_blk;
                next_data_blk += take;
                rem_blks -= take;

                let mut ek = Vec::with_capacity(16);
                ek.extend_from_slice(&(f.apfs_ino | (8u64 << 60)).to_le_bytes());
                ek.extend_from_slice(&logical_off.to_le_bytes());
                let mut ev = Vec::with_capacity(24);
                ev.extend_from_slice(&(take * (BLK_SIZE as u64)).to_le_bytes());
                ev.extend_from_slice(&paddr.to_le_bytes());
                ev.extend_from_slice(&0u64.to_le_bytes());
                fsroot_recs.push((ek, ev));

                let mut rv = Vec::with_capacity(20);
                rv.extend_from_slice(&(take | (1u64 << 60)).to_le_bytes());
                rv.extend_from_slice(&f.apfs_ino.to_le_bytes());
                rv.extend_from_slice(&1u32.to_le_bytes());
                extref_recs.push(((paddr | (2u64 << 60)).to_le_bytes().to_vec(), rv));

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
                &mut fsroot_recs,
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
                    &mut fsroot_recs,
                    lk.parent_ino,
                    &lk.name,
                    f.apfs_ino,
                    8,
                    build_ns,
                    Some(sib_id),
                );
                let mut slk = Vec::with_capacity(16);
                slk.extend_from_slice(&(f.apfs_ino | (5u64 << 60)).to_le_bytes());
                slk.extend_from_slice(&sib_id.to_le_bytes());
                let mut slv = Vec::with_capacity(10 + lk.name.len() + 1);
                slv.extend_from_slice(&lk.parent_ino.to_le_bytes());
                slv.extend_from_slice(&((lk.name.len() + 1) as u16).to_le_bytes());
                slv.extend_from_slice(&lk.name);
                slv.push(0);
                fsroot_recs.push((slk, slv));
                fsroot_recs.push((
                    (sib_id | (12u64 << 60)).to_le_bytes().to_vec(),
                    f.apfs_ino.to_le_bytes().to_vec(),
                ));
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
            &mut fsroot_recs,
            sym.parent_ino,
            &sym.name,
            sym.apfs_ino,
            10,
            chg_ns,
            None,
        );
        push_inode(
            &mut fsroot_recs,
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
        let mut xk = Vec::with_capacity(10 + XATTR_SYM.len());
        xk.extend_from_slice(&(sym.apfs_ino | (4u64 << 60)).to_le_bytes());
        xk.extend_from_slice(&(XATTR_SYM.len() as u16).to_le_bytes());
        xk.extend_from_slice(XATTR_SYM);
        let mut xv = Vec::with_capacity(4 + target.len() + 1);
        xv.extend_from_slice(&6u16.to_le_bytes());
        xv.extend_from_slice(&((target.len() + 1) as u16).to_le_bytes());
        xv.extend_from_slice(&target);
        xv.push(0);
        fsroot_recs.push((xk, xv));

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

    // 5. Sort records and build multi-level FSROOT, Volume OMAP, and EXTENTREF B-trees.
    fsroot_recs.sort_by(|a, b| fsroot_key_cmp(&a.0, &b.0));
    extref_recs.sort_by_key(|(k, _)| r_u64(k, 0) & ((1u64 << 60) - 1));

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
    let fsr = match build_var_btree(&fsr_spec, &fsroot_recs, &mut alloc_meta, &mut alloc_void) {
        Ok(b) => b,
        Err(_) => return Ok(SynthOutcome::Fallback),
    };
    let mut vom_pairs: Vec<(u64, u64)> = fsr.nodes.iter().map(|&(pa, oid, _)| (oid, pa)).collect();
    vom_pairs.sort_unstable_by_key(|&(oid, _)| oid);
    let vom = match build_fixed_omap_btree(template.xid, &vom_pairs, &mut alloc_meta) {
        Ok(b) => b,
        Err(_) => return Ok(SynthOutcome::Fallback),
    };
    let ext_spec = VarBtreeSpec {
        xid: template.xid,
        subtype: SUBTYPE_EXTENTREF,
        bt_flags: 82,
        is_virtual: false,
    };
    let ext = match build_var_btree(&ext_spec, &extref_recs, &mut alloc_meta, &mut alloc_void) {
        Ok(b) => b,
        Err(_) => return Ok(SynthOutcome::Fallback),
    };

    // 6. Patch cloned template blocks: trees, VOM hdr, APSB, NXSB(s), CIBs, bitmaps, SPACEMAN.
    let mut meta_blocks = template.blocks.clone();
    for &old_p in &template.freed_meta_paddrs {
        meta_blocks.remove(&old_p);
    }
    for (pa, _, blk) in &fsr.nodes {
        meta_blocks.insert(*pa, *blk);
    }
    for (pa, _, blk) in &vom.nodes {
        meta_blocks.insert(*pa, *blk);
    }
    for (pa, _, blk) in &ext.nodes {
        meta_blocks.insert(*pa, *blk);
    }

    let vom_hdr = meta_blocks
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
    let apsb = meta_blocks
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
        let nxb = meta_blocks.get_mut(&nb).ok_or("missing NXSB")?;
        w_u64(nxb, 88, next_void);
        seal_block(nxb);
    }

    let bmp_meta = meta_blocks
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
        let cib0 = meta_blocks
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
        if next_ip + need_ip > template.sm_ip_block_count
            || next_ip + need_ip > (BLK_SIZE * 8) as u64
        {
            return Ok(SynthOutcome::Fallback);
        }
        let mut ip_bm = *meta_blocks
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
            meta_blocks.insert(bmp_paddr, cbmp);

            let cib_i = (c_idx / template.chunks_per_cib) as usize;
            let slot = (c_idx % template.chunks_per_cib) as usize;
            let cib_addr = *template
                .cib_addrs
                .get(cib_i)
                .ok_or("CIB index out of range")?;
            let cib = meta_blocks.get_mut(&cib_addr).ok_or("missing CIB block")?;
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
        meta_blocks.insert(template.sm_ip_bm_paddr, ip_bm);
    }
    for cib_i in dirty_cibs {
        let cib = meta_blocks
            .get_mut(&template.cib_addrs[cib_i])
            .ok_or("missing dirty CIB")?;
        seal_block(cib);
    }

    let freed_cnt = template.freed_meta_paddrs.len() as u64;
    let new_free = template
        .sm_free_count
        .saturating_add(freed_cnt)
        .saturating_sub(meta_added + data_blks);
    let sm = meta_blocks
        .get_mut(&template.sm_paddr)
        .ok_or("missing SPACEMAN")?;
    w_u64(sm, 72, new_free);
    seal_block(sm);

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
    })))
}

fn expand_frontier_wave(
    wave: &[(usize, ObjectId, Vec<u8>)],
    table: InodeTable,
    workspace: &BoundWorkspace,
    objects: &dyn AuthenticatedObjects,
    can_aux: bool,
) -> Result<Option<Vec<Vec<DiscoveredEntry>>>, String> {
    if !can_aux || wave.len() < PARALLEL_DIR_MIN {
        return expand_dir_slice(wave, table, objects);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 6)
        .min(wave.len() / 2)
        .max(2);
    let chunk_sz = wave.len().div_ceil(workers);
    std::thread::scope(
        |scope| -> Result<Option<Vec<Vec<DiscoveredEntry>>>, String> {
            let mut handles = Vec::with_capacity(workers);
            for (idx, slice) in wave.chunks(chunk_sz).enumerate() {
                let h = std::thread::Builder::new()
                    .name(format!("layerfs-synth-dir-{idx}"))
                    .spawn_scoped(
                        scope,
                        move || -> Result<Option<Vec<Vec<DiscoveredEntry>>>, String> {
                            match workspace
                                .open_aux_reader()
                                .map_err(|e| format!("open aux dir reader: {e}"))?
                            {
                                Some(reader) => expand_dir_slice(slice, table, &reader),
                                None => {
                                    let op = workspace
                                        .operation()
                                        .map_err(|e| format!("open dir operation: {e}"))?;
                                    expand_dir_slice(slice, table, op.ports())
                                }
                            }
                        },
                    )
                    .map_err(|e| format!("spawn synth dir reader: {e}"))?;
                handles.push(h);
            }
            let mut merged = Vec::with_capacity(wave.len());
            let mut fallback = false;
            let mut first_err: Option<String> = None;
            for h in handles {
                match h.join() {
                    Ok(Ok(Some(part))) => merged.extend(part),
                    Ok(Ok(None)) => fallback = true,
                    Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                    Ok(Err(_)) => {}
                    Err(_) if first_err.is_none() => {
                        first_err = Some("synth dir thread panicked".to_owned())
                    }
                    Err(_) => {}
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
            if fallback {
                return Ok(None);
            }
            Ok(Some(merged))
        },
    )
}

fn expand_dir_slice(
    slice: &[(usize, ObjectId, Vec<u8>)],
    table: InodeTable,
    reader: &dyn AuthenticatedObjects,
) -> Result<Option<Vec<Vec<DiscoveredEntry>>>, String> {
    let roots: Vec<DirectoryRoot> = slice.iter().map(|&(_, r, _)| DirectoryRoot(r)).collect();
    for chunk in roots.chunks(MAXIMUM_READ_DEMANDS) {
        let _ = root_shapes(reader, chunk).map_err(|e| format!("synth dir roots: {e}"))?;
    }
    let mut dir_work = DirectoryReadWork::default();
    let mut raw: Vec<(usize, Vec<u8>, u64)> = Vec::new();
    let mut counts = vec![0usize; slice.len()];
    for (local_i, &(_, dir_root, _)) in slice.iter().enumerate() {
        let mut after: Option<Vec<u8>> = None;
        loop {
            let page = list_dir_after_bytes(
                reader,
                DirectoryRoot(dir_root),
                after.as_deref(),
                LIST_ENTRIES,
                LIST_BYTES,
                &mut dir_work,
            )
            .map_err(|e| format!("synth list dir: {e}"))?;
            if page.entries.is_empty() {
                break;
            }
            for (name, serial) in page.entries {
                let nb = name.as_str().as_bytes();
                if is_nfd_invariant_utf8(nb).is_none() {
                    return Ok(None);
                }
                raw.push((local_i, nb.to_vec(), serial));
                counts[local_i] += 1;
            }
            match page.continuation {
                Some(next) => after = Some(next.as_str().as_bytes().to_vec()),
                None => break,
            }
        }
    }
    let mut out: Vec<Vec<DiscoveredEntry>> = counts.into_iter().map(Vec::with_capacity).collect();
    let mut inode_work = InodeReadWork::default();
    let mut attr_work = AttributeReadWork::default();
    for chunk in raw.chunks(INODE_WAVE) {
        let serials: Vec<u64> = chunk.iter().map(|&(_, _, s)| s).collect();
        let values = lookup_many(reader, table, &serials, &mut inode_work)
            .map_err(|e| format!("synth values: {e}"))?;
        for ((local_i, name, serial), value) in chunk.iter().zip(values) {
            let value = value.ok_or_else(|| format!("missing inode {serial}"))?;
            let meta = portable_of(reader, value, &mut attr_work)?;
            if meta.mtime_seconds < 0 {
                return Ok(None);
            }
            out[*local_i].push(DiscoveredEntry {
                name: name.clone(),
                serial: *serial,
                value,
                meta,
            });
        }
    }
    Ok(Some(out))
}

fn portable_of(
    objects: &dyn AuthenticatedObjects,
    value: InodeValue,
    work: &mut AttributeReadWork,
) -> Result<PortableMetadata, String> {
    match value.metadata_root {
        InodeMetadata::Inline(meta) => Ok(meta),
        InodeMetadata::Root(_) => read_portable(objects, value.metadata_root, value.kind, work)
            .map_err(|e| format!("synth read portable metadata: {e}")),
    }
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
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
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
    let key = (oid | (3u64 << 60)).to_le_bytes().to_vec();
    let mut name_nul = Vec::with_capacity(name.len() + 1);
    name_nul.extend_from_slice(name);
    name_nul.push(0);

    let xf = if (mode & 0o170000) == 0o100000 && size > 0 {
        let alloc_sz = size.div_ceil(BLK_SIZE as u64) * (BLK_SIZE as u64);
        let mut ds = [0u8; 40];
        ds[0..8].copy_from_slice(&size.to_le_bytes());
        ds[8..16].copy_from_slice(&alloc_sz.to_le_bytes());
        ds[24..32].copy_from_slice(&size.to_le_bytes());
        encode_xfields(&[(4, 2, &name_nul), (8, 0x20, &ds)])
    } else {
        encode_xfields(&[(4, 2, &name_nul)])
    };

    let mut val = Vec::with_capacity(92 + xf.len());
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
    val.extend_from_slice(&xf);
    out.push((key, val));
}

fn push_drec(
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    parent_oid: u64,
    name: &[u8],
    child_oid: u64,
    dtype: u16,
    date_added: u64,
    sibling_id: Option<u64>,
) {
    let mut name_nul = Vec::with_capacity(name.len() + 1);
    name_nul.extend_from_slice(name);
    name_nul.push(0);
    let name_str = std::str::from_utf8(name).unwrap_or("");
    let len_hash = ((name_nul.len() as u32) & 0x3FF) | (apfs_utf8_name_hash(name_str) << 10);
    let mut key = Vec::with_capacity(12 + name_nul.len());
    key.extend_from_slice(&(parent_oid | (9u64 << 60)).to_le_bytes());
    key.extend_from_slice(&len_hash.to_le_bytes());
    key.extend_from_slice(&name_nul);

    let mut val = Vec::with_capacity(if sibling_id.is_some() { 34 } else { 18 });
    val.extend_from_slice(&child_oid.to_le_bytes());
    val.extend_from_slice(&date_added.to_le_bytes());
    val.extend_from_slice(&dtype.to_le_bytes());
    if let Some(sib) = sibling_id {
        let sb = sib.to_le_bytes();
        val.extend_from_slice(&encode_xfields(&[(1, 2, &sb)]));
    }
    out.push((key, val));
}

fn fsroot_key_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let ah = r_u64(a, 0);
    let bh = r_u64(b, 0);
    let mask = (1u64 << 60) - 1;
    let a_oid = ah & mask;
    let b_oid = bh & mask;
    let a_rt = ah >> 60;
    let b_rt = bh >> 60;
    (a_oid, a_rt).cmp(&(b_oid, b_rt)).then_with(|| match a_rt {
        9 => {
            let ah_h = r_u32(a, 8) >> 10;
            let bh_h = r_u32(b, 8) >> 10;
            ah_h.cmp(&bh_h).then_with(|| a[12..].cmp(&b[12..]))
        }
        8 | 5 => r_u64(a, 8).cmp(&r_u64(b, 8)),
        4 => a[10..].cmp(&b[10..]),
        _ => a[8..].cmp(&b[8..]),
    })
}
