//! Parallel BFS `BaseView` directory walker and `file_lengths` resolver
//! backing `synth.rs`.
use super::{
    materialize::portable_of,
    synth_btree::{apfs_utf8_name_hash, is_apfs_utf8_name},
};
use crate::store::{AuxStoreReader, StorePorts};
use layerfs_content::{
    filesystem::{
        objects::MAXIMUM_READ_DEMANDS,
        tree::{
            attribute::{AttributeReadWork, PortableMetadata},
            directory::read::{
                list_after_bytes as list_dir_after_bytes, root_shapes, DirectoryReadWork,
            },
            inode::{lookup_many, InodeReadWork, InodeTable},
        },
        DirectoryRoot,
    },
    object::inode_leaf::InodeValue,
    AuthenticatedObjects, ObjectId,
};

const LIST_ENTRIES: usize = 1024;
const LIST_BYTES: usize = 1024 * 1024;
pub(super) const ROOT_BATCH: usize = 1024;
const INODE_WAVE: usize = 4096;
const PARALLEL_DIR_MIN: usize = 8;

pub(super) struct DiscoveredEntry {
    pub(super) name: Vec<u8>,
    pub(super) serial: u64,
    pub(super) value: InodeValue,
    pub(super) meta: PortableMetadata,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SynthUnsupported {
    Materializable,
    ApfsIncompatible,
}

impl SynthUnsupported {
    pub(crate) fn can_materialize(self) -> bool {
        matches!(self, Self::Materializable)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Materializable => "outside synthetic subset",
            Self::ApfsIncompatible => "incompatible with APFSX",
        }
    }
}

pub(super) enum WaveOutcome {
    Entries(Vec<Vec<DiscoveredEntry>>),
    Unsupported(SynthUnsupported),
}

pub(super) fn resolve_file_lengths(
    unique_roots: &[ObjectId],
    ports: &StorePorts,
) -> Result<Vec<u64>, String> {
    let mut out = Vec::with_capacity(unique_roots.len());
    for wave in unique_roots.chunks(ROOT_BATCH) {
        let lens = ports
            .file_lengths(wave)
            .map_err(|e| format!("synth file_lengths: {e}"))?;
        if lens.len() != wave.len() {
            return Err("synth file_lengths cardinality mismatch".to_owned());
        }
        out.extend(lens);
    }
    Ok(out)
}

pub(super) fn expand_frontier_wave(
    wave: &[(usize, ObjectId, Vec<u8>)],
    table: InodeTable,
    aux_pool: &[AuxStoreReader],
    objects: &dyn AuthenticatedObjects,
) -> Result<WaveOutcome, String> {
    if aux_pool.len() < 2 || wave.len() < PARALLEL_DIR_MIN {
        let reader: &dyn AuthenticatedObjects = aux_pool.first().map_or(objects, |a| a);
        return expand_dir_slice(wave, table, reader);
    }
    let workers = aux_pool.len().min(wave.len() / 2).max(2);
    let chunk_sz = wave.len().div_ceil(workers);
    std::thread::scope(|scope| -> Result<WaveOutcome, String> {
        let mut handles = Vec::with_capacity(workers);
        for (idx, slice) in wave.chunks(chunk_sz).enumerate() {
            let reader = &aux_pool[idx];
            handles.push(
                std::thread::Builder::new()
                    .name(format!("layerfs-synth-dir-{idx}"))
                    .spawn_scoped(scope, move || expand_dir_slice(slice, table, reader))
                    .map_err(|e| format!("spawn synth dir reader: {e}"))?,
            );
        }
        let mut merged = Vec::with_capacity(wave.len());
        let (mut unsupported, mut first_err) = (None, None);
        for h in handles {
            match h.join() {
                Ok(Ok(WaveOutcome::Entries(part))) => merged.extend(part),
                Ok(Ok(WaveOutcome::Unsupported(reason))) => {
                    if unsupported != Some(SynthUnsupported::ApfsIncompatible) {
                        unsupported = Some(reason);
                    }
                }
                Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                Err(_) if first_err.is_none() => {
                    first_err = Some("synth dir thread panicked".to_owned())
                }
                _ => {}
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(match unsupported {
            Some(reason) => WaveOutcome::Unsupported(reason),
            None => WaveOutcome::Entries(merged),
        })
    })
}

fn expand_dir_slice(
    slice: &[(usize, ObjectId, Vec<u8>)],
    table: InodeTable,
    reader: &dyn AuthenticatedObjects,
) -> Result<WaveOutcome, String> {
    let roots: Vec<DirectoryRoot> = slice.iter().map(|&(_, r, _)| DirectoryRoot(r)).collect();
    for chunk in roots.chunks(MAXIMUM_READ_DEMANDS) {
        let _ = root_shapes(reader, chunk).map_err(|e| format!("synth dir roots: {e}"))?;
    }
    let mut dir_work = DirectoryReadWork::default();
    let mut raw = Vec::new();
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
                if is_apfs_utf8_name(nb).is_none() {
                    return Ok(WaveOutcome::Unsupported(SynthUnsupported::ApfsIncompatible));
                }
                raw.push((local_i, nb.to_vec(), serial));
                counts[local_i] += 1;
            }
            after = page.continuation.map(|n| n.as_str().as_bytes().to_vec());
            if after.is_none() {
                break;
            }
        }
    }
    let mut out: Vec<Vec<DiscoveredEntry>> = counts.into_iter().map(Vec::with_capacity).collect();
    let (mut inode_work, mut attr_work) = (InodeReadWork::default(), AttributeReadWork::default());
    for chunk in raw.chunks(INODE_WAVE) {
        let serials: Vec<u64> = chunk.iter().map(|&(_, _, s)| s).collect();
        let values = lookup_many(reader, table, &serials, &mut inode_work)
            .map_err(|e| format!("synth values: {e}"))?;
        for ((local_i, name, serial), value) in chunk.iter().zip(values) {
            let value = value.ok_or_else(|| format!("missing inode {serial}"))?;
            let meta = portable_of(reader, value, &mut attr_work)?;
            if meta.mtime_seconds < 0 {
                return Ok(WaveOutcome::Unsupported(SynthUnsupported::Materializable));
            }
            out[*local_i].push(DiscoveredEntry {
                name: name.clone(),
                serial: *serial,
                value,
                meta,
            });
        }
    }
    Ok(WaveOutcome::Entries(out))
}

/// Returns file indices in BFS lexicographic order for Git repos (`.git/`), or
/// APFS DFS `readdir` hash order otherwise.
pub(super) fn order_files_for_apfs_readdir<'a>(
    dir_count: usize,
    dir_edges: impl Iterator<Item = (usize, usize, &'a [u8])>,
    file_edges: impl Iterator<Item = (usize, usize, &'a [u8])>,
    file_count: usize,
) -> Vec<usize> {
    let mut children: Vec<Vec<(u32, &'a [u8], bool, usize)>> = vec![Vec::new(); dir_count];
    for (pidx, cidx, name) in dir_edges {
        if pidx == 0 && name == b".git" {
            return (0..file_count).collect();
        }
        let h = apfs_utf8_name_hash(std::str::from_utf8(name).unwrap_or(""));
        children[pidx].push((h, name, true, cidx));
    }
    for (pidx, fidx, name) in file_edges {
        let h = apfs_utf8_name_hash(std::str::from_utf8(name).unwrap_or(""));
        children[pidx].push((h, name, false, fidx));
    }
    for list in &mut children {
        list.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    }
    let mut out = Vec::with_capacity(file_count);
    let mut stack = vec![(true, 0usize)];
    while let Some((is_dir, idx)) = stack.pop() {
        if is_dir {
            for &(_, _, c_is_dir, c_idx) in children[idx].iter().rev() {
                stack.push((c_is_dir, c_idx));
            }
        } else {
            out.push(idx);
        }
    }
    out
}
