//! A file edited at many places offers each new chunk the chunk it replaces
//! as its delta base. While those deltas win, the bases that lie in one pack
//! are read together. Once the trials of the file keep losing, its offers are
//! skipped and nothing of their bases is located or read, until one of them
//! wins again or the next file starts.
use crate::chains::ChainProvider;
use crate::metadata::MemoryMetadata;
use layerfs_content::{AdvisoryPredecessors, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::encoding::delta::losing::{LosingBases, LOSING_FILE_TRIALS};
use layerfs_storage::policy::DEPENDENCY_PACK_CACHE_BYTES;
use layerfs_storage::{port::PackPersistence, Storage, WriteOutcome};
use std::{collections::BTreeSet, sync::Arc};

const LENGTH: usize = 16 * 1024;
const CHUNKS: u64 = 200;

/// Incompressible bytes, distinct per seed.
fn noise(seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..LENGTH)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn chunk(raw: &[u8]) -> FinalizedObject {
    let canonical = layerfs_content::file::mapping::encode_chunk_object(raw).unwrap();
    FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
}

/// `raw` as the chunk that replaces `base`.
fn edited(raw: &[u8], base: &FinalizedObject) -> FinalizedObject {
    chunk(raw).with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
}

/// The last object of a file's construction.
fn file_state(seed: u64) -> FinalizedObject {
    let canonical = layerfs_content::object::codec::encode_bytes_object(&noise(seed)).unwrap();
    FinalizedObject::new(ObjectRole::FileState, canonical).unwrap()
}

fn save(provider: Arc<dyn PackPersistence>, objects: &[FinalizedObject]) -> WriteOutcome {
    let storage = Storage::new(provider).unwrap();
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap()
}

/// A Store that holds the chunks of `seeds`, in the order a file names them.
fn stored(seeds: std::ops::RangeInclusive<u64>) -> (Arc<MemoryMetadata>, Vec<FinalizedObject>) {
    let chunks: Vec<_> = seeds.map(|seed| chunk(&noise(seed))).collect();
    let metadata = Arc::new(MemoryMetadata::default());
    save(metadata.clone(), &chunks);
    metadata.acquired_pack_ids.lock().unwrap().clear();
    metadata.calls.lock().unwrap().clear();
    (metadata, chunks)
}

/// Every look-up of locations since [`stored`]: the ids each one names.
fn located(metadata: &MemoryMetadata) -> Vec<usize> {
    let calls = metadata.calls.lock().unwrap();
    let locates = calls.iter().filter(|(call, _)| *call == "locate");
    locates.map(|(_, ids)| *ids).collect()
}

/// Trials among `offers` of one file that all store FULL, no two of one base:
/// every one until the limit, then one after each gap of 1, 2, 4, 8, 8, ...
/// offers (at most 8, so a winning tail is met within 8 offers).
fn trials(offers: u64) -> u64 {
    let mut memo = LosingBases::new();
    let bases = (0..offers).map(|offer| {
        let mut id = [1; 32];
        id[..8].copy_from_slice(&offer.to_be_bytes());
        ObjectId::from_bytes(&id).unwrap()
    });
    let mut tried = 0;
    for base in bases {
        if memo.admits(base) {
            tried += 1;
            memo.note(base, false, false);
        }
    }
    tried
}

#[test]
fn the_bases_of_one_pack_are_read_together_while_their_deltas_win() {
    let (metadata, bases) = stored(1..=CHUNKS);
    let objects: Vec<_> = (1..=CHUNKS)
        .zip(&bases)
        .map(|(seed, base)| {
            let mut raw = noise(seed);
            raw[5_000..5_100].fill(7);
            edited(&raw, base)
        })
        .collect();
    let outcome = save(metadata.clone(), &objects);
    assert_eq!(outcome.delta.prefix_selected, CHUNKS, "{outcome:?}");
    assert_eq!(outcome.delta.losing_skipped, 0, "{outcome:?}");
    let read = metadata.acquired_pack_ids.lock().unwrap();
    let packs: BTreeSet<_> = read.iter().collect();
    assert!(packs.len() > 10, "the bases lie in several packs: {read:?}");
    assert_eq!(read.len(), packs.len(), "each pack is read once: {read:?}");
}

#[test]
fn a_file_whose_trials_keep_losing_reads_few_bases_and_the_next_file_starts_over() {
    assert_eq!(u64::from(LOSING_FILE_TRIALS) + 20, trials(CHUNKS));
    assert_eq!(u64::from(LOSING_FILE_TRIALS) + 87, trials(4 * CHUNKS));
    let (metadata, bases) = stored(1..=2 * CHUNKS);
    let mut objects: Vec<_> = (1..=2 * CHUNKS)
        .zip(&bases)
        .map(|(seed, base)| edited(&noise(1_000 + seed), base))
        .collect();
    objects.insert(CHUNKS as usize, file_state(3_000));
    objects.push(file_state(3_001));
    let outcome = save(metadata.clone(), &objects);
    // Both files make the same trials, though no base is offered twice.
    let tried = 2 * trials(CHUNKS);
    assert_eq!(outcome.delta.trials, tried, "{outcome:?}");
    assert_eq!(outcome.delta.full_losses, tried, "{outcome:?}");
    assert_eq!(outcome.delta.losing_skipped, 2 * CHUNKS - tried);
    let read = metadata.acquired_pack_ids.lock().unwrap().len() as u64;
    // The trials are spread over the file, so most read a pack of their own;
    // a skipped base is not read at all.
    assert!(read < tried, "{read} pack reads for {tried} trials");
}

#[test]
fn the_bases_of_skipped_offers_are_not_located() {
    // One file of 1,536 objects of 16 KiB: seven waves of a SQLite Save (a wave
    // is 4 MiB, 255 of these objects; the last wave has 6). The first wave is
    // located before any trial is known to lose, with every base it names; the
    // later ones with the bases of their retries only, all of them known ahead.
    let count = 3 * 512;
    let (metadata, bases) = stored(1..=count);
    let objects: Vec<_> = (1..=count)
        .zip(&bases)
        .map(|(seed, base)| edited(&noise(10_000 + seed), base))
        .collect();
    let outcome = save(metadata.clone(), &objects);
    assert_eq!(outcome.delta.trials, trials(count), "{outcome:?}");
    let located = located(&metadata);
    let named: usize = located.iter().sum();
    assert!(
        named as u64 <= count + 2 * count / 8 + 512 + 8,
        "{located:?}"
    );
    // One locate per wave (255 objects each) plus the re-plan inside the first
    // wave when it begins to lose; measured 7 calls, none of a single base.
    assert!(located.len() <= 8, "no base is located alone: {located:?}");
}

#[test]
fn a_losing_file_that_wins_again_misses_a_gap_of_deltas_at_most() {
    let (lost, won) = (300, 400);
    let (metadata, bases) = stored(1..=lost + won);
    let objects: Vec<_> = (1..=lost + won)
        .zip(&bases)
        .map(|(seed, base)| {
            let mut raw = noise(seed);
            match seed <= lost {
                true => raw = noise(1_000 + seed),
                false => raw[5_000..5_100].fill(7),
            }
            edited(&raw, base)
        })
        .collect();
    let outcome = save(metadata.clone(), &objects);
    // The winning tail starts at 301; the losing run's last retry is at 294 and
    // the next trial is at 303, so two winning offers are stored FULL and the
    // rest are stored as PREFIX (398 of 400).
    assert!(
        outcome.delta.prefix_selected >= won - 8,
        "{} of {won} deltas stored",
        outcome.delta.prefix_selected
    );
    let located = located(&metadata);
    assert!(located.len() <= 8, "no base is located alone: {located:?}");
}

#[test]
fn a_batching_provider_is_not_asked_for_the_bases_of_skipped_offers() {
    let count = 4 * CHUNKS;
    let (metadata, bases) = stored(1..=count);
    let mut provider = ChainProvider::new(metadata);
    provider.batched = true;
    let provider = Arc::new(provider);
    let objects: Vec<_> = (1..=count)
        .zip(&bases)
        .map(|(seed, base)| edited(&noise(10_000 + seed), base))
        .collect();
    let outcome = save(provider.clone(), &objects);
    assert_eq!(outcome.delta.trials, trials(count), "{outcome:?}");
    let asked: usize = provider
        .requests
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .map(|read| match read.ranges.is_empty() {
            true => read.pack.length,
            false => read.ranges.iter().map(|range| range.length).sum(),
        })
        .sum();
    // One page is planned before any of its trials is known to lose; past it
    // only the retries' groups are read. The bases are 12.8 MB and 119 trials
    // read 4.5 MB of them (about 38 KiB each); the 681 skipped offers' bases
    // are not asked. Bound: the pack cache plus 48 KiB per trial.
    let bound = DEPENDENCY_PACK_CACHE_BYTES + outcome.delta.trials as usize * 48 * 1024;
    assert!(
        asked <= bound,
        "{asked} bytes of bases read for {} trials",
        outcome.delta.trials
    );
}
