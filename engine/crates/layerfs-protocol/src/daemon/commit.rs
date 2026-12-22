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
        boolean, head, node, outcome, put_head, put_node, put_outcome, put_token, token,
    },
    daemon::WorkspaceToken,
    provision::install::ControlError,
    wire::{Reader, Writer, LIMIT},
};
use layerfs_content::merge::{Conflict, ConflictKind, Hunk, LwwDecision};
pub use layerfs_history::MAXIMUM_CALLER_BYTES;
use layerfs_history::{CommitId, CommitOutcome, NodeId, MAXIMUM_MESSAGE_BYTES};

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

/// A Commit published after merging with a moved head.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergedCommit {
    /// The publication.
    pub outcome: CommitOutcome,
    /// Head the Workspace was bound to.
    pub from: Option<CommitId>,
    /// Head it merged with.
    pub head: Option<CommitId>,
    /// `.lww` decisions.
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
    /// Conflicting paths.
    pub conflicts: Vec<Conflict>,
    /// `.lww` decisions.
    pub lww: Vec<LwwDecision>,
    /// Paths the merge changed in the Workspace.
    pub written: Vec<String>,
    /// True when some entries or lines did not fit.
    pub truncated: bool,
}

pub(crate) fn put_commit_control(
    out: &mut Writer,
    value: &CommitControl,
) -> Result<(), ControlError> {
    put_token(out, value.token)?;
    out.byte(u8::from(value.force))?;
    out.byte(u8::from(value.message.is_some()))?;
    if let Some(text) = &value.message {
        if text.len() > MAXIMUM_MESSAGE_BYTES {
            return Err(ControlError("Commit message"));
        }
        out.blob(text.as_bytes())?;
    }
    out.byte(u8::from(value.caller.is_some()))?;
    if let Some(text) = &value.caller {
        if text.len() > MAXIMUM_CALLER_BYTES {
            return Err(ControlError("Commit caller"));
        }
        out.blob(text.as_bytes())?;
    }
    put_node(out, value.expected)
}

pub(crate) fn commit_control(input: &mut Reader<'_>) -> Result<CommitControl, ControlError> {
    let token = token(input)?;
    let force = boolean(input)?;
    let mut text = || -> Result<Option<String>, ControlError> {
        if boolean(input)? {
            Ok(Some(input.text(MAXIMUM_MESSAGE_BYTES)?))
        } else {
            Ok(None)
        }
    };
    let message = text()?;
    let caller = if boolean(input)? {
        Some(input.text(MAXIMUM_CALLER_BYTES)?)
    } else {
        None
    };
    let expected = node(input)?;
    Ok(CommitControl {
        token,
        force,
        message,
        caller,
        expected,
    })
}

fn put_text(out: &mut Writer, value: &str) -> Result<(), ControlError> {
    if value.len() > TEXT_FIELD_LIMIT {
        return Err(ControlError("control text field"));
    }
    out.blob(value.as_bytes())
}

fn fits(out: &Writer, extra: usize) -> bool {
    out.0.len().saturating_add(extra).saturating_add(RESERVE) <= LIMIT
}

fn put_lww(out: &mut Writer, values: &[LwwDecision]) -> Result<bool, ControlError> {
    let kept = values
        .iter()
        .scan(0usize, |size, value| {
            *size +=
                value.path.len().min(TEXT_FIELD_LIMIT) + value.rule.len().min(TEXT_FIELD_LIMIT) + 5;
            Some(*size)
        })
        .take_while(|size| fits(out, *size))
        .count();
    out.put(&(kept as u16).to_be_bytes())?;
    for value in &values[..kept] {
        put_text(out, &clip(&value.path))?;
        put_text(out, &clip(&value.rule))?;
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
fn clip(value: &str) -> String {
    let mut end = value.len().min(TEXT_FIELD_LIMIT);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

pub(crate) fn put_merged(out: &mut Writer, value: &MergedCommit) -> Result<(), ControlError> {
    put_outcome(out, &value.outcome)?;
    put_head(out, value.from)?;
    put_head(out, value.head)?;
    put_lww(out, &value.lww).map(|_| ())
}

pub(crate) fn merged(input: &mut Reader<'_>) -> Result<MergedCommit, ControlError> {
    Ok(MergedCommit {
        outcome: outcome(input)?,
        from: head(input)?,
        head: head(input)?,
        lww: lww(input)?,
    })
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

pub(crate) fn put_lines(out: &mut Writer, lines: &[String]) -> Result<bool, ControlError> {
    let kept = lines
        .iter()
        .scan(0usize, |size, line| {
            *size += line.len().min(TEXT_FIELD_LIMIT) + 2;
            Some(*size)
        })
        .take_while(|size| fits(out, *size))
        .count();
    out.put(&(kept as u16).to_be_bytes())?;
    let mut truncated = kept < lines.len();
    for line in &lines[..kept] {
        truncated |= line.len() > TEXT_FIELD_LIMIT;
        put_text(out, &clip(line))?;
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
    let kept = value
        .conflicts
        .iter()
        .scan(0usize, |size, conflict| {
            *size += header_size(conflict);
            Some(*size)
        })
        .take_while(|size| fits(out, *size))
        .count();
    truncated |= kept < value.conflicts.len();
    out.put(&(kept as u16).to_be_bytes())?;
    // Headers of the kept conflicts not yet written: their hunks must not
    // take the room these need.
    let mut headers: usize = value.conflicts[..kept].iter().map(header_size).sum();
    for conflict in &value.conflicts[..kept] {
        headers -= header_size(conflict);
        put_text(out, &clip(&conflict.path))?;
        let kind = KINDS.iter().position(|kind| *kind == conflict.kind);
        out.byte(kind.map_or(0, |index| index as u8 + 1))?;
        let hunks = conflict
            .hunks
            .iter()
            .scan(2 + headers, |size, hunk| {
                *size += hunk_size(hunk);
                Some(*size)
            })
            .take_while(|size| fits(out, *size))
            .count();
        truncated |= hunks < conflict.hunks.len();
        out.put(&(hunks as u16).to_be_bytes())?;
        for hunk in &conflict.hunks[..hunks] {
            out.put(&(hunk.line as u32).to_be_bytes())?;
            truncated |= put_lines(out, &hunk.ours)?;
            truncated |= put_lines(out, &hunk.theirs)?;
        }
    }
    truncated |= put_lww(out, &value.lww)?;
    let written = value
        .written
        .iter()
        .scan(0usize, |size, path| {
            *size += path.len().min(TEXT_FIELD_LIMIT) + 2;
            Some(*size)
        })
        .take_while(|size| fits(out, *size))
        .count();
    truncated |= written < value.written.len();
    out.put(&(written as u16).to_be_bytes())?;
    for path in &value.written[..written] {
        put_text(out, &clip(path))?;
    }
    out.byte(u8::from(truncated))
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
    Ok(ConflictReport {
        head,
        base,
        markers,
        conflicts,
        lww,
        written,
        truncated: boolean(input)?,
    })
}
