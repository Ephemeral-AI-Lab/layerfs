//! Three-way line merge and conflict markers.
//!
//! The merge is the SDK simulator's `merge3Lines`: lines of the base matched
//! on both sides split the texts into chunks; a chunk changed on one side
//! takes that side, one changed identically on both takes either, and one
//! changed differently on both becomes a marker block
//! `<<<<<<< ours` / `=======` / `>>>>>>> theirs`. Each block is reported as a
//! hunk with its first output line (1-based) and both sides' lines.

use crate::compare::text::{lines, match_lines};

/// One conflicting chunk.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Hunk {
    /// Output line (1-based) of the block's opening marker.
    pub line: usize,
    /// Our lines.
    pub ours: Vec<String>,
    /// Their lines.
    pub theirs: Vec<String>,
}

/// A merged text and the blocks that conflicted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMerge {
    /// Merged text, with a marker block for each hunk.
    pub text: String,
    /// Conflicting chunks, in text order.
    pub hunks: Vec<Hunk>,
}

/// Opening marker prefix.
pub const OPEN: &str = "<<<<<<< ";
/// Separator line.
pub const SEPARATOR: &str = "=======";
/// Closing marker prefix.
pub const CLOSE: &str = ">>>>>>> ";

/// Merges `ours` and `theirs` against `base`, line by line.
pub fn merge3(base: &str, ours: &str, theirs: &str, labels: [&str; 2]) -> TextMerge {
    let (b, o, t) = (lines(base), lines(ours), lines(theirs));
    let (mo, mt) = (match_lines(&b, &o), match_lines(&b, &t));
    // The merged text is written as it is decided: no line is copied twice,
    // so a large file costs the merge its bytes once more, not a string per
    // line (#1265).
    let mut out = Output {
        text: String::with_capacity(ours.len().max(theirs.len())),
        lines: 0,
    };
    let mut hunks = Vec::new();
    let (mut bi, mut oi, mut ti) = (0, 0, 0);
    let mut chunk = |out: &mut Output, (bi, oi, ti): (usize, usize, usize), (be, oe, te)| {
        let (cb, co, ct): (&[&str], &[&str], &[&str]) = (&b[bi..be], &o[oi..oe], &t[ti..te]);
        let owned = |side: &[&str]| {
            side.iter()
                .map(|line| (*line).to_owned())
                .collect::<Vec<_>>()
        };
        if co == cb {
            out.extend(ct);
        } else if ct == cb || co == ct {
            out.extend(co);
        } else {
            hunks.push(Hunk {
                line: out.lines + 1,
                ours: owned(co),
                theirs: owned(ct),
            });
            out.push(&[OPEN, labels[0]]);
            out.extend(co);
            out.push(&[SEPARATOR]);
            out.extend(ct);
            out.push(&[CLOSE, labels[1]]);
        }
    };
    for k in 0..b.len() {
        let (Some(at_o), Some(at_t)) = (mo[k], mt[k]) else {
            continue;
        };
        if at_o < oi || at_t < ti {
            continue;
        }
        chunk(&mut out, (bi, oi, ti), (k, at_o, at_t));
        out.push(&[b[k]]);
        (bi, oi, ti) = (k + 1, at_o + 1, at_t + 1);
    }
    chunk(&mut out, (bi, oi, ti), (b.len(), o.len(), t.len()));
    TextMerge {
        text: out.text,
        hunks,
    }
}

/// The merged text and the number of lines written to it.
struct Output {
    text: String,
    lines: usize,
}

impl Output {
    /// Writes one line, made of `parts`.
    fn push(&mut self, parts: &[&str]) {
        if self.lines > 0 {
            self.text.push('\n');
        }
        for part in parts {
            self.text.push_str(part);
        }
        self.lines += 1;
    }

    fn extend(&mut self, lines: &[&str]) {
        for line in lines {
            self.push(&[line]);
        }
    }
}

/// The marker text of a file one side deleted and the other kept.
///
/// `ours` true: our text survives and theirs is the deletion.
pub fn deletion_markers(text: &str, ours: bool, labels: [&str; 2]) -> String {
    if ours {
        format!(
            "{OPEN}{}\n{text}\n{SEPARATOR}\n{CLOSE}{} (deleted)",
            labels[0], labels[1]
        )
    } else {
        format!(
            "{OPEN}{} (deleted)\n{SEPARATOR}\n{text}\n{CLOSE}{}",
            labels[0], labels[1]
        )
    }
}

/// True when the text holds one complete marker block: an opening marker
/// line, a later separator line and a later closing marker line. A line may
/// end in CRLF: a block re-saved with CRLF line endings is still a block
/// (#276).
pub fn has_markers(text: &str) -> bool {
    let mut block = MarkerBlock::default();
    text.split('\n').any(|line| block.line(line.as_bytes()))
}

#[derive(Clone, Copy, Default)]
pub(super) enum MarkerBlock {
    #[default]
    Opening,
    Separator,
    Closing,
    Complete,
}

impl MarkerBlock {
    /// The prefix needed to recognize both markers and an exact separator
    /// with or without one CR: it tells `=======\r` from a longer line.
    pub(super) const LINE_PREFIX: usize = {
        let mut len = OPEN.len();
        if CLOSE.len() > len {
            len = CLOSE.len();
        }
        if SEPARATOR.len() + 1 >= len {
            len = SEPARATOR.len() + 2;
        }
        len
    };

    /// Observe an LF-delimited line, retaining the order of the three markers.
    /// One trailing CR is ignored, so a CRLF line is the same line (#276).
    /// The caller may supply just the first LINE_PREFIX bytes of a long line.
    pub(super) fn line(&mut self, line: &[u8]) -> bool {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        *self = match *self {
            Self::Opening if line.starts_with(OPEN.as_bytes()) => Self::Separator,
            Self::Separator if line == SEPARATOR.as_bytes() => Self::Closing,
            Self::Closing if line.starts_with(CLOSE.as_bytes()) => Self::Complete,
            state => state,
        };
        matches!(self, Self::Complete)
    }
}
