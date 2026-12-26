//! Runs: files read one after the other in the order of their inode numbers
//! (layerfs-project#412).
//!
//! A small file is fetched with those after it in its folder while their names
//! are remembered ([`super::streams`]). A tree of more names than their
//! allowance holds is read again without them: nothing lists a folder again
//! whose files' lengths are known, or whose names the kernel has kept. An
//! import numbers the files of a tree in the order a walk reads them, so the
//! inode table then tells which files follow. A read that skips small files,
//! goes back, or jumps to another place is not part of a run.
use crate::base::streams::{Binding, SIBLING_RAMP_MAX, SIBLING_RAMP_START};
use std::{collections::VecDeque, ops::Range};

/// Runs followed, the least recently read dropped first: two for each
/// Workspace of a daemon, 64 bytes each.
const RUNS: usize = 32;
/// Numbers between two files of a run at most: those of links and empty
/// files, which no read comes to. As many before the last file read, a read
/// still belongs to its run: that of a second reader at the same place.
const GAP: u64 = 16;
/// The first file of a run that brings the ones after it. A reader that takes
/// two files here and there, or the first few of each folder, has stopped
/// before it: what an earlier file brought would hardly ever be read.
const FIRST_AHEAD: usize = 4;

struct Run {
    /// The file read last.
    last: Binding,
    /// How many files it read, one after the other.
    read: usize,
    /// The first number none of its batches looked at; 0 before the first.
    next: u64,
    /// Files its batches fetched that no read came to yet.
    waiting: usize,
}
impl Run {
    const fn new(last: Binding) -> Self {
        Self {
            last,
            read: 1,
            next: 0,
            waiting: 0,
        }
    }
    fn holds(&self, (root, serial): Binding) -> bool {
        let (own, last) = self.last;
        own == root && last <= serial + GAP && serial <= self.next.max(last) + GAP
    }
    fn read(&mut self, file: Binding) {
        let last = self.last.1;
        if file.1 <= last {
            return;
        }
        if self.next == 0 && file.1 != last + 1 {
            *self = Self::new(file);
            return;
        }
        if file.1 < self.next {
            self.waiting = self.waiting.saturating_sub(1);
        }
        self.last = file;
        self.read += 1;
    }
}

/// The runs of all clients of one cache.
#[derive(Default)]
pub(crate) struct Runs(VecDeque<Run>);
impl Runs {
    /// Counts `file`, read from its start, in its run, or begins one with it.
    pub(super) fn read(&mut self, file: Binding) {
        let at = self.0.iter().rposition(|run| run.holds(file));
        let mut run = at
            .and_then(|at| self.0.remove(at))
            .unwrap_or(Run::new(file));
        run.read(file);
        self.0.push_back(run);
        if self.0.len() > RUNS {
            self.0.pop_front();
        }
    }
    /// The numbers to look at for the files to fetch with the small file
    /// `file`, just counted, which the cache lacks: from the first one its run
    /// has not looked at to as many from `file` on as the run has read files,
    /// within the ramp of a folder's batches; and whether the run is a long
    /// one, which has read as many as the largest of them. None for the files
    /// of a run before [`FIRST_AHEAD`], and for one its last batch covered:
    /// that is on its way for another reader, or left the cache. A run whose
    /// reads passed over more than [`SIBLING_RAMP_START`] files fetched for
    /// them starts again.
    pub(crate) fn ahead(&mut self, file: Binding) -> Option<(Range<u64>, bool)> {
        let run = self.0.back_mut().filter(|run| run.last == file)?;
        if run.read < FIRST_AHEAD || file.1 < run.next {
            return None;
        }
        if run.waiting > SIBLING_RAMP_START {
            *run = Run::new(file);
            return None;
        }
        let from = if run.next == 0 { file.1 } else { run.next };
        run.next = file.1 + run.read.clamp(SIBLING_RAMP_START, SIBLING_RAMP_MAX) as u64;
        run.waiting = 0;
        Some((from..run.next, run.read >= SIBLING_RAMP_MAX))
    }
    /// What the look for `file` found: the number of the first small file, and
    /// how many are fetched with `file`. One before it was passed over by the
    /// reads, and the run starts again. When `file` is not small itself, it is
    /// read alone, and the next one looks again.
    pub(crate) fn looked(&mut self, file: Binding, first: Option<u64>, fetched: usize) {
        let Some(run) = self.0.iter_mut().rev().find(|run| run.holds(file)) else {
            return;
        };
        match first {
            Some(first) if first < file.1 => *run = Run::new(file),
            Some(first) if first > file.1 => run.next = file.1 + 1,
            _ => run.waiting = fetched,
        }
    }
}
