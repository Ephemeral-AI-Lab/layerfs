//! What the shared cache evicts is what was used longest ago, exactly, however
//! the kinds and sizes of its entries mix. Every use is replayed on an ordered
//! map of ages that gives each use a new age: an entry that is evicted too
//! early or kept too long shows as one demand more or less.
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_vfs::{CanonicalClient, FileLengths, WorkspaceResult};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

/// The least allowance with every part of the cache in use.
const ALLOWANCE: usize = 4 * 1024 * 1024;
const OBJECT_CHARGE: usize = 256;
const LENGTH_CHARGE: usize = 8 + 256;

/// An entry of the cache: the length of file `n`, or the body `n` of so many
/// bytes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Use {
    Length(u32),
    Body(u32, usize),
}
impl Use {
    fn charge(self) -> usize {
        match self {
            Self::Length(_) => LENGTH_CHARGE,
            Self::Body(_, bytes) => bytes + OBJECT_CHARGE,
        }
    }
}

/// Makes the body that is asked for, and counts what it is asked for.
#[derive(Default)]
struct Upstream {
    asked: AtomicU64,
    body: Mutex<Vec<u8>>,
}
impl AuthenticatedObjects for Upstream {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        assert_eq!(ids.len(), 1);
        self.asked.fetch_add(1, Ordering::Relaxed);
        Ok(vec![self.body.lock().unwrap().clone()])
    }
}
impl FileLengths for Upstream {
    fn file_length(&self, _: ObjectId) -> WorkspaceResult<u64> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        Ok(7)
    }
}

/// The cache beside the ordered map of ages it must agree with.
struct Replay {
    upstream: Arc<Upstream>,
    client: CanonicalClient,
    ids: HashMap<Use, ObjectId>,
    ages: BTreeMap<u64, Use>,
    held: HashMap<Use, u64>,
    clock: u64,
    charged: usize,
}
impl Replay {
    fn new() -> Self {
        let upstream = Arc::new(Upstream::default());
        Self {
            client: CanonicalClient::with_lengths(upstream.clone(), upstream.clone(), ALLOWANCE),
            upstream,
            ids: HashMap::new(),
            ages: BTreeMap::new(),
            held: HashMap::new(),
            clock: 0,
            charged: 0,
        }
    }
    /// Uses one entry and answers whether the cache had to ask for it.
    fn uses(&mut self, entry: Use) -> bool {
        let before = self.upstream.asked.load(Ordering::Relaxed);
        match entry {
            Use::Length(n) => {
                let id = *self
                    .ids
                    .entry(entry)
                    .or_insert_with(|| ObjectId::for_bytes(&n.to_be_bytes()));
                assert_eq!(self.client.file_length(id).unwrap(), 7);
            }
            Use::Body(n, bytes) => {
                let mut body = vec![b'b'; bytes];
                body[..4].copy_from_slice(&n.to_be_bytes());
                let id = *self
                    .ids
                    .entry(entry)
                    .or_insert_with(|| ObjectId::for_bytes(&body));
                *self.upstream.body.lock().unwrap() = body;
                assert_eq!(self.client.read_canonical(id).unwrap().len(), bytes);
            }
        }
        let asked = self.upstream.asked.load(Ordering::Relaxed) - before;
        assert_eq!(
            asked,
            u64::from(!self.model(entry)),
            "use {}: {entry:?}",
            self.clock
        );
        asked != 0
    }
    /// The same use on the ordered map; whether it held the entry.
    fn model(&mut self, entry: Use) -> bool {
        self.clock += 1;
        let last = self.held.insert(entry, self.clock);
        if let Some(age) = last {
            self.ages.remove(&age);
        } else {
            while self.charged > ALLOWANCE - entry.charge() {
                let (_, oldest) = self.ages.pop_first().unwrap();
                self.held.remove(&oldest).unwrap();
                self.charged -= oldest.charge();
            }
            self.charged += entry.charge();
        }
        self.ages.insert(self.clock, entry);
        last.is_some()
    }
    /// The cache holds as many entries and bytes as the map.
    fn agrees(&self) {
        let work = self.client.diagnostics().unwrap();
        assert_eq!(
            (
                work.charged_cache_bytes,
                work.cached_objects + work.file_lengths
            ),
            (self.charged, self.held.len())
        );
    }
}
/// Bodies of 8 to 32 KiB nobody used before, `bytes` in all.
fn new_chunks(replay: &mut Replay, next: &mut u32, bytes: usize) {
    let end = *next as usize;
    let mut read = 0;
    while read < bytes {
        let size = (8 + (*next as usize * 7) % 25) * 1024;
        assert!(replay.uses(Use::Body(*next, size)));
        *next += 1;
        read += size;
    }
    assert!(*next as usize > end);
}

/// A program walks the same tree again and again (`git status`, `find`, a
/// build) and reads large files in between: the lengths fit beside what comes
/// in between two walks, so only the first walk asks for them.
#[test]
fn lengths_in_constant_use_stay_beside_large_chunks() {
    for between in [ALLOWANCE / 4, ALLOWANCE / 2, ALLOWANCE * 3 / 4] {
        let (mut replay, mut next) = (Replay::new(), 0);
        for walk in 0..8 {
            let asked = (0..2_500).filter(|n| replay.uses(Use::Length(*n))).count();
            assert_eq!(asked, if walk == 0 { 2_500 } else { 0 }, "walk {walk}");
            new_chunks(&mut replay, &mut next, between);
            replay.agrees();
        }
    }
}

/// The other way round: large files are read again and again while new trees
/// are walked.
#[test]
fn chunks_in_constant_use_stay_beside_lengths() {
    for walked in [4_000, 8_000, 11_000] {
        let mut replay = Replay::new();
        for pass in 0..8 {
            let asked = (0..32).filter(|n| replay.uses(Use::Body(*n, 32 * 1024)));
            assert_eq!(asked.count(), if pass == 0 { 32 } else { 0 }, "pass {pass}");
            for n in 0..walked {
                assert!(replay.uses(Use::Length(pass * walked + n)));
            }
            replay.agrees();
        }
    }
}

/// Everything at once: a small set used most of the time, larger ones now and
/// then, of lengths and of bodies from 100 bytes to 64 KiB.
#[test]
fn a_mix_of_all_kinds_and_sizes_leaves_in_its_order_of_use() {
    let (mut replay, mut seed, mut asked) = (Replay::new(), 11_u64, 0);
    for step in 0..60_000 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let random = (seed >> 33) as u32;
        let from = [300, 300, 3_000, 30_000][random as usize % 4];
        let n = random / 32 % from;
        let entry = match random / 4 % 8 {
            0..=3 => Use::Length(n),
            4..=5 => Use::Body(n, 100 + n as usize % 400),
            6 => Use::Body(n, 4_096),
            _ => Use::Body(n % 400, 1_024 << (n % 7)),
        };
        asked += u32::from(replay.uses(entry));
        if step % 1_000 == 0 {
            replay.agrees();
        }
    }
    // Both happened often.
    assert!((10_000..50_000).contains(&asked), "{asked}");
}
