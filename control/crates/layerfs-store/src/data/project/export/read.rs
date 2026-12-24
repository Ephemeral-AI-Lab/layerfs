//! The export's readers: the whole files and links of one job in batched
//! demands, each larger file streamed in bounded demands. A file's records
//! and its metadata are emitted together, by the reader that read it.
use crate::data::project::init::tree::Record;
use layerfs_content::compare::bytes::same_content;
use layerfs_content::file::FileView;
use layerfs_content::filesystem::{
    name::symlink::SymlinkTarget,
    tree::attribute::{read_portable, AttributeReadWork, PortableMetadata},
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{AuthenticatedObjects, ObjectId};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_store_service::filesystem::cache::{batches_of, ROOTS};
use layerfs_store_service::lookup;
use layerfs_telemetry::timer::Timing;
use std::collections::{HashMap, HashSet};

use super::records::{Parts, Sink};
use super::walk::Counts;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// One file or symlink to write, with the comparison's entry at its path.
pub(super) struct Leaf {
    pub(super) rel: Vec<u8>,
    pub(super) value: InodeValue,
    pub(super) prior: Option<InodeValue>,
    /// A regular file's length: a shorter one's root holds its bytes.
    pub(super) length: u64,
}

/// The smallest whole-file cutoff: the unit a job's reading work counts in.
const WHOLE_FILE_UNIT: u64 = 128 << 10;

/// A unit of the export's reading, for the files and links directly in one
/// folder.
pub(super) enum Job {
    /// Whole files and links read in batches: never a file at or above the
    /// Store's whole-file threshold, unless its root says otherwise.
    Batch { folder: u64, leaves: Vec<Leaf> },
    /// One larger file, streamed in bounded demands.
    Large { folder: u64, leaf: Leaf },
}

impl Job {
    pub(super) fn folder(&self) -> u64 {
        match self {
            Self::Batch { folder, .. } | Self::Large { folder, .. } => *folder,
        }
    }

    /// Its reading work in whole files: one for each whole file or link, and
    /// one more for every [`WHOLE_FILE_UNIT`] of a larger file.
    pub(super) fn weight(&self) -> usize {
        self.leaves().iter().fold(0, |weight, leaf| {
            let larger = usize::try_from(leaf.length / WHOLE_FILE_UNIT).unwrap_or(usize::MAX);
            weight.saturating_add(1).saturating_add(larger)
        })
    }

    fn leaves(&self) -> &[Leaf] {
        match self {
            Self::Batch { leaves, .. } => leaves,
            Self::Large { leaf, .. } => std::slice::from_ref(leaf),
        }
    }
}

/// Reads one run of jobs through `reader` into `sink`: link targets in
/// batches of at most [`ROOTS`], then the whole files' roots up to [`ROOTS`]
/// and `4 MiB` a demand. The run's jobs are one folder page each, so a demand
/// reads the whole-file roots of several pages at once.
pub(super) fn read_run(
    run: &[Job],
    reader: &dyn AuthenticatedObjects,
    build: Option<(i64, u32)>,
    sink: &mut Sink<'_>,
) -> Result<Counts> {
    let mut parts = Parts::new(sink);
    let mut counts = Counts::default();
    match run {
        [Job::Large { leaf, .. }] => {
            counts.files += 1;
            counts.bytes += file(&mut parts, reader, leaf)?;
            meta(&mut parts, reader, leaf, build)?;
            parts.finished(run[0].folder());
        }
        _ => batch(run, reader, build, &mut parts, &mut counts)?,
    }
    parts.flush()?;
    Ok(counts)
}

fn batch(
    run: &[Job],
    reader: &dyn AuthenticatedObjects,
    build: Option<(i64, u32)>,
    parts: &mut Parts<'_, '_>,
    counts: &mut Counts,
) -> Result<()> {
    // A job ends with its last leaf's record.
    let mut left: Vec<usize> = run.iter().map(|job| job.leaves().len()).collect();
    let leaves: Vec<(usize, &Leaf)> = run
        .iter()
        .enumerate()
        .flat_map(|(job, job_leaves)| job_leaves.leaves().iter().map(move |leaf| (job, leaf)))
        .collect();
    let links: Vec<_> = leaves
        .iter()
        .copied()
        .filter(|(_, leaf)| leaf.value.kind == InodeKind::Symlink)
        .collect();
    if !links.is_empty() {
        let roots = unique(links.iter().map(|(_, leaf)| &leaf.value.content_root));
        let mut targets = HashMap::with_capacity(roots.len());
        for chunk in roots.chunks(ROOTS) {
            let canonical = reader
                .read_canonical_batch(chunk)
                .map_err(lookup::content)?;
            if canonical.len() != chunk.len() {
                return Err(lookup::failed("root cardinality"));
            }
            for (&root, canonical) in chunk.iter().zip(canonical) {
                targets.insert(
                    root,
                    SymlinkTarget::decode(&canonical).map_err(lookup::content)?,
                );
            }
        }
        for (job, leaf) in links {
            counts.symlinks += 1;
            let target = targets
                .get(&leaf.value.content_root)
                .expect("every link's target was read");
            parts.push(Record::Link {
                path: &leaf.rel,
                target: target.as_bytes(),
            })?;
            meta(parts, reader, leaf, build)?;
            done(parts, &mut left, run, job);
        }
    }
    let files: Vec<_> = leaves
        .iter()
        .copied()
        .filter(|(_, leaf)| leaf.value.kind == InodeKind::RegularFile)
        .collect();
    let lengths: Vec<u64> = files.iter().map(|(_, leaf)| leaf.length).collect();
    for window in batches_of(&lengths, ROOTS) {
        let roots = unique(
            files[window.clone()]
                .iter()
                .map(|(_, leaf)| &leaf.value.content_root),
        );
        let canonical = reader
            .read_canonical_batch(&roots)
            .map_err(lookup::content)?;
        if canonical.len() != roots.len() {
            return Err(lookup::failed("root cardinality"));
        }
        let mut views = HashMap::with_capacity(roots.len());
        for (root, canonical) in roots.into_iter().zip(canonical) {
            views.insert(
                root,
                FileView::from_canonical(root, canonical).map_err(lookup::content)?,
            );
        }
        for (job, leaf) in &files[window] {
            counts.files += 1;
            let view = &views[&leaf.value.content_root];
            counts.bytes += payload(parts, reader, leaf, view)?;
            meta(parts, reader, leaf, build)?;
            done(parts, &mut left, run, *job);
        }
    }
    Ok(())
}

/// `roots` without a repeat, in order.
fn unique<'a>(roots: impl Iterator<Item = &'a ObjectId>) -> Vec<ObjectId> {
    let (mut seen, mut unique) = (HashSet::new(), Vec::new());
    for root in roots {
        if seen.insert(*root) {
            unique.push(*root);
        }
    }
    unique
}

fn done(parts: &mut Parts<'_, '_>, left: &mut [usize], run: &[Job], job: usize) {
    left[job] -= 1;
    if left[job] == 0 {
        parts.finished(run[job].folder());
    }
}

/// A larger file: its root, then its records.
fn file(parts: &mut Parts<'_, '_>, reader: &dyn AuthenticatedObjects, leaf: &Leaf) -> Result<u64> {
    let canonical = reader
        .read_canonical(leaf.value.content_root)
        .map_err(lookup::content)?;
    let view =
        FileView::from_canonical(leaf.value.content_root, canonical).map_err(lookup::content)?;
    payload(parts, reader, leaf, &view)
}

/// A file's records from its open view: one empty piece, its whole bytes as
/// pieces, or a chunked file streamed piece by piece. Its length.
fn payload(
    parts: &mut Parts<'_, '_>,
    reader: &dyn AuthenticatedObjects,
    leaf: &Leaf,
    view: &FileView,
) -> Result<u64> {
    let len = view.logical_len();
    if len == 0 {
        parts.push(Record::Write {
            path: &leaf.rel,
            offset: 0,
            bytes: &[],
        })?;
        return Ok(0);
    }
    match view.whole_file_bytes().map_err(lookup::content)? {
        Some(bytes) => parts.write(&leaf.rel, 0, bytes)?,
        None => parts.stream(&leaf.rel, |parts| {
            Timing::disabled("export.file.read", |scope| {
                view.read_range(reader, 0..len, parts, scope)
            })
            .0
        })?,
    }
    Ok(len)
}

/// An entry's metadata record. With a comparison, an entry whose content
/// equals the prior snapshot's keeps its mtime; every other takes the
/// caller's clock.
fn meta(
    parts: &mut Parts<'_, '_>,
    reader: &dyn AuthenticatedObjects,
    leaf: &Leaf,
    build: Option<(i64, u32)>,
) -> Result<()> {
    let mut time = build;
    if let (Some(clock), Some(prior)) = (build, leaf.prior.as_ref()) {
        let (equal, _) = Timing::disabled("export.compare", |timing| {
            same_content(reader, prior, &leaf.value, u64::MAX, timing.child("bytes"))
        });
        time = Some(if equal.map_err(lookup::content)? {
            let meta = portable(reader, prior)?;
            (meta.mtime_seconds, meta.mtime_nanoseconds)
        } else {
            clock
        });
    }
    let meta = portable(reader, &leaf.value)?;
    let (seconds, nanoseconds) = time.unwrap_or((meta.mtime_seconds, meta.mtime_nanoseconds));
    parts.push(Record::Meta {
        path: &leaf.rel,
        mode: meta.mode,
        seconds,
        nanoseconds,
        evidence: None,
    })
}

/// A folder's own metadata record, which follows everything below it.
pub(super) fn folder_meta(
    rel: &[u8],
    value: &InodeValue,
    reader: &dyn AuthenticatedObjects,
) -> Result<Vec<u8>> {
    let meta = portable(reader, value)?;
    let mut part = Vec::new();
    Record::Meta {
        path: rel,
        mode: meta.mode,
        seconds: meta.mtime_seconds,
        nanoseconds: meta.mtime_nanoseconds,
        evidence: None,
    }
    .encode(&mut part);
    Ok(part)
}

fn portable(reader: &dyn AuthenticatedObjects, value: &InodeValue) -> Result<PortableMetadata> {
    read_portable(
        reader,
        value.metadata_root,
        value.kind,
        &mut AttributeReadWork::default(),
    )
    .map_err(lookup::content)
}
