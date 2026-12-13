//! Pure-Rust blank Case-Sensitive APFS (`APFSX`) sparse raw container
//! synthesizer.
//!
//! Writes a valid empty single-volume APFSX container (16 GiB at 16 KiB or
//! 4 KiB blocks, or 64 GiB at 4 KiB blocks) directly as a sparse file in
//! `< 1 ms` with fresh random UUIDs, zero `DiskImages2` attach, zero
//! `/sbin/newfs_apfs` subprocesses, and zero `diskarbitrationd` ejects.
use super::synth_btree::{align8, apfs_utf8_name_hash, encode_xfields, seal_block_slice};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::unix::fs::FileExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const XID_INIT: u64 = 2;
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
const APFS_OBJ_VIRT_BTREE: u32 = 0x0000_0002;
const APFS_OBJ_APSB: u32 = 0x0000_000d;

const SUBTYPE_FREEQ: u32 = 9;
const SUBTYPE_OMAP: u32 = 11;
const SUBTYPE_FSROOT: u32 = 14;
const SUBTYPE_EXTENTREF: u32 = 15;
const SUBTYPE_SNAP_META: u32 = 16;

const IP_BM_RING_LEN: u64 = 16;
const LARGE_4K_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const SM_FLAG_VERSIONED: u32 = 1;
const SM_DATAZONE_OFF: usize = 0x0158;
const SM_DATAZONE_STRIDE: usize = 0x88;
const SM_DATAZONE_ID_OFF: usize = 0x80;
const SM_ADDR_OFF: usize = 0x0a08;
const SM_IP_XID_OFF: usize = 0x09d8;
const SM_IP_IDX_OFF: usize = 0x09e0;
const SM_IP_FREE_NEXT_OFF: usize = 0x09e8;

/// Writes a blank Case-Sensitive APFS (`APFSX`) sparse raw image of
/// `total_bytes` capacity and `block_size` (4096 or 16384) to `dst`.
pub fn write_blank_apfsx_template(
    dst: &Path,
    block_size: usize,
    total_bytes: u64,
) -> Result<(), String> {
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
    let uid = nix::unistd::geteuid().as_raw();
    let gid = nix::unistd::getegid().as_raw();

    let is_large_4k = block_size == 4096 && total_bytes > LARGE_4K_THRESHOLD_BYTES;
    let (xp_desc_blks, xp_data_blks): (u64, u64) = if block_size == 16_384 {
        (28, 8_720)
    } else if is_large_4k {
        (280, 27_672)
    } else {
        (108, 10_256)
    };
    let xp_desc_base = 1u64;
    let xp_data_base = 1 + xp_desc_blks;
    let ip_bm_base = xp_data_base + xp_data_blks;
    let ip_base = ip_bm_base + IP_BM_RING_LEN;
    let ip_bcnt = 3 * (chunk_cnt + cib_cnt);
    let chunk0_res = ip_base + ip_bcnt;

    let mut ip_next = 0u64;
    let mut cib_addrs = Vec::with_capacity(cib_cnt as usize);
    for _ in 0..cib_cnt {
        cib_addrs.push(ip_base + ip_next);
        ip_next += 1;
    }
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

    let vom_hdr_pa = meta_base;
    let vom_root_pa = meta_base + 1;
    let extref_pa = meta_base + 2;
    let snap_pa = meta_base + 3;
    let fsroot_pa = meta_base + 4;
    let apsb_pa = meta_base + 5;
    let comap_hdr_pa = meta_base + 6;
    let comap_root_pa = meta_base + 7;
    let meta_used = 8u64;

    let sm_pa = xp_data_base;
    let reaper_pa = xp_data_base + 1;
    let fq0_pa = xp_data_base + 2;
    let fq1_pa = xp_data_base + 3;
    let cpm_pa = xp_desc_base;
    let nxsb_cp_pa = xp_desc_base + 1;

    let c0_used = chunk0_res + if meta_chunk == 0 { meta_used } else { 0 };
    let free_cnt = bcount - c0_used - if meta_chunk != 0 { meta_used } else { 0 };

    let mut blocks: Vec<(u64, Vec<u8>)> = Vec::with_capacity(24);

    // 1. Chunk bitmaps and active IP bitmap.
    let mut c0_bm = vec![0u8; block_size];
    set_leading_bits(&mut c0_bm, c0_used as usize);
    blocks.push((c0_bm_pa, c0_bm));

    if meta_chunk != 0 {
        let mut mbm = vec![0u8; block_size];
        set_leading_bits(&mut mbm, meta_used as usize);
        blocks.push((meta_bm_pa, mbm));
    }

    let mut ip_bm = vec![0u8; block_size];
    set_leading_bits(&mut ip_bm, ip_next as usize);
    blocks.push((ip_bm_base, ip_bm));

    // 2. Chunk-info blocks (CIBs).
    for (ci, &cib_pa) in cib_addrs.iter().enumerate() {
        let mut cb = vec![0u8; block_size];
        write_obj(&mut cb, cib_pa, XID_INIT, APFS_OBJ_CIB, 0);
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

    // 3. Empty ephemeral free-queue B-trees (IP & MAIN).
    for (foid, fpa) in [(OID_FREEQ_IP, fq0_pa), (OID_FREEQ_MAIN, fq1_pa)] {
        let mut fb = vec![0u8; block_size];
        write_obj(&mut fb, foid, XID_INIT, APFS_OBJ_EPHEM_BTREE, SUBTYPE_FREEQ);
        let toc_len = align8(((block_size - 56) / 28) * 4);
        let end_off = block_size - 40;
        let avail = end_off - 56 - toc_len;
        write_btn_hdr(&mut fb, 0x0007, 0, toc_len as u16, 0, avail as u16);
        write_footer(
            &mut fb,
            end_off,
            0x0e,
            block_size as u32,
            (16, 8),
            (0, 0),
            0,
        );
        seal_block_slice(&mut fb);
        blocks.push((fpa, fb));
    }

    // 4. Container reaper.
    let mut rp = vec![0u8; block_size];
    write_obj(&mut rp, OID_REAPER, XID_INIT, APFS_OBJ_REAPER, 0);
    put_u64(&mut rp, 32, 1);
    put_u32(&mut rp, 64, 1);
    put_u32(&mut rp, 108, (block_size - 112) as u32);
    seal_block_slice(&mut rp);
    blocks.push((reaper_pa, rp));

    // 5. Space manager (`SPACEMAN`).
    let mut sm = vec![0u8; block_size];
    write_obj(&mut sm, OID_SPACEMAN, XID_INIT, APFS_OBJ_SPACEMAN, 0);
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
    put_u32(
        &mut sm,
        144,
        if is_large_4k { SM_FLAG_VERSIONED } else { 0 },
    );
    put_u32(&mut sm, 148, 16); // sm_ip_bm_tx_multiplier
    put_u64(&mut sm, 152, ip_bcnt);
    put_u32(&mut sm, 160, 1); // sm_ip_bm_size_in_blocks
    put_u32(&mut sm, 164, IP_BM_RING_LEN as u32);
    put_u64(&mut sm, 168, ip_bm_base);
    put_u64(&mut sm, 176, ip_base);
    put_u64(&mut sm, 208, OID_FREEQ_IP);
    put_u64(&mut sm, 224, if is_large_4k { 3 } else { 1 });
    put_u64(&mut sm, 248, OID_FREEQ_MAIN);
    put_u64(&mut sm, 264, if block_size == 4096 { 512 } else { 128 });
    put_u16(&mut sm, 320, 1); // sm_ip_bm_free_head
    put_u16(&mut sm, 322, 15); // sm_ip_bm_free_tail
    put_u32(&mut sm, 324, SM_IP_XID_OFF as u32);
    put_u32(&mut sm, 328, SM_IP_IDX_OFF as u32);
    put_u32(&mut sm, 332, SM_IP_FREE_NEXT_OFF as u32);
    put_u32(&mut sm, 336, if is_large_4k { 1 } else { 0 });
    put_u32(&mut sm, 340, SM_IP_XID_OFF as u32);
    if is_large_4k {
        for z in 0..4usize {
            let off = SM_DATAZONE_OFF + z * SM_DATAZONE_STRIDE + SM_DATAZONE_ID_OFF;
            put_u64(&mut sm, off, (z + 1) as u64);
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

    // 6. Volume OMAP & Container OMAP (single-entry leaf roots).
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

    // 7. Empty EXTENTREF and SNAP_META root leaf B-trees.
    for (pa, sub) in [(extref_pa, SUBTYPE_EXTENTREF), (snap_pa, SUBTYPE_SNAP_META)] {
        let mut b = vec![0u8; block_size];
        write_obj(&mut b, pa, XID_INIT, APFS_OBJ_PHYS_BTREE, sub);
        let end_off = block_size - 40;
        write_btn_hdr(&mut b, 0x0003, 0, 64, 0, (end_off - 120) as u16);
        write_footer(&mut b, end_off, 0x52, block_size as u32, (0, 0), (0, 0), 0);
        seal_block_slice(&mut b);
        blocks.push((pa, b));
    }

    // 8. Empty FSROOT (virtual OID 0x404) with root(2) and private-dir(3).
    blocks.push((fsroot_pa, build_empty_fsroot(block_size, now_ns, uid, gid)));

    // 9. APFS Volume Superblock (`APSB`, virtual OID 0x402, Case-Sensitive).
    blocks.push((
        apsb_pa,
        build_apsb(
            block_size,
            (vom_hdr_pa, extref_pa, snap_pa),
            now_ns,
            &v_uuid,
        ),
    ));

    // 10. Checkpoint Map (`CPM`) + Container Superblock (`NXSB` at blk 0 & copy).
    let mut cpm = vec![0u8; block_size];
    write_obj(&mut cpm, cpm_pa, XID_INIT, APFS_OBJ_CPM, 0);
    put_u32(&mut cpm, 32, 1); // CHECKPOINT_MAP_LAST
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
        bcount,
        max_fs,
        &c_uuid,
        (xp_desc_blks, xp_data_blks, xp_desc_base, xp_data_base),
        comap_hdr_pa,
    );
    blocks.push((nxsb_cp_pa, nxsb.clone()));
    blocks.push((0, nxsb));

    blocks.sort_unstable_by_key(|(idx, _)| *idx);
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dst)
        .map_err(|e| format!("create blank apfs template: {e}"))?;
    file.set_len(total_bytes)
        .map_err(|e| format!("size blank apfs template: {e}"))?;
    for (blk_idx, data) in &blocks {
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
    write_obj(&mut hdr, hdr_pa, XID_INIT, APFS_OBJ_OMAP, 0);
    put_u32(&mut hdr, 32, hdr_flags);
    put_u32(&mut hdr, 40, APFS_OBJ_PHYS_BTREE);
    put_u32(&mut hdr, 44, APFS_OBJ_PHYS_BTREE);
    put_u64(&mut hdr, 48, root_pa);
    seal_block_slice(&mut hdr);
    blocks.push((hdr_pa, hdr));

    let mut rt = vec![0u8; bs];
    write_obj(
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
    put_u32(&mut rt, end_off - 16, 0);
    put_u32(&mut rt, end_off - 12, bs as u32);
    put_u64(&mut rt, end_off - 8, val_pa);
    write_btn_hdr(
        &mut rt,
        0x0007,
        1,
        toc_len as u16,
        16,
        (end_off - kbase - 32) as u16,
    );
    write_footer(&mut rt, end_off, 0x12, bs as u32, (16, 16), (16, 16), 1);
    seal_block_slice(&mut rt);
    blocks.push((root_pa, rt));
}

fn build_empty_fsroot(bs: usize, now_ns: u64, uid: u32, gid: u32) -> Vec<u8> {
    let drec = |parent: u64, name: &str, child: u64| -> (Vec<u8>, Vec<u8>) {
        let nb = name.as_bytes();
        let h = apfs_utf8_name_hash(name);
        let len_hash = ((nb.len() + 1) as u32) | (h << 10);
        let mut k = Vec::with_capacity(12 + nb.len() + 1);
        k.extend_from_slice(&(parent | (9u64 << 60)).to_le_bytes());
        k.extend_from_slice(&len_hash.to_le_bytes());
        k.extend_from_slice(nb);
        k.push(0);
        let mut v = Vec::with_capacity(18);
        v.extend_from_slice(&child.to_le_bytes());
        v.extend_from_slice(&now_ns.to_le_bytes());
        v.extend_from_slice(&4u16.to_le_bytes());
        (k, v)
    };
    let inode =
        |ino: u64, parent: u64, name: &str, mode: u16, u: u32, g: u32| -> (Vec<u8>, Vec<u8>) {
            let k = (ino | (3u64 << 60)).to_le_bytes().to_vec();
            let mut nb = name.as_bytes().to_vec();
            nb.push(0);
            let xf = encode_xfields(&[(4, 2, &nb)]);
            let mut v = Vec::with_capacity(92 + xf.len());
            v.extend_from_slice(&parent.to_le_bytes());
            v.extend_from_slice(&ino.to_le_bytes());
            for _ in 0..4 {
                v.extend_from_slice(&now_ns.to_le_bytes());
            }
            v.extend_from_slice(&0x8000u64.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes()); // nchildren
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&u.to_le_bytes());
            v.extend_from_slice(&g.to_le_bytes());
            v.extend_from_slice(&mode.to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend_from_slice(&0u64.to_le_bytes());
            v.extend_from_slice(&xf);
            (k, v)
        };
    // Sorted order for obj_id=1 DRECs: hash("private-dir") < hash("root")? Sort cleanly!
    let mut recs = [
        drec(1, "private-dir", 3),
        drec(1, "root", 2),
        inode(2, 1, "root", 0o040755, uid, gid),
        inode(3, 1, "private-dir", 0o040744, 0, 0),
    ];
    recs.sort_by(|(a, _), (b, _)| {
        let ra = u64::from_le_bytes(a[0..8].try_into().unwrap());
        let rb = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let oa = ra & ((1u64 << 60) - 1);
        let ob = rb & ((1u64 << 60) - 1);
        let ta = ra >> 60;
        let tb = rb >> 60;
        oa.cmp(&ob).then_with(|| ta.cmp(&tb)).then_with(|| {
            if ta == 9 {
                let ha = u32::from_le_bytes(a[8..12].try_into().unwrap()) >> 10;
                let hb = u32::from_le_bytes(b[8..12].try_into().unwrap()) >> 10;
                ha.cmp(&hb).then_with(|| a[12..].cmp(&b[12..]))
            } else {
                a[8..].cmp(&b[8..])
            }
        })
    });

    let mut blk = vec![0u8; bs];
    write_obj(
        &mut blk,
        OID_FSROOT,
        XID_INIT,
        APFS_OBJ_VIRT_BTREE,
        SUBTYPE_FSROOT,
    );
    let end_off = bs - 40;
    let kbase = 56 + 64;
    let avail = end_off - kbase;
    let (mut kp, mut vp, mut lk, mut lv) = (0usize, 0usize, 0u32, 0u32);
    for (i, (k, v)) in recs.iter().enumerate() {
        lk = lk.max(k.len() as u32);
        lv = lv.max(v.len() as u32);
        vp += v.len();
        let toc = 56 + i * 8;
        put_u16(&mut blk, toc, kp as u16);
        put_u16(&mut blk, toc + 2, k.len() as u16);
        put_u16(&mut blk, toc + 4, vp as u16);
        put_u16(&mut blk, toc + 6, v.len() as u16);
        blk[kbase + kp..kbase + kp + k.len()].copy_from_slice(k);
        blk[end_off - vp..end_off - vp + v.len()].copy_from_slice(v);
        kp += k.len();
    }
    write_btn_hdr(
        &mut blk,
        0x0003,
        recs.len() as u32,
        64,
        kp as u16,
        (avail - kp - vp) as u16,
    );
    write_footer(
        &mut blk,
        end_off,
        0x42,
        bs as u32,
        (0, 0),
        (lk, lv),
        recs.len() as u64,
    );
    seal_block_slice(&mut blk);
    blk
}

fn build_apsb(
    bs: usize,
    (vom_hdr_pa, extref_pa, snap_pa): (u64, u64, u64),
    now_ns: u64,
    v_uuid: &[u8; 16],
) -> Vec<u8> {
    let mut ap = vec![0u8; bs];
    write_obj(&mut ap, OID_VOLUME, XID_INIT, APFS_OBJ_APSB, 0);
    ap[32..36].copy_from_slice(b"APSB");
    put_u64(&mut ap, 40, 2); // APFS_FEATURE_HARDLINK_MAP_RECORDS
    put_u64(&mut ap, 56, 8); // APFS_INCOMPAT_CASE_SENSITIVE
    put_u64(&mut ap, 88, 5); // fs_alloc_count
    put_u64(&mut ap, 96, 5); // fs_total_blocks_alloced
                             // Wrapped default unencrypted meta_crypto + tree types (exact Apple layout).
    const META_AND_TREES: [u8; 24] = [
        0x06, 0x00, 0x00, 0x00, 0x83, 0x00, 0x42, 0x1a, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x40, 0x02, 0x00, 0x00, 0x40,
    ];
    ap[104..128].copy_from_slice(&META_AND_TREES);
    put_u64(&mut ap, 128, vom_hdr_pa);
    put_u64(&mut ap, 136, OID_FSROOT);
    put_u64(&mut ap, 144, extref_pa);
    put_u64(&mut ap, 152, snap_pa);
    put_u64(&mut ap, 176, 16); // next_obj_id
    ap[240..256].copy_from_slice(v_uuid);
    put_u64(&mut ap, 256, now_ns);
    put_u64(&mut ap, 264, 1); // APFS_FS_UNENCRYPTED
    let fmt_id = b"layerfs-synth";
    ap[272..272 + fmt_id.len()].copy_from_slice(fmt_id);
    put_u64(&mut ap, 304, now_ns);
    put_u64(&mut ap, 312, XID_INIT);
    ap[704..711].copy_from_slice(b"LayerFS");
    put_u64(&mut ap, 0x3c0, 3); // next_doc_id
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
    bcount: u64,
    max_fs: u32,
    c_uuid: &[u8; 16],
    (xp_desc_blks, xp_data_blks, xp_desc_base, xp_data_base): (u64, u64, u64, u64),
    comap_hdr_pa: u64,
) -> Vec<u8> {
    let mut nb = vec![0u8; bs];
    write_obj(&mut nb, 1, XID_INIT, APFS_OBJ_NXSB, 0);
    nb[32..36].copy_from_slice(b"NXSB");
    put_u32(&mut nb, 36, bs as u32);
    put_u64(&mut nb, 40, bcount);
    put_u64(&mut nb, 64, 2); // NX_INCOMPAT_VERSION2
    nb[72..88].copy_from_slice(c_uuid);
    put_u64(&mut nb, 88, NEXT_OID_INIT);
    put_u64(&mut nb, 96, XID_INIT + 1);
    put_u32(&mut nb, 104, xp_desc_blks as u32);
    put_u32(&mut nb, 108, xp_data_blks as u32);
    put_u64(&mut nb, 112, xp_desc_base);
    put_u64(&mut nb, 120, xp_data_base);
    put_u32(&mut nb, 128, 2); // xp_desc_next
    put_u32(&mut nb, 132, 4); // xp_data_next
    put_u32(&mut nb, 136, 0); // xp_desc_index
    put_u32(&mut nb, 140, 2); // xp_desc_len
    put_u32(&mut nb, 144, 0); // xp_data_index
    put_u32(&mut nb, 148, 4); // xp_data_len
    put_u64(&mut nb, 152, OID_SPACEMAN);
    put_u64(&mut nb, 160, comap_hdr_pa);
    put_u64(&mut nb, 168, OID_REAPER);
    put_u32(&mut nb, 180, max_fs); // max_file_systems
    put_u64(&mut nb, 184, OID_VOLUME);
    put_u64(&mut nb, 0x3d8, if bs == 4096 { 0x19 } else { 0x18 });
    put_u64(&mut nb, 0x520, 0x0000_0008_0004_0001); // nx_ephemeral_info[0]
    put_u64(&mut nb, 0x568, 0x000b_ae74_b3df_1c40);
    seal_block_slice(&mut nb);
    nb
}

fn write_obj(b: &mut [u8], oid: u64, xid: u64, otype: u32, subtype: u32) {
    put_u64(b, 8, oid);
    put_u64(b, 16, xid);
    put_u32(b, 24, otype);
    put_u32(b, 28, subtype);
}

fn write_btn_hdr(b: &mut [u8], flags: u16, nkeys: u32, toc_len: u16, free_off: u16, free_len: u16) {
    put_u16(b, 32, flags);
    put_u16(b, 34, 0);
    put_u32(b, 36, nkeys);
    put_u16(b, 40, 0);
    put_u16(b, 42, toc_len);
    put_u16(b, 44, free_off);
    put_u16(b, 46, free_len);
    put_u16(b, 48, 0xFFFF);
    put_u16(b, 50, 0);
    put_u16(b, 52, 0xFFFF);
    put_u16(b, 54, 0);
}

fn write_footer(
    b: &mut [u8],
    off: usize,
    bt_flags: u32,
    node_size: u32,
    (key_sz, val_sz): (u32, u32),
    (longest_k, longest_v): (u32, u32),
    key_count: u64,
) {
    put_u32(b, off, bt_flags);
    put_u32(b, off + 4, node_size);
    put_u32(b, off + 8, key_sz);
    put_u32(b, off + 12, val_sz);
    put_u32(b, off + 16, longest_k);
    put_u32(b, off + 20, longest_v);
    put_u64(b, off + 24, key_count);
    put_u64(b, off + 32, 1);
}

fn set_leading_bits(bm: &mut [u8], bits: usize) {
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
    let mut c = [0u8; 16];
    let mut v = [0u8; 16];
    c.copy_from_slice(&raw[0..16]);
    v.copy_from_slice(&raw[16..32]);
    for u in [&mut c, &mut v] {
        u[6] = (u[6] & 0x0f) | 0x40;
        u[8] = (u[8] & 0x3f) | 0x80;
    }
    Ok((c, v))
}

fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
