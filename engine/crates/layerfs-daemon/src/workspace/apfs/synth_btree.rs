//! APFS on-disk primitives: Fletcher-64 block sealing, APFSX CRC32C filename
//! hashing, xfield encoding, and multi-level variable-KV / fixed-KV B-tree
//! builders (`FSROOT`, `EXTENTREF`, and `Volume OMAP`).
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
            if c & 1 != 0 {
                c = (c >> 1) ^ 0x82F6_3B78;
            } else {
                c >>= 1;
            }
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// Computes APFS Fletcher-64 checksum over bytes `8..len` and stores it at `0..8`.
pub(super) fn seal_block_slice(blk: &mut [u8]) {
    const MOD: u64 = 0xFFFF_FFFF;
    let mut sum1: u64 = 0;
    let mut sum2: u64 = 0;
    for batch in blk[8..].chunks(256 * 4) {
        for chunk in batch.chunks_exact(4) {
            let word = u64::from(u32::from_le_bytes(chunk.try_into().unwrap()));
            sum1 += word;
            sum2 += sum1;
        }
        sum1 %= MOD;
        sum2 %= MOD;
    }
    let check1 = MOD - ((sum1 + sum2) % MOD);
    let check2 = MOD - ((sum1 + check1) % MOD);
    let cksum = (check2 << 32) | check1;
    blk[0..8].copy_from_slice(&cksum.to_le_bytes());
}

/// Computes APFS Fletcher-64 checksum over bytes `8..4096` and stores it at `0..8`.
pub(super) fn seal_block(blk: &mut [u8; BLK_SIZE]) {
    seal_block_slice(blk);
}

/// Returns `Some(s)` when `name` is a valid non-empty UTF-8 APFSX filename
/// (`<= 255` bytes, no NUL/`/`, and no Unicode noncharacters).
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

/// Computes APFS case-sensitive normalization-insensitive (`APFSX`) 22-bit
/// filename hash: CRC32C (poly `0x82F63B78`, init `0xFFFFFFFF`, no final XOR)
/// over UTF-32LE codepoints of Unicode NFD (without NUL).
pub(super) fn apfs_utf8_name_hash(name: &str) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    if name.is_ascii() {
        for &b in name.as_bytes() {
            for byte in u32::from(b).to_le_bytes() {
                let idx = ((crc as u8) ^ byte) as usize;
                crc = (crc >> 8) ^ CRC32C_TABLE[idx];
            }
        }
    } else {
        for ch in name.nfd() {
            for byte in (ch as u32).to_le_bytes() {
                let idx = ((crc as u8) ^ byte) as usize;
                crc = (crc >> 8) ^ CRC32C_TABLE[idx];
            }
        }
    }
    crc & 0x003F_FFFF
}

/// Sorts `FSROOT` B-tree records in `arena` by APFS on-disk key order.
pub(super) fn sort_fsroot_arena(arena: &mut KvArena) {
    let buf = &arena.buf;
    arena.recs.sort_unstable_by(|a, b| {
        a.sort_key.cmp(&b.sort_key).then_with(|| {
            let ka = &buf[a.k_off as usize..a.k_off as usize + a.k_len as usize];
            let kb = &buf[b.k_off as usize..b.k_off as usize + b.k_len as usize];
            fsroot_key_tiebreak(a.sort_key & 0xf, ka, kb)
        })
    });
}

fn fsroot_key_tiebreak(rtype: u64, a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    match rtype {
        9 => {
            let ah = u32::from_le_bytes(a[8..12].try_into().unwrap()) >> 10;
            let bh = u32::from_le_bytes(b[8..12].try_into().unwrap()) >> 10;
            ah.cmp(&bh).then_with(|| a[12..].cmp(&b[12..]))
        }
        8 | 5 => {
            let av = u64::from_le_bytes(a[8..16].try_into().unwrap());
            let bv = u64::from_le_bytes(b[8..16].try_into().unwrap());
            av.cmp(&bv)
        }
        4 => a[10..].cmp(&b[10..]),
        _ => a[8..].cmp(&b[8..]),
    }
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
        let ka = arena.key(recs[i]);
        let hash = u32::from_le_bytes(ka[8..12].try_into().unwrap()) >> 10;
        let mut end = i + 1;
        while end < recs.len() && recs[end].sort_key == sk {
            let kb = arena.key(recs[end]);
            if (u32::from_le_bytes(kb[8..12].try_into().unwrap()) >> 10) != hash {
                break;
            }
            end += 1;
        }
        if end - i > 1 {
            for a in i..end {
                let na = drec_name_str(arena.key(recs[a]));
                for &rec_b in &recs[(a + 1)..end] {
                    if names_canonically_equal(na, drec_name_str(arena.key(rec_b))) {
                        return true;
                    }
                }
            }
        }
        i = end;
    }
    false
}

fn drec_name_str(key: &[u8]) -> &str {
    let raw = key.get(12..key.len().saturating_sub(1)).unwrap_or(&[]);
    std::str::from_utf8(raw).unwrap_or("")
}

fn names_canonically_equal(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    a.nfd().eq(b.nfd())
}

/// Appends an APFS `xf_blob_t` directly into `out` (zero intermediate alloc).
pub(super) fn push_xfields_into(out: &mut Vec<u8>, fields: &[(u8, u8, &[u8])]) {
    let mut used_data = 0usize;
    for (_, _, data) in fields {
        used_data += align8(data.len());
    }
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
        let pad = align8(data.len()) - data.len();
        out.resize(out.len() + pad, 0);
    }
}

/// Encodes an APFS `xf_blob_t` (used in `j_inode_val_t` and `j_drec_val_t`)
/// with 8-byte aligned payload slots.
pub(super) fn encode_xfields(fields: &[(u8, u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    push_xfields_into(&mut out, fields);
    out
}

pub(super) const fn align8(n: usize) -> usize {
    (n + 7) & !7
}

/// Flat byte-arena record entry eliminating per-record `Vec` allocations
/// during 100k-file `FSROOT` / `EXTENTREF` synthesis.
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
    /// `(paddr, oid, sealed_block)` for every node in this B-tree.
    pub(super) nodes: Vec<(u64, u64, [u8; BLK_SIZE])>,
    /// `(paddr, rec_start, rec_end)` for every leaf node in `arena.recs`.
    pub(super) leaf_spans: Vec<(u64, usize, usize)>,
}

/// Parameters for building a variable-KV APFS B-tree (`FSROOT` or `EXTENTREF`).
pub(super) struct VarBtreeSpec {
    pub(super) xid: u64,
    pub(super) subtype: u32,
    pub(super) bt_flags: u32,
    pub(super) is_virtual: bool,
}

/// Builds a multi-level variable-KV APFS B-tree from already-sorted records in
/// `arena`, parallelizing leaf node encoding and Fletcher-64 sealing when large.
pub(super) fn build_var_btree_arena(
    spec: &VarBtreeSpec,
    arena: &KvArena,
    alloc_paddr: &mut impl FnMut() -> Result<u64, String>,
    alloc_oid: &mut impl FnMut() -> u64,
) -> Result<BuiltBtree, String> {
    let recs = &arena.recs;
    let mut longest_key = 0u32;
    let mut longest_val = 0u32;
    for r in recs {
        longest_key = longest_key.max(u32::from(r.k_len));
        longest_val = longest_val.max(u32::from(r.v_len));
    }
    let key_count = recs.len() as u64;

    if recs.is_empty() {
        let paddr = alloc_paddr()?;
        let oid = if spec.is_virtual { alloc_oid() } else { paddr };
        let blk = encode_var_node_arena(
            spec,
            oid,
            0,
            true,
            arena,
            &[],
            Some(BtreeFooter {
                bt_flags: spec.bt_flags,
                key_size: 0,
                val_size: 0,
                longest_key: 0,
                longest_val: 0,
                key_count: 0,
                node_count: 1,
            }),
        )?;
        return Ok(BuiltBtree {
            root_oid: oid,
            root_paddr: paddr,
            nodes: vec![(paddr, oid, blk)],
            leaf_spans: vec![(paddr, 0, 0)],
        });
    }

    if var_fits_arena(recs, ROOT_END_OFF) {
        let paddr = alloc_paddr()?;
        let oid = if spec.is_virtual { alloc_oid() } else { paddr };
        let blk = encode_var_node_arena(
            spec,
            oid,
            0,
            true,
            arena,
            recs,
            Some(BtreeFooter {
                bt_flags: spec.bt_flags,
                key_size: 0,
                val_size: 0,
                longest_key,
                longest_val,
                key_count,
                node_count: 1,
            }),
        )?;
        return Ok(BuiltBtree {
            root_oid: oid,
            root_paddr: paddr,
            nodes: vec![(paddr, oid, blk)],
            leaf_spans: vec![(paddr, 0, recs.len())],
        });
    }

    let leaf_ranges = partition_var_arena(recs, BLK_SIZE)?;
    let num_leaves = leaf_ranges.len();
    let mut leaf_meta: Vec<(u64, u64, usize, usize)> = Vec::with_capacity(num_leaves);
    let mut leaf_spans: Vec<(u64, usize, usize)> = Vec::with_capacity(num_leaves);
    let mut level_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(num_leaves);
    for (s, e) in leaf_ranges {
        let paddr = alloc_paddr()?;
        let oid = if spec.is_virtual { alloc_oid() } else { paddr };
        leaf_meta.push((paddr, oid, s, e));
        leaf_spans.push((paddr, s, e));
        level_entries.push((arena.key(recs[s]).to_vec(), oid.to_le_bytes().to_vec()));
    }

    let mut nodes: Vec<(u64, u64, [u8; BLK_SIZE])> = if num_leaves >= 64 {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, 8)
            .min(num_leaves / 32)
            .max(1);
        if workers <= 1 {
            encode_leaf_slice(spec, arena, &leaf_meta)?
        } else {
            let chunk_sz = num_leaves.div_ceil(workers);
            std::thread::scope(|scope| -> Result<Vec<(u64, u64, [u8; BLK_SIZE])>, String> {
                let mut handles = Vec::with_capacity(workers);
                for chunk in leaf_meta.chunks(chunk_sz) {
                    let h = std::thread::Builder::new()
                        .name("layerfs-synth-seal".into())
                        .spawn_scoped(scope, move || encode_leaf_slice(spec, arena, chunk))
                        .map_err(|err| format!("spawn btree leaf sealer: {err}"))?;
                    handles.push(h);
                }
                let mut out = Vec::with_capacity(num_leaves + 64);
                let mut first_err: Option<String> = None;
                for h in handles {
                    match h.join() {
                        Ok(Ok(part)) => out.extend(part),
                        Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                        Ok(Err(_)) => {}
                        Err(_) if first_err.is_none() => {
                            first_err = Some("btree leaf sealer panicked".to_owned())
                        }
                        Err(_) => {}
                    }
                }
                if let Some(e) = first_err {
                    return Err(e);
                }
                Ok(out)
            })?
        }
    } else {
        encode_leaf_slice(spec, arena, &leaf_meta)?
    };

    let mut level: u16 = 1;
    loop {
        if var_fits(&level_entries, ROOT_END_OFF) {
            let paddr = alloc_paddr()?;
            let oid = if spec.is_virtual { alloc_oid() } else { paddr };
            let total_nodes = (nodes.len() + 1) as u64;
            let blk = encode_var_node(
                spec,
                oid,
                level,
                true,
                &level_entries,
                Some(BtreeFooter {
                    bt_flags: spec.bt_flags,
                    key_size: 0,
                    val_size: 0,
                    longest_key,
                    longest_val,
                    key_count,
                    node_count: total_nodes,
                }),
            )?;
            nodes.push((paddr, oid, blk));
            return Ok(BuiltBtree {
                root_oid: oid,
                root_paddr: paddr,
                nodes,
                leaf_spans,
            });
        }
        let mut next_level: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for slice in partition_var(&level_entries, BLK_SIZE)? {
            let paddr = alloc_paddr()?;
            let oid = if spec.is_virtual { alloc_oid() } else { paddr };
            let blk = encode_var_node(spec, oid, level, false, slice, None)?;
            nodes.push((paddr, oid, blk));
            next_level.push((slice[0].0.clone(), oid.to_le_bytes().to_vec()));
        }
        level_entries = next_level;
        level = level.checked_add(1).ok_or("btree depth overflow")?;
    }
}

fn encode_leaf_slice(
    spec: &VarBtreeSpec,
    arena: &KvArena,
    chunk: &[(u64, u64, usize, usize)],
) -> Result<Vec<(u64, u64, [u8; BLK_SIZE])>, String> {
    let mut out = Vec::with_capacity(chunk.len());
    for &(paddr, oid, s, e) in chunk {
        let blk = encode_var_node_arena(spec, oid, 0, false, arena, &arena.recs[s..e], None)?;
        out.push((paddr, oid, blk));
    }
    Ok(out)
}

/// Builds a multi-level fixed-KV APFS Volume OMAP B-tree from sorted
/// `(virtual_oid, paddr)` pairs (all stamped with `xid`).
pub(super) fn build_fixed_omap_btree(
    xid: u64,
    mappings: &[(u64, u64)],
    alloc_paddr: &mut impl FnMut() -> Result<u64, String>,
) -> Result<BuiltBtree, String> {
    const BT_OMAP_FLAGS: u32 = 18;
    let leaf_root_cap = fixed_max_slots(ROOT_END_OFF, 16, 16);
    let leaf_cap = fixed_max_slots(BLK_SIZE, 16, 16);
    let idx_root_cap = fixed_max_slots(ROOT_END_OFF, 16, 8);
    let idx_cap = fixed_max_slots(BLK_SIZE, 16, 8);

    let key_count = mappings.len() as u64;
    if mappings.len() <= leaf_root_cap {
        let paddr = alloc_paddr()?;
        let entries: Vec<([u8; 16], Vec<u8>)> = mappings
            .iter()
            .map(|&(oid, phys)| (omap_key(oid, xid), omap_leaf_val(phys)))
            .collect();
        let blk = encode_fixed_node(
            xid,
            paddr,
            0,
            true,
            16,
            &entries,
            Some(BtreeFooter {
                bt_flags: BT_OMAP_FLAGS,
                key_size: 16,
                val_size: 16,
                longest_key: 16,
                longest_val: 16,
                key_count,
                node_count: 1,
            }),
        );
        return Ok(BuiltBtree {
            root_oid: paddr,
            root_paddr: paddr,
            nodes: vec![(paddr, paddr, blk)],
            leaf_spans: Vec::new(),
        });
    }

    let mut nodes: Vec<(u64, u64, [u8; BLK_SIZE])> = Vec::new();
    let mut level_entries: Vec<([u8; 16], Vec<u8>)> = Vec::new();
    for chunk in mappings.chunks(leaf_cap) {
        let paddr = alloc_paddr()?;
        let entries: Vec<([u8; 16], Vec<u8>)> = chunk
            .iter()
            .map(|&(oid, phys)| (omap_key(oid, xid), omap_leaf_val(phys)))
            .collect();
        let blk = encode_fixed_node(xid, paddr, 0, false, 16, &entries, None);
        nodes.push((paddr, paddr, blk));
        level_entries.push((omap_key(chunk[0].0, xid), paddr.to_le_bytes().to_vec()));
    }

    let mut level: u16 = 1;
    loop {
        if level_entries.len() <= idx_root_cap {
            let paddr = alloc_paddr()?;
            let total_nodes = (nodes.len() + 1) as u64;
            let blk = encode_fixed_node(
                xid,
                paddr,
                level,
                true,
                8,
                &level_entries,
                Some(BtreeFooter {
                    bt_flags: BT_OMAP_FLAGS,
                    key_size: 16,
                    val_size: 16,
                    longest_key: 16,
                    longest_val: 16,
                    key_count,
                    node_count: total_nodes,
                }),
            );
            nodes.push((paddr, paddr, blk));
            return Ok(BuiltBtree {
                root_oid: paddr,
                root_paddr: paddr,
                nodes,
                leaf_spans: Vec::new(),
            });
        }
        let mut next_level: Vec<([u8; 16], Vec<u8>)> = Vec::new();
        for chunk in level_entries.chunks(idx_cap) {
            let paddr = alloc_paddr()?;
            let blk = encode_fixed_node(xid, paddr, level, false, 8, chunk, None);
            nodes.push((paddr, paddr, blk));
            next_level.push((chunk[0].0, paddr.to_le_bytes().to_vec()));
        }
        level_entries = next_level;
        level = level.checked_add(1).ok_or("omap btree depth overflow")?;
    }
}

struct BtreeFooter {
    bt_flags: u32,
    key_size: u32,
    val_size: u32,
    longest_key: u32,
    longest_val: u32,
    key_count: u64,
    node_count: u64,
}

fn omap_key(oid: u64, xid: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&oid.to_le_bytes());
    k[8..16].copy_from_slice(&xid.to_le_bytes());
    k
}

fn omap_leaf_val(paddr: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.extend_from_slice(&0u32.to_le_bytes()); // flags = 0
    v.extend_from_slice(&(BLK_SIZE as u32).to_le_bytes());
    v.extend_from_slice(&paddr.to_le_bytes());
    v
}

fn var_toc_len(n: usize) -> usize {
    align64(n * 8).max(64)
}

const fn align64(n: usize) -> usize {
    (n + 63) & !63
}

fn var_fits_arena(records: &[KvSpan], end_off: usize) -> bool {
    let toc = var_toc_len(records.len());
    let kv: usize = records
        .iter()
        .map(|r| usize::from(r.k_len) + usize::from(r.v_len))
        .sum();
    NODE_HDR_LEN + toc + kv <= end_off
}

fn partition_var_arena(records: &[KvSpan], end_off: usize) -> Result<Vec<(usize, usize)>, String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < records.len() {
        let mut end = start;
        let mut kv = 0usize;
        while end < records.len() {
            let next_n = (end - start) + 1;
            let next_kv = kv + usize::from(records[end].k_len) + usize::from(records[end].v_len);
            if NODE_HDR_LEN + var_toc_len(next_n) + next_kv > end_off {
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

fn encode_var_node_arena(
    spec: &VarBtreeSpec,
    oid: u64,
    level: u16,
    is_root: bool,
    arena: &KvArena,
    records: &[KvSpan],
    footer: Option<BtreeFooter>,
) -> Result<[u8; BLK_SIZE], String> {
    let mut blk = [0u8; BLK_SIZE];
    let end_off = if is_root { ROOT_END_OFF } else { BLK_SIZE };
    let storage = if spec.is_virtual {
        OBJ_VIRTUAL
    } else {
        OBJ_PHYSICAL
    };
    let otype = storage
        | if is_root {
            OBJ_TYPE_BTREE
        } else {
            OBJ_TYPE_BTREE_NODE
        };
    write_obj_hdr(&mut blk, oid, spec.xid, otype, spec.subtype);

    let mut flags = 0u16;
    if is_root {
        flags |= BTNODE_ROOT;
    }
    if level == 0 {
        flags |= BTNODE_LEAF;
    }
    let toc_len = var_toc_len(records.len());
    let key_base = NODE_HDR_LEN + toc_len;
    let avail = end_off - key_base;
    let mut k_pos = 0usize;
    let mut v_pos = 0usize;

    for (i, &span) in records.iter().enumerate() {
        let k = arena.key(span);
        let v = arena.val(span);
        let k_off = k_pos;
        v_pos += v.len();
        let v_off = v_pos;
        if k_pos + k.len() + v_pos > avail {
            return Err("variable APFS B-tree node overflow".to_owned());
        }
        let toc_off = NODE_HDR_LEN + i * 8;
        blk[toc_off..toc_off + 2].copy_from_slice(&(k_off as u16).to_le_bytes());
        blk[toc_off + 2..toc_off + 4].copy_from_slice(&(k.len() as u16).to_le_bytes());
        blk[toc_off + 4..toc_off + 6].copy_from_slice(&(v_off as u16).to_le_bytes());
        blk[toc_off + 6..toc_off + 8].copy_from_slice(&(v.len() as u16).to_le_bytes());
        blk[key_base + k_off..key_base + k_off + k.len()].copy_from_slice(k);
        let val_start = end_off - v_off;
        blk[val_start..val_start + v.len()].copy_from_slice(v);
        k_pos += k.len();
    }

    write_btn_hdr(
        &mut blk,
        flags,
        level,
        records.len() as u32,
        toc_len as u16,
        k_pos as u16,
        (avail - k_pos - v_pos) as u16,
    );
    if let Some(ft) = footer {
        write_footer(&mut blk, &ft);
    }
    seal_block(&mut blk);
    Ok(blk)
}

fn var_fits(records: &[(Vec<u8>, Vec<u8>)], end_off: usize) -> bool {
    let toc = var_toc_len(records.len());
    let kv: usize = records.iter().map(|(k, v)| k.len() + v.len()).sum();
    NODE_HDR_LEN + toc + kv <= end_off
}

type KvRecord = (Vec<u8>, Vec<u8>);

fn partition_var(records: &[KvRecord], end_off: usize) -> Result<Vec<&[KvRecord]>, String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < records.len() {
        let mut end = start;
        let mut kv = 0usize;
        while end < records.len() {
            let next_n = (end - start) + 1;
            let next_kv = kv + records[end].0.len() + records[end].1.len();
            if NODE_HDR_LEN + var_toc_len(next_n) + next_kv > end_off {
                break;
            }
            kv = next_kv;
            end += 1;
        }
        if end == start {
            return Err("single APFS B-tree record exceeds node capacity".to_owned());
        }
        out.push(&records[start..end]);
        start = end;
    }
    Ok(out)
}

fn encode_var_node(
    spec: &VarBtreeSpec,
    oid: u64,
    level: u16,
    is_root: bool,
    records: &[(Vec<u8>, Vec<u8>)],
    footer: Option<BtreeFooter>,
) -> Result<[u8; BLK_SIZE], String> {
    let mut blk = [0u8; BLK_SIZE];
    let end_off = if is_root { ROOT_END_OFF } else { BLK_SIZE };
    let storage = if spec.is_virtual {
        OBJ_VIRTUAL
    } else {
        OBJ_PHYSICAL
    };
    let otype = storage
        | if is_root {
            OBJ_TYPE_BTREE
        } else {
            OBJ_TYPE_BTREE_NODE
        };
    write_obj_hdr(&mut blk, oid, spec.xid, otype, spec.subtype);

    let mut flags = 0u16;
    if is_root {
        flags |= BTNODE_ROOT;
    }
    if level == 0 {
        flags |= BTNODE_LEAF;
    }
    let toc_len = var_toc_len(records.len());
    let key_base = NODE_HDR_LEN + toc_len;
    let avail = end_off - key_base;
    let mut k_pos = 0usize;
    let mut v_pos = 0usize;

    for (i, (k, v)) in records.iter().enumerate() {
        let k_off = k_pos;
        v_pos += v.len();
        let v_off = v_pos;
        if k_pos + k.len() + v_pos > avail {
            return Err("variable APFS B-tree node overflow".to_owned());
        }
        let toc_off = NODE_HDR_LEN + i * 8;
        blk[toc_off..toc_off + 2].copy_from_slice(&(k_off as u16).to_le_bytes());
        blk[toc_off + 2..toc_off + 4].copy_from_slice(&(k.len() as u16).to_le_bytes());
        blk[toc_off + 4..toc_off + 6].copy_from_slice(&(v_off as u16).to_le_bytes());
        blk[toc_off + 6..toc_off + 8].copy_from_slice(&(v.len() as u16).to_le_bytes());
        blk[key_base + k_off..key_base + k_off + k.len()].copy_from_slice(k);
        let val_start = end_off - v_off;
        blk[val_start..val_start + v.len()].copy_from_slice(v);
        k_pos += k.len();
    }

    write_btn_hdr(
        &mut blk,
        flags,
        level,
        records.len() as u32,
        toc_len as u16,
        k_pos as u16,
        (avail - k_pos - v_pos) as u16,
    );
    if let Some(ft) = footer {
        write_footer(&mut blk, &ft);
    }
    seal_block(&mut blk);
    Ok(blk)
}

fn fixed_toc_len(key_sz: usize, val_sz: usize) -> usize {
    let slots = (BLK_SIZE - NODE_HDR_LEN) / (key_sz + val_sz + 4);
    align8(slots * 4)
}

fn fixed_max_slots(end_off: usize, key_sz: usize, val_sz: usize) -> usize {
    let toc = fixed_toc_len(key_sz, val_sz);
    (end_off - NODE_HDR_LEN - toc) / (key_sz + val_sz)
}

fn encode_fixed_node(
    xid: u64,
    paddr: u64,
    level: u16,
    is_root: bool,
    val_w: usize,
    entries: &[([u8; 16], Vec<u8>)],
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

    let mut flags = BTNODE_FIXED_KV_SIZE;
    if is_root {
        flags |= BTNODE_ROOT;
    }
    if level == 0 {
        flags |= BTNODE_LEAF;
    }
    let toc_len = fixed_toc_len(16, val_w);
    let key_base = NODE_HDR_LEN + toc_len;
    let avail = end_off - key_base;

    for (i, (k, v)) in entries.iter().enumerate() {
        let k_off = i * 16;
        let v_off = (i + 1) * val_w;
        let toc_off = NODE_HDR_LEN + i * 4;
        blk[toc_off..toc_off + 2].copy_from_slice(&(k_off as u16).to_le_bytes());
        blk[toc_off + 2..toc_off + 4].copy_from_slice(&(v_off as u16).to_le_bytes());
        blk[key_base + k_off..key_base + k_off + 16].copy_from_slice(k);
        let val_start = end_off - v_off;
        blk[val_start..val_start + val_w].copy_from_slice(&v[..val_w]);
    }
    let used_k = entries.len() * 16;
    let used_v = entries.len() * val_w;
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

fn write_obj_hdr(blk: &mut [u8; BLK_SIZE], oid: u64, xid: u64, otype: u32, subtype: u32) {
    blk[8..16].copy_from_slice(&oid.to_le_bytes());
    blk[16..24].copy_from_slice(&xid.to_le_bytes());
    blk[24..28].copy_from_slice(&otype.to_le_bytes());
    blk[28..32].copy_from_slice(&subtype.to_le_bytes());
}

fn write_btn_hdr(
    blk: &mut [u8; BLK_SIZE],
    flags: u16,
    level: u16,
    nkeys: u32,
    toc_len: u16,
    free_off: u16,
    free_len: u16,
) {
    blk[32..34].copy_from_slice(&flags.to_le_bytes());
    blk[34..36].copy_from_slice(&level.to_le_bytes());
    blk[36..40].copy_from_slice(&nkeys.to_le_bytes());
    blk[40..42].copy_from_slice(&0u16.to_le_bytes()); // table_space.off = 0
    blk[42..44].copy_from_slice(&toc_len.to_le_bytes());
    blk[44..46].copy_from_slice(&free_off.to_le_bytes());
    blk[46..48].copy_from_slice(&free_len.to_le_bytes());
    blk[48..50].copy_from_slice(&0xFFFFu16.to_le_bytes()); // key_free_list.off = BTOFF_INVALID
    blk[50..52].copy_from_slice(&0u16.to_le_bytes());
    blk[52..54].copy_from_slice(&0xFFFFu16.to_le_bytes()); // val_free_list.off = BTOFF_INVALID
    blk[54..56].copy_from_slice(&0u16.to_le_bytes());
}

fn write_footer(blk: &mut [u8; BLK_SIZE], ft: &BtreeFooter) {
    let off = ROOT_END_OFF;
    blk[off..off + 4].copy_from_slice(&ft.bt_flags.to_le_bytes());
    blk[off + 4..off + 8].copy_from_slice(&(BLK_SIZE as u32).to_le_bytes());
    blk[off + 8..off + 12].copy_from_slice(&ft.key_size.to_le_bytes());
    blk[off + 12..off + 16].copy_from_slice(&ft.val_size.to_le_bytes());
    blk[off + 16..off + 20].copy_from_slice(&ft.longest_key.to_le_bytes());
    blk[off + 20..off + 24].copy_from_slice(&ft.longest_val.to_le_bytes());
    blk[off + 24..off + 32].copy_from_slice(&ft.key_count.to_le_bytes());
    blk[off + 32..off + 40].copy_from_slice(&ft.node_count.to_le_bytes());
}
