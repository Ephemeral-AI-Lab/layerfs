//! Commit options, merged Commits and conflict reports on the control wire.
//!
//! A conflict report is bounded by the control record. Conflicts, then each
//! kept conflict's hunks, are written while they fit, and the hunks of one
//! conflict leave room for the headers of the conflicts after it (#689).
//! A kept hunk keeps all its lines. Text fields are cut at UTF-8
//! boundaries, and omitted conflicts or hunks, or clipped hunk text, set
//! `truncated`.
use crate::{
    daemon::history::{
        boolean, description, head, node, put_description, put_head, put_node, put_token, token,
    },
    daemon::WorkspaceToken,
    provision::install::ControlError,
    wire::{Reader, Writer, LIMIT},
};
use layerfs_content::merge::{Conflict, ConflictKind, Hunk, LwwDecision};
pub use layerfs_history::MAXIMUM_CALLER_BYTES;
use layerfs_history::{CommitId, NodeId};

/// Whether `caller` may be a Commit caller (#1104): 1 to
/// [`MAXIMUM_CALLER_BYTES`] bytes with no control character, the rule
/// `CommitMeta::check` holds every Commit to.
pub fn caller_is_valid(caller: &str) -> bool {
    let mut meta = layerfs_history::CommitMeta::new(layerfs_history::CommitVia::Files);
    meta.caller = Some(caller.to_owned());
    meta.check().is_ok()
}

/// Longest path or line carried.
pub const TEXT_FIELD_LIMIT: usize = 4096;
/// Bytes a report keeps free for its own trailer.
const RESERVE: usize = 1024;

/// One Workspace Commit request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitControl {
    /// Workspace token.
    pub token: WorkspaceToken,
    /// Publish over a moved head instead of merging.
    pub force: bool,
    /// Description of the captured filesystem change.
    pub message: Option<String>,
    /// Who makes the Commit (#1104).
    pub caller: Option<String>,
    /// The head the Commit must be made over (`--expected`), as the Branch
    /// answers it: its head Commit, else its base Layer. The publication
    /// checks it in its own transaction; another head is `HeadMoved`.
    pub expected: Option<NodeId>,
}

/// The merge a Commit made with a moved head before it published.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergedCommit {
    /// Head the Workspace was bound to.
    pub from: Option<CommitId>,
    /// Head it merged with.
    pub head: Option<CommitId>,
    /// Original decision count, including the tail omitted on the wire.
    pub lww_count: usize,
    /// Decisions that fit in this record.
    pub lww: Vec<LwwDecision>,
}

/// A refused Commit: the merge conflicted, or marker blocks remain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictReport {
    /// Head the Workspace now follows.
    pub head: Option<CommitId>,
    /// Head the Workspace was bound to before the merge.
    pub base: Option<CommitId>,
    /// True when files still hold marker blocks (no merge ran).
    pub markers: bool,
    /// Conflicting paths before the control record was bounded.
    pub conflict_count: usize,
    /// Paths given markers by this merge, before any hunks were omitted.
    pub markers_written: usize,
    /// Conflicting paths.
    pub conflicts: Vec<Conflict>,
    /// `.lww` decisions.
    pub lww: Vec<LwwDecision>,
    /// Paths the merge changed in the Workspace.
    pub written: Vec<String>,
    /// True when some entries or lines did not fit.
    pub truncated: bool,
}

impl ConflictReport {
    /// A marker search can fall back to the sorted original paths, with
    /// one entry for each conflict kind on the same file.
    pub fn remaining_markers(head: Option<CommitId>, paths: &[String]) -> Self {
        let conflicts: Vec<_> = paths
            .chunk_by(|a, b| a == b)
            .map(|group| Conflict {
                path: group[0].clone(),
                kind: ConflictKind::Markers,
                hunks: Vec::new(),
            })
            .collect();
        Self {
            head,
            base: head,
            markers: true,
            conflict_count: conflicts.len(),
            markers_written: 0,
            conflicts,
            lww: Vec::new(),
            written: Vec::new(),
            truncated: false,
        }
    }

    /// The merge sorts conflicts by path, then by kind. A file with a
    /// content and a mode conflict still appears once in the path list.
    pub fn by_path(conflicts: &[Conflict]) -> impl Iterator<Item = &[Conflict]> {
        conflicts.chunk_by(|a, b| a.path == b.path)
    }

    /// Count paths and paths given markers while a text deletion conflict
    /// still has its hunk. The control record can omit that hunk.
    pub fn totals(conflicts: &[Conflict]) -> (usize, usize) {
        let marked = |c: &Conflict| match c.kind {
            ConflictKind::Content | ConflictKind::AddAdd => true,
            ConflictKind::ModifyDelete | ConflictKind::DeleteModify => !c.hunks.is_empty(),
            _ => false,
        };
        Self::by_path(conflicts).fold((0, 0), |(paths, written), group| {
            (paths + 1, written + usize::from(group.iter().any(marked)))
        })
    }
}

pub(crate) fn put_commit_control(
    out: &mut Writer,
    value: &CommitControl,
) -> Result<(), ControlError> {
    put_token(out, value.token)?;
    out.byte(u8::from(value.force))?;
    put_description(out, value.message.as_deref(), value.caller.as_deref())?;
    put_node(out, value.expected)
}

pub(crate) fn commit_control(input: &mut Reader<'_>) -> Result<CommitControl, ControlError> {
    let token = token(input)?;
    let force = boolean(input)?;
    let (message, caller) = description(input)?;
    Ok(CommitControl {
        token,
        force,
        message,
        caller,
        expected: node(input)?,
    })
}

/// Prefix that fits after accounting for the remaining headers and trailer.
fn fitting<T>(out: &Writer, items: &[T], reserved: usize, size: impl Fn(&T) -> usize) -> usize {
    let mut used = out.0.len() + RESERVE + reserved;
    items
        .iter()
        .take_while(|item| {
            used = used.saturating_add(size(item));
            used <= LIMIT
        })
        .count()
}

fn put_lww(out: &mut Writer, values: &[LwwDecision]) -> Result<bool, ControlError> {
    let kept = fitting(out, values, 0, |value| {
        value.path.len().min(TEXT_FIELD_LIMIT) + value.rule.len().min(TEXT_FIELD_LIMIT) + 5
    });
    out.put(&(kept as u16).to_be_bytes())?;
    for value in &values[..kept] {
        put_clipped(out, &value.path)?;
        put_clipped(out, &value.rule)?;
        out.byte(u8::from(value.kept_ours) | (u8::from(value.deleted) << 1))?;
    }
    Ok(kept < values.len())
}

fn lww(input: &mut Reader<'_>) -> Result<Vec<LwwDecision>, ControlError> {
    let count = u16::from_be_bytes(input.array()?);
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let path = input.text(TEXT_FIELD_LIMIT)?;
        let rule = input.text(TEXT_FIELD_LIMIT)?;
        let flags = input.byte()?;
        if flags > 3 {
            return Err(ControlError("lww flags"));
        }
        out.push(LwwDecision {
            path,
            kept_ours: flags & 1 != 0,
            deleted: flags & 2 != 0,
            rule,
        });
    }
    Ok(out)
}

/// The text cut at a character boundary within the field limit.
fn put_clipped(out: &mut Writer, value: &str) -> Result<(), ControlError> {
    let mut end = value.len().min(TEXT_FIELD_LIMIT);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    out.blob(&value.as_bytes()[..end])
}

pub(crate) fn put_merged(out: &mut Writer, value: &MergedCommit) -> Result<(), ControlError> {
    put_head(out, value.from)?;
    put_head(out, value.head)?;
    put_lww(out, &value.lww)?;
    out.put(&(value.lww_count as u64).to_be_bytes())
}

pub(crate) fn merged(input: &mut Reader<'_>) -> Result<MergedCommit, ControlError> {
    let from = head(input)?;
    let head = head(input)?;
    let lww = lww(input)?;
    Ok(MergedCommit {
        from,
        head,
        lww_count: total(input, lww.len())?,
        lww,
    })
}

/// A total is metadata, never an allocation size. It must cover the
/// decoded prefix and fit the signed integer used by SDK answers.
fn total(input: &mut Reader<'_>, kept: usize) -> Result<usize, ControlError> {
    usize::try_from(u64::from_be_bytes(input.array()?))
        .ok()
        .filter(|&n| n >= kept && n <= isize::MAX as usize)
        .ok_or(ControlError("merge total"))
}

const KINDS: [ConflictKind; 10] = [
    ConflictKind::Content,
    ConflictKind::AddAdd,
    ConflictKind::ModifyDelete,
    ConflictKind::DeleteModify,
    ConflictKind::Type,
    ConflictKind::Binary,
    ConflictKind::Markers,
    ConflictKind::Mode,
    ConflictKind::TooLarge,
    ConflictKind::Attribute,
];

fn put_lines(out: &mut Writer, lines: &[String]) -> Result<bool, ControlError> {
    let kept = fitting(out, lines, 0, |line| line.len().min(TEXT_FIELD_LIMIT) + 2);
    out.put(&(kept as u16).to_be_bytes())?;
    let mut truncated = kept < lines.len();
    for line in &lines[..kept] {
        truncated |= line.len() > TEXT_FIELD_LIMIT;
        put_clipped(out, line)?;
    }
    Ok(truncated)
}

pub(crate) fn lines(input: &mut Reader<'_>) -> Result<Vec<String>, ControlError> {
    let count = u16::from_be_bytes(input.array()?);
    (0..count).map(|_| input.text(TEXT_FIELD_LIMIT)).collect()
}

/// Bytes a conflict takes before its hunks: path, kind and hunk count.
fn header_size(conflict: &Conflict) -> usize {
    conflict.path.len().min(TEXT_FIELD_LIMIT) + 5
}

/// Bytes a hunk takes: its line, both line counts and its clipped lines.
fn hunk_size(hunk: &Hunk) -> usize {
    let lines = |lines: &[String]| -> usize {
        lines
            .iter()
            .map(|line| line.len().min(TEXT_FIELD_LIMIT) + 2)
            .sum()
    };
    8 + lines(&hunk.ours) + lines(&hunk.theirs)
}

pub(crate) fn put_report(out: &mut Writer, value: &ConflictReport) -> Result<(), ControlError> {
    put_head(out, value.head)?;
    put_head(out, value.base)?;
    out.byte(u8::from(value.markers))?;
    let mut truncated = value.truncated;
    let kept = fitting(out, &value.conflicts, 0, header_size);
    truncated |= kept < value.conflicts.len();
    out.put(&(kept as u16).to_be_bytes())?;
    // Headers of the kept conflicts not yet written: their hunks must not
    // take the room these need.
    let mut headers: usize = value.conflicts[..kept].iter().map(header_size).sum();
    for conflict in &value.conflicts[..kept] {
        headers -= header_size(conflict);
        truncated |= conflict.path.len() > TEXT_FIELD_LIMIT;
        put_clipped(out, &conflict.path)?;
        let kind = KINDS.iter().position(|kind| *kind == conflict.kind);
        out.byte(kind.map_or(0, |index| index as u8 + 1))?;
        let hunks = fitting(out, &conflict.hunks, 2 + headers, hunk_size);
        truncated |= hunks < conflict.hunks.len();
        out.put(&(hunks as u16).to_be_bytes())?;
        for hunk in &conflict.hunks[..hunks] {
            out.put(&(hunk.line as u32).to_be_bytes())?;
            truncated |= put_lines(out, &hunk.ours)?;
            truncated |= put_lines(out, &hunk.theirs)?;
        }
    }
    truncated |= put_lww(out, &value.lww)?;
    let written = fitting(out, &value.written, 0, |path| {
        path.len().min(TEXT_FIELD_LIMIT) + 2
    });
    truncated |= written < value.written.len();
    out.put(&(written as u16).to_be_bytes())?;
    for path in &value.written[..written] {
        put_clipped(out, path)?;
    }
    out.byte(u8::from(truncated))?;
    out.put(&(value.conflict_count as u64).to_be_bytes())?;
    out.put(&(value.markers_written as u64).to_be_bytes())
}

pub(crate) fn report(input: &mut Reader<'_>) -> Result<ConflictReport, ControlError> {
    let head_of = head;
    let head = head_of(input)?;
    let base = head_of(input)?;
    let markers = boolean(input)?;
    let count = u16::from_be_bytes(input.array()?);
    let mut conflicts = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let path = input.text(TEXT_FIELD_LIMIT)?;
        let kind = match input.byte()? {
            index @ 1..=10 => KINDS[index as usize - 1],
            _ => return Err(ControlError("conflict kind")),
        };
        let hunks = u16::from_be_bytes(input.array()?);
        let mut list = Vec::with_capacity(hunks as usize);
        for _ in 0..hunks {
            list.push(Hunk {
                line: u32::from_be_bytes(input.array()?) as usize,
                ours: lines(input)?,
                theirs: lines(input)?,
            });
        }
        conflicts.push(Conflict {
            path,
            kind,
            hunks: list,
        });
    }
    let lww = lww(input)?;
    let written = lines(input)?;
    let truncated = boolean(input)?;
    let (paths, marked) = ConflictReport::totals(&conflicts);
    let conflict_count = total(input, paths)?;
    let markers_written = total(input, marked)?;
    if (!truncated && (conflict_count != paths || markers_written != marked))
        || markers_written > conflict_count
        || (markers && markers_written != 0)
    {
        return Err(ControlError("conflict totals"));
    }
    Ok(ConflictReport {
        conflict_count,
        markers_written,
        head,
        base,
        markers,
        conflicts,
        lww,
        written,
        truncated,
    })
}
