//! Pure-Rust blank Case-Sensitive APFS (`APFSX`) sparse raw container builder
//! (16 GiB or 64 GiB at 4 KiB or 16 KiB blocks, `< 1 ms`, zero subprocesses).
use super::synth_btree::{
    align8, encode_var_node_into, push_drec, push_inode, put_u16, put_u32, put_u64,
    seal_block_slice, sort_fsroot_arena, write_btn_hdr, write_footer, write_obj_hdr, BtreeFooter,
    KvArena, VarBtreeSpec, SUBTYPE_EXTENTREF, SUBTYPE_FSROOT, SUBTYPE_OMAP,
};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::unix::fs::FileExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const XID_INIT: u64 = 2;
const OID_SPACEMAN: u64 = 0x400;
const OID_REAPER: u64 = 0x401;
const OID_VOLUME: u64 = 0x402;
const OID_FREEQ_IP: u64 = 0x403;
const OID_FSROOT: u64 = 0x404;
const OID_FREEQ_MAIN: u64 = 0x405;
const NEXT_OID_INIT: u64 = 0x406;

const APFS_OBJ_NXSB: u32 = 0x8000_0001;
const APFS_OBJ_SPACEMAN: u32 = 0x8000_0005;
const APFS_OBJ_REAPER: u32 = 0x8000_0011;
const APFS_OBJ_EPHEM_BTREE: u32 = 0x8000_0002;
const APFS_OBJ_PHYS_BTREE: u32 = 0x4000_0002;
const APFS_OBJ_CIB: u32 = 0x4000_0007;
const APFS_OBJ_OMAP: u32 = 0x4000_000b;
const APFS_OBJ_CPM: u32 = 0x4000_000c;
const APFS_OBJ_APSB: u32 = 0x0000_000d;

const SUBTYPE_FREEQ: u32 = 9;
const SUBTYPE_SNAP_META: u32 = 16;

const IP_BM_RING_LEN: u64 = 16;
const LARGE_4K_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const SM_ADDR_OFF: usize = 0x0a08;
const SM_IP_XID_OFF: usize = 0x09d8;
const SM_IP_IDX_OFF: usize = 0x09e0;
const SM_IP_FREE_NEXT_OFF: usize = 0x09e8;

/// Built blank APFSX blocks and layout metadata returned directly in RAM.
pub(super) struct BlankApfsx {
    pub(super) total_bytes: u64,
    pub(super) blocks: Vec<(u64, Vec<u8>)>,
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

/// Builds a blank Case-Sensitive APFS (`APFSX`) container in RAM with
/// checkpoint objects stamped at `ckpt_xid` and volume objects at `XID_INIT`.
pub(super) fn build_blank_apfsx(
    block_size: usize,
    total_bytes: u64,
    ckpt_xid: u64,
) -> Result<BlankApfsx, String> {
    if block_size != 4096 && block_size != 16_384 {
        return Err(format!(
            "unsupported APFSX template block size {block_size}"
        ));
    }
    let bs = block_size as u64;
    let b_per_c = bs * 8;
    if total_bytes == 0 || total_bytes % (b_per_c * bs) != 0 {
        return Err("APFSX template size must be chunk-aligned".to_owned());
    }
    let bcount = total_bytes / bs;
    let chunk_cnt = bcount / b_per_c;
    let c_per_cib = (bs - 40) / 32;
    let cibs_per_cab = (bs - 40) / 8;
    let cib_cnt = chunk_cnt.div_ceil(c_per_cib);
    if SM_ADDR_OFF + (cib_cnt as usize + 1) * 8 > block_size {
        return Err("APFSX template CIB table exceeds SPACEMAN block".to_owned());
    }

    let now_ns = now_unix_ns();
    let (c_uuid, v_uuid) = random_uuids()?;
    let (uid, gid) = (
        nix::unistd::geteuid().as_raw(),
        nix::unistd::getegid().as_raw(),
    );

    let is_large_4k = block_size == 4096 && total_bytes > LARGE_4K_THRESHOLD_BYTES;
    let (xp_desc_blks, xp_data_blks) = match (block_size, is_large_4k) {
        (16_384, _) => (28u64, 8_720u64),
        (_, true) => (280, 27_672),
        _ => (108, 10_256),
    };
    let xp_desc_base = 1u64;
    let xp_data_base = 1 + xp_desc_blks;
    let ip_bm_base = xp_data_base + xp_data_blks;
    let ip_base = ip_bm_base + IP_BM_RING_LEN;
    let ip_bcnt = 3 * (chunk_cnt + cib_cnt);
    let chunk0_res = ip_base + ip_bcnt;

    let cib_addrs: Vec<u64> = (0..cib_cnt).map(|i| ip_base + i).collect();
    let mut ip_next = cib_cnt;
    let c0_bm_pa = ip_base + ip_next;
    ip_next += 1;
    let (meta_chunk, meta_base, meta_bm_pa) = if block_size == 4096 {
        let mc = if is_large_4k { 8u64 } else { 2u64 };
        let mbm = ip_base + ip_next;
        ip_next += 1;
        (mc, mc * b_per_c, mbm)
    } else {
        (0u64, chunk0_res, c0_bm_pa)
    };

    let (
        vom_hdr_pa,
        vom_root_pa,
        extref_pa,
        snap_pa,
        fsroot_pa,
        apsb_pa,
        comap_hdr_pa,
        comap_root_pa,
    ) = (
        meta_base,
        meta_base + 1,
        meta_base + 2,
        meta_base + 3,
        meta_base + 4,
        meta_base + 5,
        meta_base + 6,
        meta_base + 7,
    );
    let meta_used = 8u64;
    let (sm_pa, reaper_pa, fq0_pa, fq1_pa) = (
        xp_data_base,
        xp_data_base + 1,
        xp_data_base + 2,
        xp_data_base + 3,
    );
    let (cpm_pa, nxsb_cp_pa) = (xp_desc_base, xp_desc_base + 1);
    let c0_used = chunk0_res + if meta_chunk == 0 { meta_used } else { 0 };
    let free_cnt = bcount - c0_used - if meta_chunk != 0 { meta_used } else { 0 };

    let mut blocks: Vec<(u64, Vec<u8>)> = Vec::with_capacity(24);
    for (pa, bits) in [(c0_bm_pa, c0_used), (ip_bm_base, ip_next)] {
        let mut bm = vec![0u8; block_size];
        set_leading_bits(&mut bm, bits as usize);
        blocks.push((pa, bm));
    }
    if meta_chunk != 0 {
        let mut mbm = vec![0u8; block_size];
        set_leading_bits(&mut mbm, meta_used as usize);
        blocks.push((meta_bm_pa, mbm));
    }

    for (ci, &cib_pa) in cib_addrs.iter().enumerate() {
        let mut cb = vec![0u8; block_size];
        write_obj_hdr(&mut cb, cib_pa, XID_INIT, APFS_OBJ_CIB, 0);
        let start_c = (ci as u64) * c_per_cib;
        let nch = c_per_cib.min(chunk_cnt - start_c);
        put_u32(&mut cb, 32, ci as u32);
        put_u32(&mut cb, 36, nch as u32);
        for j in 0..nch {
            let cidx = start_c + j;
            let off = 40 + (j as usize) * 32;
            let (avail, bm) = if cidx == 0 {
                (b_per_c - c0_used, c0_bm_pa)
            } else if cidx == meta_chunk {
                (b_per_c - meta_used, meta_bm_pa)
            } else {
                (b_per_c, 0)
            };
            put_u64(&mut cb, off, XID_INIT);
            put_u64(&mut cb, off + 8, cidx * b_per_c);
            put_u32(&mut cb, off + 16, b_per_c as u32);
            put_u32(&mut cb, off + 20, avail as u32);
            put_u64(&mut cb, off + 24, bm);
        }
        seal_block_slice(&mut cb);
        blocks.push((cib_pa, cb));
    }

    for (foid, fpa) in [(OID_FREEQ_IP, fq0_pa), (OID_FREEQ_MAIN, fq1_pa)] {
        let mut fb = vec![0u8; block_size];
        write_obj_hdr(&mut fb, foid, ckpt_xid, APFS_OBJ_EPHEM_BTREE, SUBTYPE_FREEQ);
        let toc_len = align8(((block_size - 56) / 28) * 4);
        write_btn_hdr(
            &mut fb,
            0x0007,
            0,
            0,
            toc_len as u16,
            0,
            (block_size - 96 - toc_len) as u16,
        );
        write_footer(
            &mut fb,
            &BtreeFooter {
                bt_flags: 0x0e,
                key_size: 16,
                val_size: 8,
                longest_key: 0,
                longest_val: 0,
                key_count: 0,
                node_count: 1,
            },
        );
        seal_block_slice(&mut fb);
        blocks.push((fpa, fb));
    }

    let mut rp = vec![0u8; block_size];
    write_obj_hdr(&mut rp, OID_REAPER, ckpt_xid, APFS_OBJ_REAPER, 0);
    put_u64(&mut rp, 32, 1);
    put_u32(&mut rp, 64, 1);
    put_u32(&mut rp, 108, (block_size - 112) as u32);
    seal_block_slice(&mut rp);
    blocks.push((reaper_pa, rp));

    let mut sm = vec![0u8; block_size];
    write_obj_hdr(&mut sm, OID_SPACEMAN, ckpt_xid, APFS_OBJ_SPACEMAN, 0);
    put_u32(&mut sm, 32, block_size as u32);
    put_u32(&mut sm, 36, b_per_c as u32);
    put_u32(&mut sm, 40, c_per_cib as u32);
    put_u32(&mut sm, 44, cibs_per_cab as u32);
    put_u64(&mut sm, 48, bcount);
    put_u64(&mut sm, 56, chunk_cnt);
    put_u32(&mut sm, 64, cib_cnt as u32);
    put_u64(&mut sm, 72, free_cnt);
    put_u64(&mut sm, 80, SM_ADDR_OFF as u64);
    put_u64(&mut sm, 0x80, (SM_ADDR_OFF + cib_addrs.len() * 8) as u64);
    put_u32(&mut sm, 144, u32::from(is_large_4k));
    put_u32(&mut sm, 148, 16);
    put_u64(&mut sm, 152, ip_bcnt);
    put_u32(&mut sm, 160, 1);
    put_u32(&mut sm, 164, IP_BM_RING_LEN as u32);
    put_u64(&mut sm, 168, ip_bm_base);
    put_u64(&mut sm, 176, ip_base);
    put_u64(&mut sm, 208, OID_FREEQ_IP);
    put_u64(&mut sm, 224, if is_large_4k { 3 } else { 1 });
    put_u64(&mut sm, 248, OID_FREEQ_MAIN);
    put_u64(&mut sm, 264, if block_size == 4096 { 512 } else { 128 });
    put_u16(&mut sm, 320, 1);
    put_u16(&mut sm, 322, 15);
    put_u32(&mut sm, 324, SM_IP_XID_OFF as u32);
    put_u32(&mut sm, 328, SM_IP_IDX_OFF as u32);
    put_u32(&mut sm, 332, SM_IP_FREE_NEXT_OFF as u32);
    put_u32(&mut sm, 336, u32::from(is_large_4k));
    put_u32(&mut sm, 340, SM_IP_XID_OFF as u32);
    if is_large_4k {
        for z in 0..4usize {
            put_u64(&mut sm, 0x0158 + z * 0x88 + 0x80, (z + 1) as u64);
        }
    }
    put_u64(&mut sm, SM_IP_XID_OFF, XID_INIT);
    put_u16(&mut sm, SM_IP_IDX_OFF, 0);
    put_u16(&mut sm, SM_IP_FREE_NEXT_OFF, 0xFFFF);
    for k in 1u16..15 {
        put_u16(&mut sm, SM_IP_FREE_NEXT_OFF + (k as usize) * 2, k + 1);
    }
    put_u16(&mut sm, SM_IP_FREE_NEXT_OFF + 15 * 2, 0xFFFF);
    for (i, &ca) in cib_addrs.iter().enumerate() {
        put_u64(&mut sm, SM_ADDR_OFF + i * 8, ca);
    }
    seal_block_slice(&mut sm);
    blocks.push((sm_pa, sm));

    push_single_omap(
        &mut blocks,
        block_size,
        (vom_hdr_pa, vom_root_pa, 0),
        (OID_FSROOT, fsroot_pa),
    );
    push_single_omap(
        &mut blocks,
        block_size,
        (comap_hdr_pa, comap_root_pa, 1),
        (OID_VOLUME, apsb_pa),
    );

    for (pa, sub) in [(extref_pa, SUBTYPE_EXTENTREF), (snap_pa, SUBTYPE_SNAP_META)] {
        let mut b = vec![0u8; block_size];
        write_obj_hdr(&mut b, pa, XID_INIT, APFS_OBJ_PHYS_BTREE, sub);
        write_btn_hdr(&mut b, 0x0003, 0, 0, 64, 0, (block_size - 160) as u16);
        write_footer(
            &mut b,
            &BtreeFooter {
                bt_flags: 0x52,
                key_size: 0,
                val_size: 0,
                longest_key: 0,
                longest_val: 0,
                key_count: 0,
                node_count: 1,
            },
        );
        seal_block_slice(&mut b);
        blocks.push((pa, b));
    }

    blocks.push((fsroot_pa, build_empty_fsroot(block_size, now_ns, uid, gid)?));
    blocks.push((
        apsb_pa,
        build_apsb(
            block_size,
            (vom_hdr_pa, extref_pa, snap_pa),
            now_ns,
            &v_uuid,
        ),
    ));

    let mut cpm = vec![0u8; block_size];
    write_obj_hdr(&mut cpm, cpm_pa, ckpt_xid, APFS_OBJ_CPM, 0);
    put_u32(&mut cpm, 32, 1);
    put_u32(&mut cpm, 36, 4);
    for (i, &(ot, st, oid, pa)) in [
        (APFS_OBJ_SPACEMAN, 0, OID_SPACEMAN, sm_pa),
        (APFS_OBJ_REAPER, 0, OID_REAPER, reaper_pa),
        (APFS_OBJ_EPHEM_BTREE, SUBTYPE_FREEQ, OID_FREEQ_IP, fq0_pa),
        (APFS_OBJ_EPHEM_BTREE, SUBTYPE_FREEQ, OID_FREEQ_MAIN, fq1_pa),
    ]
    .iter()
    .enumerate()
    {
        let off = 40 + i * 40;
        put_u32(&mut cpm, off, ot);
        put_u32(&mut cpm, off + 4, st);
        put_u32(&mut cpm, off + 8, block_size as u32);
        put_u64(&mut cpm, off + 24, oid);
        put_u64(&mut cpm, off + 32, pa);
    }
    seal_block_slice(&mut cpm);
    blocks.push((cpm_pa, cpm));

    let max_fs = (total_bytes / (512 * 1024 * 1024)).clamp(1, 100) as u32;
    let nxsb = build_nxsb(
        block_size,
        ckpt_xid,
        bcount,
        max_fs,
        &c_uuid,
        (xp_desc_blks, xp_data_blks, xp_desc_base, xp_data_base),
        comap_hdr_pa,
    );
    blocks.push((nxsb_cp_pa, nxsb.clone()));
    blocks.push((0, nxsb));
    blocks.sort_unstable_by_key(|(idx, _)| *idx);

    Ok(BlankApfsx {
        total_bytes,
        blocks,
        xid: XID_INIT,
        nx_next_oid_start: NEXT_OID_INIT,
        nxsb_cp_paddr: nxsb_cp_pa,
        sm_paddr: sm_pa,
        sm_free_count: free_cnt,
        sm_ip_base: ip_base,
        sm_ip_block_count: ip_bcnt,
        sm_ip_bm_paddr: ip_bm_base,
        next_ip_off: ip_next,
        chunks_per_cib: c_per_cib,
        total_chunks: chunk_cnt,
        cib_addrs,
        meta_chunk,
        meta_bm_paddr: meta_bm_pa,
        meta_alloc_start: meta_base + meta_used,
        meta_kept_used: meta_used - 3,
        freed_meta_paddrs: vec![vom_root_pa, fsroot_pa, extref_pa],
        vom_hdr_paddr: vom_hdr_pa,
        apsb_paddr: apsb_pa,
        snap_paddr: snap_pa,
    })
}

/// Writes a blank Case-Sensitive APFS (`APFSX`) sparse raw image to `dst`.
pub fn write_blank_apfsx_template(
    dst: &Path,
    block_size: usize,
    total_bytes: u64,
) -> Result<(), String> {
    let blank = build_blank_apfsx(block_size, total_bytes, XID_INIT)?;
    let bs = block_size as u64;
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dst)
        .map_err(|e| format!("create blank apfs template: {e}"))?;
    file.set_len(total_bytes)
        .map_err(|e| format!("size blank apfs template: {e}"))?;
    for (blk_idx, data) in &blank.blocks {
        file.write_all_at(data, blk_idx * bs)
            .map_err(|e| format!("write blank apfs block {blk_idx}: {e}"))?;
    }
    Ok(())
}

fn push_single_omap(
    blocks: &mut Vec<(u64, Vec<u8>)>,
    bs: usize,
    (hdr_pa, root_pa, hdr_flags): (u64, u64, u32),
    (key_oid, val_pa): (u64, u64),
) {
    let mut hdr = vec![0u8; bs];
    write_obj_hdr(&mut hdr, hdr_pa, XID_INIT, APFS_OBJ_OMAP, 0);
    put_u32(&mut hdr, 32, hdr_flags);
    put_u32(&mut hdr, 40, APFS_OBJ_PHYS_BTREE);
    put_u32(&mut hdr, 44, APFS_OBJ_PHYS_BTREE);
    put_u64(&mut hdr, 48, root_pa);
    seal_block_slice(&mut hdr);
    blocks.push((hdr_pa, hdr));

    let mut rt = vec![0u8; bs];
    write_obj_hdr(
        &mut rt,
        root_pa,
        XID_INIT,
        APFS_OBJ_PHYS_BTREE,
        SUBTYPE_OMAP,
    );
    let end_off = bs - 40;
    let toc_len = align8(((bs - 56) / 36) * 4);
    let kbase = 56 + toc_len;
    put_u16(&mut rt, 56, 0);
    put_u16(&mut rt, 58, 16);
    put_u64(&mut rt, kbase, key_oid);
    put_u64(&mut rt, kbase + 8, XID_INIT);
    put_u32(&mut rt, end_off - 12, bs as u32);
    put_u64(&mut rt, end_off - 8, val_pa);
    write_btn_hdr(
        &mut rt,
        0x0007,
        0,
        1,
        toc_len as u16,
        16,
        (end_off - kbase - 32) as u16,
    );
    write_footer(
        &mut rt,
        &BtreeFooter {
            bt_flags: 0x12,
            key_size: 16,
            val_size: 16,
            longest_key: 16,
            longest_val: 16,
            key_count: 1,
            node_count: 1,
        },
    );
    seal_block_slice(&mut rt);
    blocks.push((root_pa, rt));
}

fn build_empty_fsroot(bs: usize, now_ns: u64, uid: u32, gid: u32) -> Result<Vec<u8>, String> {
    let mut arena = KvArena::with_capacity(4, 384);
    push_drec(&mut arena, 1, b"private-dir", 3, 4, now_ns, None);
    push_drec(&mut arena, 1, b"root", 2, 4, now_ns, None);
    push_inode(
        &mut arena, 2, 1, b"root", 0o040755, 0, 0, now_ns, now_ns, uid, gid, 0,
    );
    push_inode(
        &mut arena,
        3,
        1,
        b"private-dir",
        0o040744,
        0,
        0,
        now_ns,
        now_ns,
        0,
        0,
        0,
    );
    sort_fsroot_arena(&mut arena);
    let longest_key = arena
        .recs
        .iter()
        .map(|r| u32::from(r.k_len))
        .max()
        .unwrap_or(0);
    let longest_val = arena
        .recs
        .iter()
        .map(|r| u32::from(r.v_len))
        .max()
        .unwrap_or(0);
    let mut blk = vec![0u8; bs];
    let spec = VarBtreeSpec {
        xid: XID_INIT,
        subtype: SUBTYPE_FSROOT,
        bt_flags: 0x42,
        is_virtual: true,
    };
    encode_var_node_into(
        &mut blk,
        &spec,
        OID_FSROOT,
        0,
        true,
        &arena,
        &arena.recs,
        Some(BtreeFooter {
            bt_flags: 0x42,
            key_size: 0,
            val_size: 0,
            longest_key,
            longest_val,
            key_count: arena.recs.len() as u64,
            node_count: 1,
        }),
    )?;
    Ok(blk)
}

fn build_apsb(
    bs: usize,
    (vom_hdr_pa, extref_pa, snap_pa): (u64, u64, u64),
    now_ns: u64,
    v_uuid: &[u8; 16],
) -> Vec<u8> {
    let mut ap = vec![0u8; bs];
    write_obj_hdr(&mut ap, OID_VOLUME, XID_INIT, APFS_OBJ_APSB, 0);
    ap[32..36].copy_from_slice(b"APSB");
    put_u64(&mut ap, 40, 2);
    put_u64(&mut ap, 56, 8);
    put_u64(&mut ap, 88, 5);
    put_u64(&mut ap, 96, 5);
    const META_AND_TREES: [u8; 24] = [
        0x06, 0x00, 0x00, 0x00, 0x83, 0x00, 0x42, 0x1a, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x40, 0x02, 0x00, 0x00, 0x40,
    ];
    ap[104..128].copy_from_slice(&META_AND_TREES);
    put_u64(&mut ap, 128, vom_hdr_pa);
    put_u64(&mut ap, 136, OID_FSROOT);
    put_u64(&mut ap, 144, extref_pa);
    put_u64(&mut ap, 152, snap_pa);
    put_u64(&mut ap, 176, 16);
    ap[240..256].copy_from_slice(v_uuid);
    put_u64(&mut ap, 256, now_ns);
    put_u64(&mut ap, 264, 1);
    ap[272..285].copy_from_slice(b"layerfs-synth");
    put_u64(&mut ap, 304, now_ns);
    put_u64(&mut ap, 312, XID_INIT);
    ap[704..711].copy_from_slice(b"LayerFS");
    put_u64(&mut ap, 0x3c0, 3);
    put_u32(&mut ap, 0x410, APFS_OBJ_PHYS_BTREE);
    put_u32(&mut ap, 0x414, APFS_OBJ_PHYS_BTREE);
    put_u64(&mut ap, 0x420, 2);
    put_u32(&mut ap, 0x428, 16);
    put_u32(&mut ap, 0x42c, 2);
    put_u64(&mut ap, 0x450, 2);
    put_u64(&mut ap, 0x460, 2);
    put_u64(&mut ap, 0x468, 12);
    seal_block_slice(&mut ap);
    ap
}

fn build_nxsb(
    bs: usize,
    ckpt_xid: u64,
    bcount: u64,
    max_fs: u32,
    c_uuid: &[u8; 16],
    (xp_desc_blks, xp_data_blks, xp_desc_base, xp_data_base): (u64, u64, u64, u64),
    comap_hdr_pa: u64,
) -> Vec<u8> {
    let mut nb = vec![0u8; bs];
    write_obj_hdr(&mut nb, 1, ckpt_xid, APFS_OBJ_NXSB, 0);
    nb[32..36].copy_from_slice(b"NXSB");
    put_u32(&mut nb, 36, bs as u32);
    put_u64(&mut nb, 40, bcount);
    put_u64(&mut nb, 64, 2);
    nb[72..88].copy_from_slice(c_uuid);
    put_u64(&mut nb, 88, NEXT_OID_INIT);
    put_u64(&mut nb, 96, ckpt_xid + 1);
    put_u32(&mut nb, 104, xp_desc_blks as u32);
    put_u32(&mut nb, 108, xp_data_blks as u32);
    put_u64(&mut nb, 112, xp_desc_base);
    put_u64(&mut nb, 120, xp_data_base);
    put_u32(&mut nb, 128, 2);
    put_u32(&mut nb, 132, 4);
    put_u32(&mut nb, 140, 2);
    put_u32(&mut nb, 148, 4);
    put_u64(&mut nb, 152, OID_SPACEMAN);
    put_u64(&mut nb, 160, comap_hdr_pa);
    put_u64(&mut nb, 168, OID_REAPER);
    put_u32(&mut nb, 180, max_fs);
    put_u64(&mut nb, 184, OID_VOLUME);
    put_u64(&mut nb, 0x3d8, if bs == 4096 { 0x19 } else { 0x18 });
    put_u64(&mut nb, 0x520, 0x0000_0008_0004_0001);
    put_u64(&mut nb, 0x568, 0x000b_ae74_b3df_1c40);
    seal_block_slice(&mut nb);
    nb
}

pub(super) fn set_leading_bits(bm: &mut [u8], bits: usize) {
    let full = bits / 8;
    bm[..full].fill(0xFF);
    let rem = bits % 8;
    if rem > 0 {
        bm[full] = (1u8 << rem) - 1;
    }
}

fn now_unix_ns() -> u64 {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    d.as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(d.subsec_nanos()))
}

fn random_uuids() -> Result<([u8; 16], [u8; 16]), String> {
    let mut raw = [0u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .map_err(|e| format!("read /dev/urandom for apfs uuid: {e}"))?;
    let mut c: [u8; 16] = raw[0..16].try_into().unwrap();
    let mut v: [u8; 16] = raw[16..32].try_into().unwrap();
    for u in [&mut c, &mut v] {
        u[6] = (u[6] & 0x0f) | 0x40;
        u[8] = (u[8] & 0x3f) | 0x80;
    }
    Ok((c, v))
}
