//! The copies read passthrough serves (layerfs-project#413): a copy is
//! renamed only complete and at its content's length, a gap fill runs only
//! when it is worth its Store reads and stops when the mount ends, a copy
//! keeps a reserve free on its disk, a copy registered as a backing file
//! is never evicted, an evicted copy leaves the directory at once and is
//! unlinked off the caller, and copies nobody writes to stop counting
//! against the copies being written at once.
use layerfs_fuse::passthrough::{room, worth_filling, ContentCache, Source, FILL_GAPS};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

fn directory(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-copies-{name}-{}", std::process::id()))
}
fn bytes(seed: u8, length: u64) -> Vec<u8> {
    (0..length)
        .map(|at| (at as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}
/// Committed bytes in memory; each read counted, and the mount ended after
/// the first when `ends` is set.
struct Memory {
    data: Vec<u8>,
    reads: Arc<AtomicUsize>,
    ends: Option<Arc<AtomicBool>>,
}
impl Source for Memory {
    fn length(&mut self) -> io::Result<u64> {
        Ok(self.data.len() as u64)
    }
    fn read(&mut self, offset: u64, length: u64, into: &mut dyn Write) -> io::Result<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if let Some(ends) = &self.ends {
            ends.store(true, Ordering::SeqCst);
        }
        into.write_all(&self.data[offset as usize..(offset + length) as usize])
    }
}
/// Waits for the copy of `content` to be renamed or removed.
fn settled(cache: &ContentCache, content: &[u8; 32]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while cache.temporary(content).is_some() {
        assert!(Instant::now() < deadline, "the fill never settled");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_copy_is_renamed_only_complete_and_at_its_contents_length() {
    let directory = directory("length");
    let cache = ContentCache::at(&directory, GIB).unwrap();
    let (a, length) = ([1; 32], 2 * MIB);
    let data = bytes(1, length + 4096);
    let partial = cache.partial(a, length).expect("a copy starts");
    assert_eq!(partial.length(), length);
    // A READ reply past the content's length is never written.
    cache.tee(&partial, 0, &data);
    assert_eq!(cache.held(&a), None, "bytes past the content written");
    cache.tee(&partial, 0, &data[..length as usize]);
    assert_eq!(cache.held(&a), Some(length));
    assert!(fs::read(cache.path(&a)).unwrap() == data[..length as usize]);
    assert!(!cache.leave(&partial));

    // A complete copy whose file is not the content's length is removed.
    let b = [2; 32];
    let partial = cache.partial(b, length).expect("a second copy starts");
    cache.tee(&partial, 0, &data[..MIB as usize]);
    let temporary = cache.temporary(&b).expect("being written");
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&temporary)
        .unwrap()
        .set_len(length + 1)
        .unwrap();
    cache.tee(&partial, MIB, &data[MIB as usize..length as usize]);
    assert_eq!(cache.held(&b), None, "a copy of the wrong size kept");
    assert!(!temporary.exists() && !cache.path(&b).exists());
    assert!(!cache.leave(&partial));
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_gap_fill_runs_only_when_worth_its_store_reads() {
    // At least half the file written, or at most FILL_GAPS missing.
    assert!(worth_filling(32 * MIB, 16 * MIB));
    assert!(!worth_filling(64 * MIB, 40 * MIB));
    assert!(worth_filling(16 * MIB, FILL_GAPS));
    assert!(!worth_filling(16 * MIB, FILL_GAPS + 1));
    assert!(worth_filling(GIB, GIB / 2));

    // A reader that read 1 MiB of 32 closes: the copy is dropped.
    let directory = directory("drop");
    let cache = ContentCache::at(&directory, GIB).unwrap();
    let (c, length) = ([3; 32], 32 * MIB);
    let partial = cache.partial(c, length).unwrap();
    cache.tee(&partial, 0, &bytes(3, MIB));
    assert!(!cache.leave(&partial), "a fill for 31 of 32 MiB");
    assert!(cache.temporary(&c).is_none());
    assert_eq!(cache.held(&c), None);
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_gap_fill_completes_the_copy_and_stops_when_the_mount_ends() {
    let directory = directory("fill");
    let cache = ContentCache::at(&directory, GIB).unwrap();
    let length = 32 * MIB;

    // Half written by READ replies; the fill reads the other 16 MiB.
    let (d, data) = ([4; 32], bytes(4, length));
    let partial = cache.partial(d, length).unwrap();
    cache.tee(&partial, 0, &data[..(16 * MIB) as usize]);
    assert!(cache.leave(&partial));
    let reads = Arc::new(AtomicUsize::new(0));
    let source = Memory {
        data: data.clone(),
        reads: reads.clone(),
        ends: None,
    };
    cache.fill(partial, Box::new(source), Arc::new(AtomicBool::new(false)));
    settled(&cache, &d);
    assert_eq!(cache.held(&d), Some(length));
    assert!(fs::read(cache.path(&d)).unwrap() == data, "filled bytes");
    assert_eq!(reads.load(Ordering::SeqCst), 2, "two 8 MiB pieces");

    // The mount ends during the first piece: no second, no copy.
    let (e, data) = ([5; 32], bytes(5, length));
    let partial = cache.partial(e, length).unwrap();
    cache.tee(&partial, 0, &data[..(16 * MIB) as usize]);
    assert!(cache.leave(&partial));
    let (reads, ended) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let source = Memory {
        data,
        reads: reads.clone(),
        ends: Some(ended.clone()),
    };
    cache.fill(partial, Box::new(source), ended);
    settled(&cache, &e);
    assert_eq!(cache.held(&e), None, "a copy kept after its mount ended");
    assert!(!cache.path(&e).exists());
    assert_eq!(reads.load(Ordering::SeqCst), 1, "read on after the end");
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_copy_keeps_a_reserve_free_on_its_disk() {
    // The copy and max(1 GiB, a tenth of the disk) must be free.
    assert!(room(GIB, 2 * GIB, 10 * GIB));
    assert!(!room(GIB, 2 * GIB - 1, 10 * GIB));
    assert!(!room(GIB, 3 * GIB, 30 * GIB));
    assert!(room(GIB, 4 * GIB, 30 * GIB));
}

/// A complete copy of `content`, `MIB` long.
fn complete(cache: &ContentCache, content: [u8; 32]) {
    let partial = cache.partial(content, MIB).expect("a copy starts");
    cache.tee(&partial, 0, &bytes(content[0], MIB));
    assert!(!cache.leave(&partial));
    assert_eq!(cache.held(&content), Some(MIB));
}

#[test]
fn a_copy_in_use_as_a_backing_file_is_never_evicted() {
    let directory = directory("evict");
    let cache = ContentCache::at(&directory, 3 * MIB).unwrap();
    let (a, b, c, d, e) = ([11; 32], [12; 32], [13; 32], [14; 32], [15; 32]);
    for content in [a, b, c] {
        complete(&cache, content);
    }
    // The oldest copy backs an inode: the next oldest goes instead.
    let used = cache.in_use(a);
    complete(&cache, d);
    assert_eq!(cache.held(&a), Some(MIB));
    assert!(cache.path(&a).exists(), "a backing file unlinked");
    assert_eq!(cache.held(&b), None);
    assert!(!cache.path(&b).exists());
    // Released, it is the oldest again.
    drop(used);
    complete(&cache, e);
    assert_eq!(cache.held(&a), None);
    assert!(!cache.path(&a).exists());
    for content in [c, d, e] {
        assert_eq!(cache.held(&content), Some(MIB));
    }
    // The evicted copies were renamed aside, then unlinked by the cache's
    // unlink thread: nothing of them stays.
    let deadline = Instant::now() + Duration::from_secs(30);
    while fs::read_dir(&directory).unwrap().count() > 3 {
        assert!(Instant::now() < deadline, "evicted copies never unlinked");
        thread::sleep(Duration::from_millis(5));
    }
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn copies_nobody_writes_to_stop_counting_against_the_limit() {
    let directory = directory("stale");
    let cache = ContentCache::at(&directory, GIB).unwrap();
    let (a, b, c) = ([21; 32], [22; 32], [23; 32]);
    // Two readers hold files open and read nothing more.
    let first = cache.partial(a, 2 * MIB).expect("a first copy");
    cache.tee(&first, 0, &bytes(21, MIB));
    let second = cache.partial(b, 2 * MIB).expect("a second copy");
    assert!(
        cache.partial(c, 2 * MIB).is_none(),
        "a third copy while two are written"
    );
    assert!(!cache.may_start(&c, 2 * MIB));
    thread::sleep(Duration::from_millis(5_200));
    assert!(cache.may_start(&c, 2 * MIB), "stale copies still count");
    let third = cache.partial(c, 2 * MIB).expect("a copy beside stale ones");
    // The stale ones still complete when their readers read on.
    cache.tee(&first, MIB, &bytes(21, 2 * MIB)[MIB as usize..]);
    assert_eq!(cache.held(&a), Some(2 * MIB));
    for partial in [&first, &second, &third] {
        if cache.leave(partial) {
            cache.abandon(partial);
        }
    }
    fs::remove_dir_all(&directory).unwrap();
}
