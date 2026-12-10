//! Two-pass pipelined large-file construction for direct APFSX Commits,
//! checking Guard-F1 whole-file BLAKE3 `file_roots` deduplication first and
//! overlapping 4 MiB kernel readahead and BLAKE3 hashing with Gear CDC chunking
//! on the single Commit construction thread when content is new.
use super::commit::{content_err, flush_digests, open_read_file};
use crate::store::{CommitError, DirectConstruct};
use blake3::hazmat::{
    merge_subtrees_non_root, merge_subtrees_root, ChainingValue, HasherExt, Mode,
};
use layerfs_content::{
    file::{construct_stream, ConstructedFile},
    ContentError, FinalizedConsumer, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{FileDigestRow, FILE_DIGEST_WINDOW};
use std::{
    fs::{self, File, Permissions},
    io::{self, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::{FileExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Mutex,
    },
};

const HASH_BUF_BYTES: usize = 1024 * 1024;
const LARGE_READ_BYTES: usize = 4 * 1024 * 1024;
const LARGE_OVERLAP_MIN: u64 = 4 * 1024 * 1024;
const HASH_WORKERS_MAX: usize = 8;

pub(super) fn construct_large_file(
    path: &Path,
    mode: u32,
    expected_size: u64,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
) -> Result<ObjectId, CommitError> {
    let (mut file, restore) =
        open_read_file(path, mode).map_err(|_| content_err(ContentError::Io))?;
    layerfs_os::process::enable_readahead(&file);
    let res = (|| -> Result<ObjectId, CommitError> {
        let (digest, actual_len) =
            hash_file_pass1(&mut file, expected_size).map_err(|_| content_err(ContentError::Io))?;
        let existing = ctx
            .digests
            .file_roots(&[(digest, actual_len)])
            .map_err(CommitError::Workspace)?;
        if let Some(Some(raw)) = existing.into_iter().next() {
            return ObjectId::from_bytes(&raw).map_err(content_err);
        }

        file.seek(SeekFrom::Start(0))
            .map_err(|_| content_err(ContentError::Io))?;
        let (built, digest2, read_len) = if actual_len >= LARGE_OVERLAP_MIN {
            construct_stream_pipelined(&mut file, ctx, consumer)?
        } else {
            construct_stream_sync_hash(&mut file, ctx, consumer)?
        };
        if built.logical_len == read_len {
            pending_digests.push(FileDigestRow {
                root: built.root.to_bytes(),
                length: built.logical_len,
                digest: digest2,
            });
            if pending_digests.len() >= FILE_DIGEST_WINDOW {
                flush_digests(ctx, pending_digests)?;
            }
        }
        Ok(built.root)
    })();
    drop(file);
    if let Some((orig_mode, m_s, m_ns)) = restore {
        let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(path, m_s, m_ns);
    }
    res
}

fn fill_buf(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn hash_file_inline(file: &mut File) -> io::Result<([u8; 32], u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    let mut actual_len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        actual_len += n as u64;
    }
    Ok((*hasher.finalize().as_bytes(), actual_len))
}

fn read_at_full(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<usize> {
    let mut total = 0usize;
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn fold_blake3_non_root(cvs: &[ChainingValue]) -> ChainingValue {
    if cvs.len() == 1 {
        return cvs[0];
    }
    let split = 1usize << (usize::BITS - 1 - (cvs.len() - 1).leading_zeros());
    let left = fold_blake3_non_root(&cvs[..split]);
    let right = fold_blake3_non_root(&cvs[split..]);
    merge_subtrees_non_root(&left, &right, Mode::Hash)
}

fn fold_blake3_root(cvs: &[ChainingValue]) -> [u8; 32] {
    let split = 1usize << (usize::BITS - 1 - (cvs.len() - 1).leading_zeros());
    let left = fold_blake3_non_root(&cvs[..split]);
    let right = fold_blake3_non_root(&cvs[split..]);
    *merge_subtrees_root(&left, &right, Mode::Hash).as_bytes()
}

fn hash_file_pass1(file: &mut File, expected_size: u64) -> io::Result<([u8; 32], u64)> {
    let actual_len = file.metadata().map(|m| m.len()).unwrap_or(expected_size);
    if actual_len <= LARGE_READ_BYTES as u64 {
        return hash_file_inline(file);
    }
    let num_blocks = actual_len.div_ceil(LARGE_READ_BYTES as u64) as usize;
    let workers = num_blocks.min(HASH_WORKERS_MAX);
    let next_blk = AtomicUsize::new(0);
    let short_read = AtomicBool::new(false);
    let slots: Mutex<Vec<Option<ChainingValue>>> = Mutex::new(vec![None; num_blocks]);
    let first_err: Mutex<Option<io::Error>> = Mutex::new(None);
    let file_ref: &File = &*file;

    let all_spawned = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let Ok(h) = std::thread::Builder::new()
                .name(format!("layerfs-apfs-hash-{w}"))
                .spawn_scoped(s, || {
                    let mut buf = vec![0u8; LARGE_READ_BYTES];
                    loop {
                        if short_read.load(Ordering::Relaxed) {
                            break;
                        }
                        let blk = next_blk.fetch_add(1, Ordering::Relaxed);
                        if blk >= num_blocks {
                            break;
                        }
                        let offset = (blk as u64) * (LARGE_READ_BYTES as u64);
                        let want = (actual_len - offset).min(LARGE_READ_BYTES as u64) as usize;
                        match read_at_full(file_ref, &mut buf[..want], offset) {
                            Ok(got) if got == want => {
                                let mut hasher = blake3::Hasher::new();
                                hasher.set_input_offset(offset);
                                hasher.update(&buf[..want]);
                                let cv = hasher.finalize_non_root();
                                if let Ok(mut guard) = slots.lock() {
                                    guard[blk] = Some(cv);
                                }
                            }
                            Ok(_) => {
                                short_read.store(true, Ordering::Relaxed);
                                break;
                            }
                            Err(e) => {
                                short_read.store(true, Ordering::Relaxed);
                                if let Ok(mut eg) = first_err.lock() {
                                    if eg.is_none() {
                                        *eg = Some(e);
                                    }
                                }
                                break;
                            }
                        }
                    }
                })
            else {
                short_read.store(true, Ordering::Relaxed);
                return false;
            };
            handles.push(h);
        }
        for h in handles {
            if h.join().is_err() {
                short_read.store(true, Ordering::Relaxed);
            }
        }
        true
    });

    if let Some(err) = first_err.into_inner().unwrap_or(None) {
        return Err(err);
    }
    let post_len = file.metadata().map(|m| m.len()).unwrap_or(actual_len);
    if all_spawned && !short_read.load(Ordering::Relaxed) && post_len == actual_len {
        let collected: Option<Vec<ChainingValue>> = slots
            .into_inner()
            .ok()
            .and_then(|v| v.into_iter().collect());
        if let Some(cvs) = collected {
            return Ok((fold_blake3_root(&cvs), actual_len));
        }
    }
    file.seek(SeekFrom::Start(0))?;
    hash_file_inline(file)
}

fn construct_stream_sync_hash(
    file: &mut File,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
) -> Result<(ConstructedFile, [u8; 32], u64), CommitError> {
    let mut reader = HashingReader {
        inner: BufReader::with_capacity(HASH_BUF_BYTES, file),
        hasher: blake3::Hasher::new(),
        len: 0,
    };
    let built = Timing::disabled("apfs.commit.large", |scope| {
        construct_stream(
            ctx.policy,
            ctx.capacities,
            &mut reader,
            consumer,
            scope.child("file"),
        )
    })
    .0
    .map_err(content_err)?;
    let d = *reader.hasher.finalize().as_bytes();
    Ok((built, d, reader.len))
}

fn construct_stream_pipelined(
    file: &mut File,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
) -> Result<(ConstructedFile, [u8; 32], u64), CommitError> {
    let (data_tx, data_rx) = mpsc::sync_channel::<io::Result<(Vec<u8>, usize)>>(3);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(4);
    for _ in 0..4 {
        let _ = free_tx.send(vec![0u8; LARGE_READ_BYTES]);
    }
    let file_ref = &mut *file;
    let spawned = std::thread::scope(|s| {
        let Ok(io_handle) = std::thread::Builder::new()
            .name("layerfs-apfs-large-io".to_owned())
            .spawn_scoped(s, move || -> ([u8; 32], u64) {
                let mut hasher = blake3::Hasher::new();
                let mut hashed_len = 0u64;
                while let Ok(mut buf) = free_rx.recv() {
                    match fill_buf(file_ref, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            hasher.update(&buf[..n]);
                            hashed_len += n as u64;
                            if data_tx.send(Ok((buf, n))).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = data_tx.send(Err(e));
                            break;
                        }
                    }
                }
                (*hasher.finalize().as_bytes(), hashed_len)
            })
        else {
            return None;
        };

        let mut reader = PipelinedReader {
            data_rx: Some(data_rx),
            free_tx: Some(free_tx),
            current: None,
            len: 0,
        };
        let built = Timing::disabled("apfs.commit.large", |scope| {
            construct_stream(
                ctx.policy,
                ctx.capacities,
                &mut reader,
                consumer,
                scope.child("file"),
            )
        })
        .0
        .map_err(content_err);
        let read_len = reader.len;
        drop(reader);
        let (digest, hashed_len) = match io_handle.join() {
            Ok(pair) => pair,
            Err(_) => return Some(Err(content_err(ContentError::Io))),
        };
        let verified_len = if read_len == hashed_len {
            read_len
        } else {
            u64::MAX
        };
        Some(built.map(|b| (b, digest, verified_len)))
    });
    match spawned {
        Some(res) => res,
        None => construct_stream_sync_hash(file, ctx, consumer),
    }
}

type ReadChunk = io::Result<(Vec<u8>, usize)>;

struct PipelinedReader {
    data_rx: Option<mpsc::Receiver<ReadChunk>>,
    free_tx: Option<mpsc::SyncSender<Vec<u8>>>,
    current: Option<(Vec<u8>, usize, usize)>,
    len: u64,
}

impl Read for PipelinedReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if let Some((ref buf, ref mut pos, end)) = self.current {
            if *pos < end {
                let take = (end - *pos).min(out.len());
                out[..take].copy_from_slice(&buf[*pos..*pos + take]);
                *pos += take;
                self.len += take as u64;
                return Ok(take);
            }
        }
        if let Some((old_buf, _, _)) = self.current.take() {
            if let Some(ref tx) = self.free_tx {
                let _ = tx.send(old_buf);
            }
        }
        let Some(ref rx) = self.data_rx else {
            return Ok(0);
        };
        match rx.recv() {
            Ok(Ok((buf, n))) => {
                let take = n.min(out.len());
                out[..take].copy_from_slice(&buf[..take]);
                self.len += take as u64;
                self.current = Some((buf, take, n));
                Ok(take)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Ok(0),
        }
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    len: u64,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.len += n as u64;
        }
        Ok(n)
    }
}
