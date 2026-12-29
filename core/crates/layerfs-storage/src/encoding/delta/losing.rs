//! Which delta trials a Save leaves out, because the ones before them lost.

use std::collections::BTreeMap;

use layerfs_content::ObjectId;

/// Consecutive lost trials against one chunk base after which a Save starts
/// skipping that base.
pub const LOSING_BASE_TRIALS: u32 = 8;
/// A trial against a chunk base counts as won for [`LosingBases`] only when
/// its PREFIX record is at least 1/8 smaller than the FULL record. Every chunk
/// of a log append is offered the old last chunk; on a 100 MiB log append
/// those deltas saved about 1% each (at most 5%), not worth a base read and a
/// second compression per chunk. An edited chunk's delta against the chunk it
/// replaces, or text repeating its base's phrases, saves far more.
pub const LOSING_BASE_MIN_SAVING: usize = 8;
/// Largest gap, as a power of two, between two trials of a losing base.
const LOSING_BASE_MAX_GAP_LOG2: u32 = 16;
/// Consecutive lost trials in one file, whatever their bases, after which a
/// Save starts skipping that file's offers. Chunks offered different bases
/// say less about each other than chunks offered one base, so it takes four
/// times as many: where one offer in ten wins, thirty-two losses in a row are
/// one run in thirty.
pub const LOSING_FILE_TRIALS: u32 = 32;
/// Largest gap, as a power of two, between two trials of a losing file. The
/// next part of the file may win again: at most 8 of its chunks, about 160 KB
/// of the file, go without a trial before one of them shows it. A wider gap
/// (64 was tried) misses the whole winning tail of a file that starts with
/// incompressible bytes and later repeats its base: at most 8 winning chunks
/// may be stored FULL instead of PREFIX, never a run of 60 (rule D).
const LOSING_FILE_MAX_GAP_LOG2: u32 = 3;
/// Live entries of the per-save losing-base memo.
const LOSING_BASE_ENTRIES: usize = 4_096;

/// Per-save memo of chunk delta bases whose trials keep losing.
///
/// A content hint names the same base for many chunks when nothing in the
/// base overlaps them: every chunk appended past the old end of a file is
/// offered the old file's last chunk. Text repeating that tail's phrases wins
/// its trials; incompressible bytes lose every one, each after a base read and
/// a compression. A win saving less than 1/[`LOSING_BASE_MIN_SAVING`] of the
/// FULL record counts as a loss here, though the smaller record is still
/// stored. After [`LOSING_BASE_TRIALS`] consecutive losses against one
/// base, a chunk offered it is stored FULL without a trial, and the base is
/// tried again after a gap that doubles with every further loss, up to
/// 2^16 offers. A win forgets the base, so trials resume at once. The memo
/// changes which records a Save stores, never what an object is: a hint is
/// advisory.
///
/// A file written at many places offers each new chunk the one it replaces,
/// so no base is offered often. The memo therefore also counts the trials in a
/// row of the file at hand that stored FULL, over all its bases: after
/// [`LOSING_FILE_TRIALS`] the file's offers are skipped and retried in the
/// same way, after gaps of at most 8 offers, until one stores a PREFIX or the
/// file ends. A stored PREFIX ends that run however small a saving it makes:
/// a file whose old bytes help stores the same deltas the base build stores
/// (rule D), and only trials that stored FULL count towards skipping a file.
#[derive(Debug, Default)]
pub struct LosingBases {
    /// The run of each base.
    bases: BTreeMap<ObjectId, Losses>,
    /// The run of the file at hand.
    file: Losses,
}

/// The offers between the one being decided and one ahead of it, whose
/// outcomes are still open ([`LosingBases::certain`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Pending {
    /// Offers in the file of the one ahead.
    file: u32,
    /// Whether that file starts among them.
    fresh: bool,
    /// Offers of its base.
    base: u32,
}

impl Pending {
    /// One more offer, of the same base as the one ahead when `same`.
    pub fn offer(&mut self, same: bool) {
        self.file = self.file.saturating_add(1);
        self.base = self.base.saturating_add(u32::from(same));
    }

    /// The same place with no outcome open: as if none of them lost.
    pub(crate) fn lost_none(self) -> Self {
        let fresh = self.fresh;
        Self {
            fresh,
            ..Self::default()
        }
    }

    /// The offers after this are the next file's.
    pub fn end_file(&mut self) {
        (self.file, self.fresh) = (0, true);
    }
}

/// Trials lost in a row, and the offers still to skip for them.
#[derive(Clone, Copy, Debug, Default)]
struct Losses {
    trials: u32,
    skip: u32,
}

impl Losses {
    /// Whether the next offer is tried; false counts one skipped offer.
    fn admits(&mut self) -> bool {
        let admitted = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        admitted
    }

    /// Whether the offer after `pending` open ones is tried even if all of
    /// those lose.
    fn certain(&self, pending: u32, limit: u32) -> bool {
        self.skip == 0 && (pending == 0 || self.trials.saturating_add(pending) < limit)
    }

    /// Counts one more loss; from the `limit`th on, a gap follows it.
    fn add(&mut self, limit: u32, max_gap_log2: u32) {
        self.trials = self.trials.saturating_add(1);
        if self.trials >= limit {
            self.skip = 1 << (self.trials - limit).min(max_gap_log2);
        }
    }
}

impl LosingBases {
    /// Empty memo.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a chunk offered `base` is tried; false counts one skipped offer.
    pub fn admits(&mut self, base: ObjectId) -> bool {
        let by_file = self.file.admits();
        let by_base = self.bases.get_mut(&base).is_none_or(Losses::admits);
        by_file && by_base
    }

    /// Records the outcome of one trial against `base`. `prefix_stored` says
    /// whether a PREFIX record was stored, however small its saving; `won`
    /// whether that saving is at least 1/[`LOSING_BASE_MIN_SAVING`] of the
    /// FULL record. The per-base memo counts only a `won` trial as a win (as
    /// the base build did); the per-file run ends at any stored PREFIX, so a
    /// file whose old bytes help is never skipped (rule D).
    pub fn note(&mut self, base: ObjectId, prefix_stored: bool, won: bool) {
        if prefix_stored {
            self.file = Losses::default();
        } else {
            self.file.add(LOSING_FILE_TRIALS, LOSING_FILE_MAX_GAP_LOG2);
        }
        if won {
            self.bases.remove(&base);
            return;
        }
        if self.bases.len() >= LOSING_BASE_ENTRIES && !self.bases.contains_key(&base) {
            // Bounded live capacity: the memo is dropped whole rather than grown.
            self.bases.clear();
        }
        let losses = self.bases.entry(base).or_default();
        losses.add(LOSING_BASE_TRIALS, LOSING_BASE_MAX_GAP_LOG2);
    }

    /// Whether a chunk offered `base` is tried whatever the `open` offers
    /// before it turn out to be: then its trial can be prepared ahead and is
    /// never one this memo leaves out. Changes nothing.
    pub fn certain(&self, base: ObjectId, open: Pending) -> bool {
        let file = match open.fresh {
            true => Losses::default(),
            false => self.file,
        };
        let losses = self.bases.get(&base).copied().unwrap_or_default();
        file.certain(open.file, LOSING_FILE_TRIALS) && losses.certain(open.base, LOSING_BASE_TRIALS)
    }

    /// Starts the next file: the losses of the last one say nothing about it.
    pub fn end_file(&mut self) {
        self.file = Losses::default();
    }

    /// Whether the file at hand keeps losing (its last trials stored FULL),
    /// so that its offers are skipped but for a trial now and then.
    pub(crate) fn file_keeps_losing(&self) -> bool {
        self.file.trials >= LOSING_FILE_TRIALS
    }

    /// Which of the offers to come are tried, when the trials among them go
    /// on as the last ones went.
    pub(crate) fn forecast(&self) -> Forecast {
        Forecast(self.file)
    }
}

/// [`LosingBases`] ahead of its trials: in a file that keeps losing, the
/// trials between the skipped offers are taken to lose too; in any other file
/// every offer is taken to be tried.
pub(crate) struct Forecast(Losses);

impl Forecast {
    /// Whether the file's next offer is tried.
    pub(crate) fn tries(&mut self) -> bool {
        let tried = self.0.admits();
        if tried && self.0.trials >= LOSING_FILE_TRIALS {
            self.0.add(LOSING_FILE_TRIALS, LOSING_FILE_MAX_GAP_LOG2);
        }
        tried
    }

    /// The next offer is of the next file.
    pub(crate) fn end_file(&mut self) {
        self.0 = Losses::default();
    }
}
