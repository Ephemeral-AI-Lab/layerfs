//! APFS on-disk primitives: Fletcher-64 block sealing, APFSX CRC32C filename
//! hashing, xfield/inode/drec encoders, and multi-level B-tree builders.
use unicode_normalization::UnicodeNormalization;

pub(super) const BLK_SIZE: usize = 4096;
pub(super) const OBJ_TYPE_BTREE: u32 = 0x0000_0002;
pub(super) const OBJ_TYPE_BTREE_NODE: u32 = 0x0000_0003;
pub(super) const OBJ_PHYSICAL: u32 = 0x4000_0000;
pub(super) const OBJ_VIRTUAL: u32 = 0x0000_0000;

pub(super) const SUBTYPE_OMAP: u32 = 11;
pub(super) const SUBTYPE_FSROOT: u32 = 14;
pub(super) const SUBTYPE_EXTENTREF: u32 = 15;

const BTNODE_ROOT: u16 = 0x0001;
const BTNODE_LEAF: u16 = 0x0002;
const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;
const ROOT_END_OFF: usize = BLK_SIZE - 40;
const NODE_HDR_LEN: usize = 56;

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub(super) fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

pub(super) fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

pub(super) fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

pub(super) const fn align8(n: usize) -> usize {
    (n + 7) & !7
}

const fn align64(n: usize) -> usize {
    (n + 63) & !63
}

/// Computes APFS Fletcher-64 checksum over bytes `8..len` and stores it at `0..8`.
pub(super) fn seal_block_slice(blk: &mut [u8]) {
    const MOD: u64 = 0xFFFF_FFFF;
    let (mut sum1, mut sum2) = (0u64, 0u64);
    for batch in blk[8..].chunks(256 * 4) {
        for chunk in batch.chunks_exact(4) {
            sum1 += u64::from(u32::from_le_bytes(chunk.try_into().unwrap()));
            sum2 += sum1;
        }
        sum1 %= MOD;
        sum2 %= MOD;
    }
    let check1 = MOD - ((sum1 + sum2) % MOD);
    let check2 = MOD - ((sum1 + check1) % MOD);
    put_u64(blk, 0, (check2 << 32) | check1);
}

pub(super) fn seal_block(blk: &mut [u8; BLK_SIZE]) {
    seal_block_slice(blk);
}

pub(super) fn write_obj_hdr(blk: &mut [u8], oid: u64, xid: u64, otype: u32, subtype: u32) {
    put_u64(blk, 8, oid);
    put_u64(blk, 16, xid);
    put_u32(blk, 24, otype);
    put_u32(blk, 28, subtype);
}

pub(super) fn write_btn_hdr(
    blk: &mut [u8],
    flags: u16,
    level: u16,
    nkeys: u32,
    toc_len: u16,
    free_off: u16,
    free_len: u16,
) {
    put_u16(blk, 32, flags);
    put_u16(blk, 34, level);
    put_u32(blk, 36, nkeys);
    put_u16(blk, 40, 0);
    put_u16(blk, 42, toc_len);
    put_u16(blk, 44, free_off);
    put_u16(blk, 46, free_len);
    put_u16(blk, 48, 0xFFFF);
    put_u16(blk, 50, 0);
    put_u16(blk, 52, 0xFFFF);
    put_u16(blk, 54, 0);
}

pub(super) struct BtreeFooter {
    pub(super) bt_flags: u32,
    pub(super) key_size: u32,
    pub(super) val_size: u32,
    pub(super) longest_key: u32,
    pub(super) longest_val: u32,
    pub(super) key_count: u64,
    pub(super) node_count: u64,
}

pub(super) fn write_footer(blk: &mut [u8], ft: &BtreeFooter) {
    let off = blk.len() - 40;
    put_u32(blk, off, ft.bt_flags);
    put_u32(blk, off + 4, blk.len() as u32);
    put_u32(blk, off + 8, ft.key_size);
    put_u32(blk, off + 12, ft.val_size);
    put_u32(blk, off + 16, ft.longest_key);
    put_u32(blk, off + 20, ft.longest_val);
    put_u64(blk, off + 24, ft.key_count);
    put_u64(blk, off + 32, ft.node_count);
}

/// Returns `Some(s)` when `name` is a valid non-empty UTF-8 APFSX filename.
pub(super) fn is_apfs_utf8_name(name: &[u8]) -> Option<&str> {
    let s = std::str::from_utf8(name).ok()?;
    if s.is_empty() || s.len() > 255 {
        return None;
    }
    if s.is_ascii() {
        return (!s.as_bytes().iter().any(|&b| b == 0 || b == b'/')).then_some(s);
    }
    for ch in s.chars() {
        let cp = ch as u32;
        if cp == 0
            || cp == b'/' as u32
            || (0xFDD0..=0xFDEF).contains(&cp)
            || (cp & 0xFFFE) == 0xFFFE
        {
            return None;
        }
    }
    Some(s)
}

/// Computes APFSX 22-bit CRC32C filename hash over UTF-32LE codepoints of NFD.
pub(super) fn apfs_utf8_name_hash(name: &str) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut feed = |cp: u32| {
        for byte in cp.to_le_bytes() {
            crc = (crc >> 8) ^ CRC32C_TABLE[((crc as u8) ^ byte) as usize];
        }
    };
    if name.is_ascii() {
        for &b in name.as_bytes() {
            feed(u32::from(b));
        }
    } else {
        for ch in name.nfd() {
            feed(ch as u32);
        }
    }
    crc & 0x003F_FFFF
}

#[inline]
pub(super) fn fsroot_sort_key(oid: u64, rtype: u64) -> u64 {
    (oid << 4) | (rtype & 0xf)
}

/// Sorts `FSROOT` B-tree records in `arena` by APFS on-disk key order.
pub(super) fn sort_fsroot_arena(arena: &mut KvArena) {
    let buf = &arena.buf;
    arena.recs.sort_unstable_by(|a, b| {
        a.sort_key.cmp(&b.sort_key).then_with(|| {
            let ka = &buf[a.k_off as usize..a.k_off as usize + a.k_len as usize];
            let kb = &buf[b.k_off as usize..b.k_off as usize + b.k_len as usize];
            match a.sort_key & 0xf {
                9 => {
                    let ah = u32::from_le_bytes(ka[8..12].try_into().unwrap()) >> 10;
                    let bh = u32::from_le_bytes(kb[8..12].try_into().unwrap()) >> 10;
                    ah.cmp(&bh).then_with(|| ka[12..].cmp(&kb[12..]))
                }
                8 | 5 => u64::from_le_bytes(ka[8..16].try_into().unwrap())
                    .cmp(&u64::from_le_bytes(kb[8..16].try_into().unwrap())),
                4 => ka[10..].cmp(&kb[10..]),
                _ => ka[8..].cmp(&kb[8..]),
            }
        })
    });
}

/// Returns true when any two directory records under the same parent in a
/// sorted `FSROOT` arena have canonically equivalent (NFD-equal) names.
pub(super) fn has_canonical_drec_collision(arena: &KvArena) -> bool {
    let recs = &arena.recs;
    let mut i = 0;
    while i < recs.len() {
        let sk = recs[i].sort_key;
        if (sk & 0xf) != 9 {
            i += 1;
            continue;
        }
        let hash = u32::from_le_bytes(arena.key(recs[i])[8..12].try_into().unwrap()) >> 10;
        let mut end = i + 1;
        while end < recs.len()
            && recs[end].sort_key == sk
            && (u32::from_le_bytes(arena.key(recs[end])[8..12].try_into().unwrap()) >> 10) == hash
        {
            end += 1;
        }
        for a in i..end {
            let na = drec_name_str(arena.key(recs[a]));
            for &rec_b in &recs[(a + 1)..end] {
                let nb = drec_name_str(arena.key(rec_b));
                if na == nb || (!(na.is_ascii() && nb.is_ascii()) && na.nfd().eq(nb.nfd())) {
                    return true;
                }
            }
        }
        i = end;
    }
    false
}

fn drec_name_str(key: &[u8]) -> &str {
    std::str::from_utf8(key.get(12..key.len().saturating_sub(1)).unwrap_or(&[])).unwrap_or("")
}

/// Appends an APFS `xf_blob_t` directly into `out`.
pub(super) fn push_xfields_into(out: &mut Vec<u8>, fields: &[(u8, u8, &[u8])]) {
    let used_data: usize = fields.iter().map(|(_, _, d)| align8(d.len())).sum();
    out.reserve(4 + fields.len() * 4 + used_data);
    out.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    out.extend_from_slice(&(used_data as u16).to_le_bytes());
    for &(x_type, x_flags, data) in fields {
        out.push(x_type);
        out.push(x_flags);
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    for (_, _, data) in fields {
        out.extend_from_slice(data);
        out.resize(out.len() + (align8(data.len()) - data.len()), 0);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_inode(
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
    prot_class: u32,
) {
    let mut name_buf = [0u8; 256];
    let nlen = name.len().min(255);
    name_buf[..nlen].copy_from_slice(&name[..nlen]);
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
            val.extend_from_slice(&prot_class.to_le_bytes());
            val.extend_from_slice(&0u32.to_le_bytes());
            val.extend_from_slice(&uid.to_le_bytes());
            val.extend_from_slice(&gid.to_le_bytes());
            val.extend_from_slice(&mode.to_le_bytes());
            val.extend_from_slice(&0u16.to_le_bytes());
            val.extend_from_slice(&0u64.to_le_bytes());
            if (mode & 0o170000) == 0o100000 && size > 0 {
                let alloc_sz = size.div_ceil(BLK_SIZE as u64) * (BLK_SIZE as u64);
                let mut ds = [0u8; 40];
                put_u64(&mut ds, 0, size);
                put_u64(&mut ds, 8, alloc_sz);
                put_u64(&mut ds, 24, size);
                push_xfields_into(val, &[(4, 2, name_nul), (8, 0x20, &ds)]);
            } else {
                push_xfields_into(val, &[(4, 2, name_nul)]);
            }
        },
    );
}

pub(super) fn push_drec(
    arena: &mut KvArena,
    parent_oid: u64,
    name: &[u8],
    child_oid: u64,
    dtype: u16,
    date_added: u64,
    sibling_id: Option<u64>,
) {
    let name_str = std::str::from_utf8(name).unwrap_or("");
    let len_hash = (((name.len() + 1) as u32) & 0x3FF) | (apfs_utf8_name_hash(name_str) << 10);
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

/// Flat byte-arena record entry eliminating per-record `Vec` allocations.
#[derive(Clone, Copy)]
pub(super) struct KvSpan {
    pub(super) sort_key: u64,
    pub(super) k_off: u32,
    pub(super) k_len: u16,
    pub(super) v_off: u32,
    pub(super) v_len: u16,
}

pub(super) struct KvArena {
    pub(super) buf: Vec<u8>,
    pub(super) recs: Vec<KvSpan>,
}

impl KvArena {
    pub(super) fn with_capacity(rec_cap: usize, byte_cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(byte_cap),
            recs: Vec::with_capacity(rec_cap),
        }
    }

    #[inline]
    pub(super) fn key(&self, span: KvSpan) -> &[u8] {
        let s = span.k_off as usize;
        &self.buf[s..s + span.k_len as usize]
    }

    #[inline]
    pub(super) fn val(&self, span: KvSpan) -> &[u8] {
        let s = span.v_off as usize;
        &self.buf[s..s + span.v_len as usize]
    }

    #[inline]
    pub(super) fn push_with(
        &mut self,
        sort_key: u64,
        write_k: impl FnOnce(&mut Vec<u8>),
        write_v: impl FnOnce(&mut Vec<u8>),
    ) {
        let k_off = self.buf.len();
        write_k(&mut self.buf);
        let k_len = self.buf.len() - k_off;
        let v_off = self.buf.len();
        write_v(&mut self.buf);
        let v_len = self.buf.len() - v_off;
        self.recs.push(KvSpan {
            sort_key,
            k_off: k_off as u32,
            k_len: k_len as u16,
            v_off: v_off as u32,
            v_len: v_len as u16,
        });
    }
}

pub(super) struct BuiltBtree {
    pub(super) root_oid: u64,
    pub(super) root_paddr: u64,
    pub(super) nodes: Vec<(u64, u64, [u8; BLK_SIZE])>,
    pub(super) leaf_spans: Vec<(u64, usize, usize)>,
}

pub(super) struct VarBtreeSpec {
    pub(super) xid: u64,
    pub(super) subtype: u32,
    pub(super) bt_flags: u32,
    pub(super) is_virtual: bool,
}

/// Builds a multi-level variable-KV APFS B-tree from already-sorted `arena`.
pub(super) fn build_var_btree_arena(
    spec: &VarBtreeSpec,
    arena: &KvArena,
    alloc_paddr: &mut impl FnMut() -> Result<u64, String>,
    alloc_oid: &mut impl FnMut() -> u64,
) -> Result<BuiltBtree, String> {
    let (mut longest_key, mut longest_val) = (0u32, 0u32);
    for r in &arena.recs {
        longest_key = longest_key.max(u32::from(r.k_len));
        longest_val = longest_val.max(u32::from(r.v_len));
    }
    let key_count = arena.recs.len() as u64;
    let footer = |node_count| BtreeFooter {
        bt_flags: spec.bt_flags,
        key_size: 0,
        val_size: 0,
        longest_key,
        longest_val,
        key_count,
        node_count,
    };

    if var_fits(&arena.recs, ROOT_END_OFF) {
        let paddr = alloc_paddr()?;
        let oid = if spec.is_virtual { alloc_oid() } else { paddr };
        let mut blk = [0u8; BLK_SIZE];
        encode_var_node_into(
            &mut blk,
            spec,
            oid,
            0,
            true,
            arena,
            &arena.recs,
            Some(footer(1)),
        )?;
        return Ok(BuiltBtree {
            root_oid: oid,
            root_paddr: paddr,
            nodes: vec![(paddr, oid, blk)],
            leaf_spans: vec![(paddr, 0, arena.recs.len())],
        });
    }

    let mut nodes = Vec::new();
    let mut leaf_spans = Vec::new();
    let mut cur_arena_owned: Option<KvArena> = None;
    let mut level = 0u16;
    loop {
        let cur = cur_arena_owned.as_ref().unwrap_or(arena);
        if level > 0 && var_fits(&cur.recs, ROOT_END_OFF) {
            let paddr = alloc_paddr()?;
            let oid = if spec.is_virtual { alloc_oid() } else { paddr };
            let mut blk = [0u8; BLK_SIZE];
            encode_var_node_into(
                &mut blk,
                spec,
                oid,
                level,
                true,
                cur,
                &cur.recs,
                Some(footer((nodes.len() + 1) as u64)),
            )?;
            nodes.push((paddr, oid, blk));
            return Ok(BuiltBtree {
                root_oid: oid,
                root_paddr: paddr,
                nodes,
                leaf_spans,
            });
        }
        let ranges = partition_var(&cur.recs, BLK_SIZE)?;
        let mut next = KvArena::with_capacity(ranges.len(), ranges.len() * 32);
        for (s, e) in ranges {
            let paddr = alloc_paddr()?;
            let oid = if spec.is_virtual { alloc_oid() } else { paddr };
            let mut blk = [0u8; BLK_SIZE];
            encode_var_node_into(
                &mut blk,
                spec,
                oid,
                level,
                false,
                cur,
                &cur.recs[s..e],
                None,
            )?;
            nodes.push((paddr, oid, blk));
            if level == 0 {
                leaf_spans.push((paddr, s, e));
            }
            let first_key = cur.key(cur.recs[s]);
            next.push_with(
                0,
                |k| k.extend_from_slice(first_key),
                |v| v.extend_from_slice(&oid.to_le_bytes()),
            );
        }
        cur_arena_owned = Some(next);
        level = level.checked_add(1).ok_or("btree depth overflow")?;
    }
}

/// Builds a multi-level fixed-KV APFS Volume OMAP B-tree from sorted `(oid, paddr)`.
pub(super) fn build_fixed_omap_btree(
    xid: u64,
    mappings: &[(u64, u64)],
    alloc_paddr: &mut impl FnMut() -> Result<u64, String>,
) -> Result<BuiltBtree, String> {
    let key_count = mappings.len() as u64;
    let footer = |node_count| BtreeFooter {
        bt_flags: 18,
        key_size: 16,
        val_size: 16,
        longest_key: 16,
        longest_val: 16,
        key_count,
        node_count,
    };
    let leaf_entries: Vec<([u8; 16], [u8; 16])> = mappings
        .iter()
        .map(|&(oid, phys)| (omap_key(oid, xid), omap_leaf_val(phys)))
        .collect();
    if leaf_entries.len() <= fixed_max_slots(ROOT_END_OFF, 16, 16) {
        let paddr = alloc_paddr()?;
        let blk = encode_fixed_node(xid, paddr, 0, true, 16, &leaf_entries, Some(footer(1)));
        return Ok(BuiltBtree {
            root_oid: paddr,
            root_paddr: paddr,
            nodes: vec![(paddr, paddr, blk)],
            leaf_spans: Vec::new(),
        });
    }

    let mut nodes = Vec::new();
    let mut level_entries = Vec::new();
    for chunk in leaf_entries.chunks(fixed_max_slots(BLK_SIZE, 16, 16)) {
        let paddr = alloc_paddr()?;
        nodes.push((
            paddr,
            paddr,
            encode_fixed_node(xid, paddr, 0, false, 16, chunk, None),
        ));
        let mut val = [0u8; 16];
        put_u64(&mut val, 0, paddr);
        level_entries.push((chunk[0].0, val));
    }

    let idx_root_cap = fixed_max_slots(ROOT_END_OFF, 16, 8);
    let idx_cap = fixed_max_slots(BLK_SIZE, 16, 8);
    let mut level = 1u16;
    loop {
        if level_entries.len() <= idx_root_cap {
            let paddr = alloc_paddr()?;
            let blk = encode_fixed_node(
                xid,
                paddr,
                level,
                true,
                8,
                &level_entries,
                Some(footer((nodes.len() + 1) as u64)),
            );
            nodes.push((paddr, paddr, blk));
            return Ok(BuiltBtree {
                root_oid: paddr,
                root_paddr: paddr,
                nodes,
                leaf_spans: Vec::new(),
            });
        }
        let mut next = Vec::new();
        for chunk in level_entries.chunks(idx_cap) {
            let paddr = alloc_paddr()?;
            nodes.push((
                paddr,
                paddr,
                encode_fixed_node(xid, paddr, level, false, 8, chunk, None),
            ));
            let mut val = [0u8; 16];
            put_u64(&mut val, 0, paddr);
            next.push((chunk[0].0, val));
        }
        level_entries = next;
        level = level.checked_add(1).ok_or("omap btree depth overflow")?;
    }
}

fn omap_key(oid: u64, xid: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    put_u64(&mut k, 0, oid);
    put_u64(&mut k, 8, xid);
    k
}

fn omap_leaf_val(paddr: u64) -> [u8; 16] {
    let mut v = [0u8; 16];
    put_u32(&mut v, 4, BLK_SIZE as u32);
    put_u64(&mut v, 8, paddr);
    v
}

fn var_toc_len(n: usize) -> usize {
    align64(n * 8).max(64)
}

fn var_fits(records: &[KvSpan], end_off: usize) -> bool {
    let kv: usize = records
        .iter()
        .map(|r| usize::from(r.k_len) + usize::from(r.v_len))
        .sum();
    NODE_HDR_LEN + var_toc_len(records.len()) + kv <= end_off
}

fn partition_var(records: &[KvSpan], end_off: usize) -> Result<Vec<(usize, usize)>, String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < records.len() {
        let (mut end, mut kv) = (start, 0usize);
        while end < records.len() {
            let next_kv = kv + usize::from(records[end].k_len) + usize::from(records[end].v_len);
            if NODE_HDR_LEN + var_toc_len((end - start) + 1) + next_kv > end_off {
                break;
            }
            kv = next_kv;
            end += 1;
        }
        if end == start {
            return Err("single APFS B-tree record exceeds node capacity".to_owned());
        }
        out.push((start, end));
        start = end;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encode_var_node_into(
    blk: &mut [u8],
    spec: &VarBtreeSpec,
    oid: u64,
    level: u16,
    is_root: bool,
    arena: &KvArena,
    records: &[KvSpan],
    footer: Option<BtreeFooter>,
) -> Result<(), String> {
    let end_off = if is_root { blk.len() - 40 } else { blk.len() };
    let otype = (if spec.is_virtual {
        OBJ_VIRTUAL
    } else {
        OBJ_PHYSICAL
    }) | if is_root {
        OBJ_TYPE_BTREE
    } else {
        OBJ_TYPE_BTREE_NODE
    };
    write_obj_hdr(blk, oid, spec.xid, otype, spec.subtype);

    let flags = (u16::from(is_root) * BTNODE_ROOT) | (u16::from(level == 0) * BTNODE_LEAF);
    let toc_len = var_toc_len(records.len());
    let key_base = NODE_HDR_LEN + toc_len;
    let avail = end_off - key_base;
    let (mut k_pos, mut v_pos) = (0usize, 0usize);

    for (i, &span) in records.iter().enumerate() {
        let (k, v) = (arena.key(span), arena.val(span));
        v_pos += v.len();
        if k_pos + k.len() + v_pos > avail {
            return Err("variable APFS B-tree node overflow".to_owned());
        }
        let toc = NODE_HDR_LEN + i * 8;
        put_u16(blk, toc, k_pos as u16);
        put_u16(blk, toc + 2, k.len() as u16);
        put_u16(blk, toc + 4, v_pos as u16);
        put_u16(blk, toc + 6, v.len() as u16);
        blk[key_base + k_pos..key_base + k_pos + k.len()].copy_from_slice(k);
        blk[end_off - v_pos..end_off - v_pos + v.len()].copy_from_slice(v);
        k_pos += k.len();
    }
    write_btn_hdr(
        blk,
        flags,
        level,
        records.len() as u32,
        toc_len as u16,
        k_pos as u16,
        (avail - k_pos - v_pos) as u16,
    );
    if let Some(ft) = footer {
        write_footer(blk, &ft);
    }
    seal_block_slice(blk);
    Ok(())
}

fn fixed_toc_len(key_sz: usize, val_sz: usize) -> usize {
    align8(((BLK_SIZE - NODE_HDR_LEN) / (key_sz + val_sz + 4)) * 4)
}

fn fixed_max_slots(end_off: usize, key_sz: usize, val_sz: usize) -> usize {
    (end_off - NODE_HDR_LEN - fixed_toc_len(key_sz, val_sz)) / (key_sz + val_sz)
}

fn encode_fixed_node(
    xid: u64,
    paddr: u64,
    level: u16,
    is_root: bool,
    val_w: usize,
    entries: &[([u8; 16], [u8; 16])],
    footer: Option<BtreeFooter>,
) -> [u8; BLK_SIZE] {
    let mut blk = [0u8; BLK_SIZE];
    let end_off = if is_root { ROOT_END_OFF } else { BLK_SIZE };
    let otype = OBJ_PHYSICAL
        | if is_root {
            OBJ_TYPE_BTREE
        } else {
            OBJ_TYPE_BTREE_NODE
        };
    write_obj_hdr(&mut blk, paddr, xid, otype, SUBTYPE_OMAP);

    let flags = BTNODE_FIXED_KV_SIZE
        | (u16::from(is_root) * BTNODE_ROOT)
        | (u16::from(level == 0) * BTNODE_LEAF);
    let toc_len = fixed_toc_len(16, val_w);
    let key_base = NODE_HDR_LEN + toc_len;
    let avail = end_off - key_base;

    for (i, (k, v)) in entries.iter().enumerate() {
        let (k_off, v_off) = (i * 16, (i + 1) * val_w);
        put_u16(&mut blk, NODE_HDR_LEN + i * 4, k_off as u16);
        put_u16(&mut blk, NODE_HDR_LEN + i * 4 + 2, v_off as u16);
        blk[key_base + k_off..key_base + k_off + 16].copy_from_slice(k);
        blk[end_off - v_off..end_off - v_off + val_w].copy_from_slice(&v[..val_w]);
    }
    let (used_k, used_v) = (entries.len() * 16, entries.len() * val_w);
    write_btn_hdr(
        &mut blk,
        flags,
        level,
        entries.len() as u32,
        toc_len as u16,
        used_k as u16,
        (avail - used_k - used_v) as u16,
    );
    if let Some(ft) = footer {
        write_footer(&mut blk, &ft);
    }
    seal_block(&mut blk);
    blk
}
