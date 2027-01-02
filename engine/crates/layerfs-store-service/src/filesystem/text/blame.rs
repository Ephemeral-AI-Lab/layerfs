//! Bounded blame along persisted first parents. Comparison uses exact byte
//! prefix/suffix and bounded LCS for the changed middle. A larger middle is a
//! removed/added block, matching Content's bounded diff policy; it is disclosed.
//! A line is kept from the common suffix only where both texts start a line,
//! and from the common prefix only where both texts end it.
use super::{
    super::{
        cache::Cached,
        root::{self, Snap},
        tree::visibility::Visibility,
        versions::{Ahead, Batching, Versions},
    },
    window,
};
use crate::{
    history::rows::{RevisionInfo, Rows},
    lookup::{self as args, Answer, Arg},
};
use layerfs_content::{
    compare::text::match_lines_with_exactness, filesystem::tree::entries::EntryFacts,
    object::inode_leaf::InodeKind,
};
use layerfs_history::NodeId;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
type Result<T> = std::result::Result<T, SdkRefusal>;

fn range(reader: &Cached<'_>, file: EntryFacts, offset: u64, count: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let result = crate::telemetry::timed("blame.compare", |timer| {
        layerfs_content::file::read_range(
            reader,
            file.value.content_root,
            offset..offset + count,
            &mut out,
            timer.child("read"),
        )
    });
    result.map_err(args::content)?;
    Ok(out)
}
struct Track {
    number: u64,
    text: String,
    clipped: bool,
    /// Index in this page's owners. Unresolved lines have no index.
    owner: Option<usize>,
}
/// Whether the unowned tracks' numbers strictly increase; both comparison paths keep it.
fn pending_in_order(tracks: &[Track]) -> bool {
    tracks
        .iter()
        .filter(|t| t.owner.is_none())
        .map(|t| t.number)
        .is_sorted_by(|a, b| a < b)
}
struct Text {
    lines: u64,
    prefix: Vec<String>,
    complete: bool,
}
fn text(reader: &Cached<'_>, file: EntryFacts) -> Result<Text> {
    let (mut lines, mut prefix, mut bytes, mut complete) = (0, Vec::new(), 0, true);
    window::lines(reader, &file, window::BYTES, 1, |_, line| {
        lines += 1;
        if complete
            && !line.truncated
            && prefix.len() < window::LINES
            && bytes + line.text.len() <= window::BYTES
        {
            bytes += line.text.len();
            prefix.push(line.text);
        } else {
            complete = false;
        }
        Ok(true)
    })?;
    Ok(Text {
        lines,
        prefix,
        complete,
    })
}
/// Whether a line of the file starts at byte `at`: at its start, or after a newline.
fn starts_line(reader: &Cached<'_>, file: EntryFacts, at: u64) -> Result<bool> {
    Ok(at == 0 || range(reader, file, at - 1, 1)?.first() == Some(&b'\n'))
}
/// The bytes the texts share at their start and at their end. A line of `newer` that starts at the
/// first byte of the common suffix is the same line of `older` only if `older` starts a line there
/// too. When it does not (a split or cut line), the suffix gives up that byte, so the line belongs to
/// the changed middle. Likewise, an unterminated last line of `newer` that ends the common prefix is
/// the same line only if `older` ends there too; otherwise the prefix gives up its last byte.
fn equal_edges(reader: &Cached<'_>, newer: EntryFacts, older: EntryFacts) -> Result<(u64, u64)> {
    let (a, b) = (
        root::size_in(reader, &newer)?,
        root::size_in(reader, &older)?,
    );
    let min = a.min(b);
    let mut prefix = 0;
    while prefix < min {
        let count = 16384.min(min - prefix);
        let (x, y) = (
            range(reader, newer, prefix, count)?,
            range(reader, older, prefix, count)?,
        );
        let same = x.iter().zip(&y).take_while(|(a, b)| a == b).count() as u64;
        prefix += same;
        if same < count {
            break;
        }
    }
    let mut suffix = 0;
    while suffix < min - prefix {
        let count = 16384.min(min - prefix - suffix);
        let (x, y) = (
            range(reader, newer, a - suffix - count, count)?,
            range(reader, older, b - suffix - count, count)?,
        );
        let same = x
            .iter()
            .rev()
            .zip(y.iter().rev())
            .take_while(|(a, b)| a == b)
            .count() as u64;
        suffix += same;
        if same < count {
            break;
        }
    }
    if suffix > 0 && !starts_line(reader, older, b - suffix)? {
        suffix -= 1;
    }
    if prefix == a && a < b && !starts_line(reader, newer, a)? {
        prefix -= 1;
    }
    Ok((prefix, suffix))
}

/// Remaining ancestry and payload admission shared across comparison windows.
pub struct Limits {
    pub versions: u64,
    pub bytes: u64,
}

/// The line window a blame page covers.
pub struct Window {
    pub from: Arg<u64>,
    pub count: Arg<u64>,
}

/// One origin per revision that actually owns a tracked line. Its value
/// has exactly the three fields shared by the line and the origins list.
struct Owner {
    id: String,
    value: SdkValue,
    admitted: bool,
}

impl Owner {
    fn read(rows: &mut Rows<'_>, node: NodeId) -> Result<Self> {
        let (message, time) = match RevisionInfo::of(rows.record(node)?) {
            Some(info) => (SdkValue::opt_text(info.message), SdkValue::Int(info.time)),
            None => (SdkValue::Null, SdkValue::Null),
        };
        let value = SdkValue::map([
            ("ref", rows.reference(node)?),
            ("message", message),
            ("time", time),
        ]);
        Ok(Self {
            id: args::node_text(node),
            value,
            admitted: false,
        })
    }
}

/// The origin Commit of each line of the regular file at `path`, from line
/// `from` on, along persisted first parents.
///
/// `rows` holds the call's rows (#818 H1): each version's row is read once,
/// as the parent, and carried to the next step; each owner's `ref` comes
/// from the row held when the owner was assigned; and each version's text
/// is read once, carried from the older side of one comparison to the newer
/// side of the next. `reader` is the call's caches, which every version's
/// objects go through, with its directory memo (#818 H3). Each older
/// version's path is looked up through [`Versions`], in windows where
/// `batching` reads them so (#818 H5).
#[allow(clippy::too_many_arguments)]
pub fn blame(
    rows: &mut Rows<'_>,
    reader: &Cached<'_>,
    snap: &Snap,
    path: &str,
    visibility: &Visibility,
    window: Window,
    limits: &mut Limits,
    batching: Batching,
) -> Answer {
    let mut lookups = Versions::new(rows.store(), reader, path, batching);
    let tip = root::existing(reader, snap, path)?;
    if let Some(frontier) = visibility.hidden(path) {
        return Err(Visibility::refusal(path, frontier));
    }
    if tip.value.kind != InodeKind::RegularFile {
        return Err(args::refuse(
            "NotFile",
            "blame requires a regular file",
            SdkValue::Null,
        ));
    }
    let from = window.from?;
    let count = window.count?;
    if count == 0 || count > window::LINES as u64 {
        return Err(args::invalid("lineCount must be in 1..=2000"));
    }
    let (mut tracks, mut spent, mut next_line) = (Vec::new(), 0, None);
    let tip_size = root::size_in(reader, &tip)?;
    let mut offset = 0u64;
    let scan = window::lines_bounded(reader, &tip, window::BYTES, 1, limits.bytes, |n, line| {
        offset = offset.saturating_add(line.bytes);
        if n < from {
            return Ok(true);
        }
        // Include maximum message/identity overhead for each origin on the wire.
        if tracks.len() == count as usize
            || (!tracks.is_empty() && spent + line.text.len() + 640 > window::BYTES - 8192)
        {
            next_line = Some(n);
            return Ok(false);
        }
        let mut shown = line.text;
        let mut end = shown.len().min(window::BYTES - 8192 - 640 - spent);
        while !shown.is_char_boundary(end) {
            end -= 1;
        }
        let clipped = line.truncated || end < shown.len();
        shown.truncate(end);
        spent += shown.len() + 640;
        tracks.push(Track {
            number: n,
            text: shown,
            clipped,
            owner: None,
        });
        if tracks.len() == count as usize {
            next_line = (offset < tip_size).then_some(n + 1);
            return Ok(false);
        }
        Ok(true)
    })?;
    limits.bytes = limits.bytes.saturating_sub(scan.bytes);
    if scan.exhausted && tracks.is_empty() {
        return Err(super::super::paged::query::capacity(
            "blame scan budget reached before requested line",
        ));
    }
    let at = rows.reference(snap.node)?;
    let (mut node, mut current, mut versions, mut coarse) = (snap.node, tip, 0i64, false);
    let mut owners = Vec::new();
    let mut pending_lines = tracks.len();
    // The older side's text of the last comparison, by its content root.
    let mut carried: Option<(layerfs_content::ObjectId, Text)> = None;

    let mut history_limited = scan.exhausted;
    // One parent row a version, in windows where the Store batches reads
    // (#818 H4).
    rows.walk(usize::try_from(limits.versions).unwrap_or(usize::MAX));
    while pending_lines != 0 {
        if limits.versions == 0 {
            history_limited = true;
            break;
        }
        limits.versions -= 1;
        let parent = rows.previous(node, true)?;
        versions += 1;
        // §4.3: a hidden older version is absent; blame stops there and
        // attributes the remaining lines to the newest visible version.
        let older = match parent {
            Some(p) => {
                let root = rows.walked(p)?.root();
                let ahead = Ahead::Texts {
                    newer: current.value.content_root,
                    budget: limits.bytes,
                };
                let found = lookups
                    .entry(rows, p, root, ahead)?
                    .filter(|e| e.value.kind == InodeKind::RegularFile);
                match found {
                    Some(_) if visibility.hidden_at(path, rows.serial(p)?).is_some() => None,
                    other => other,
                }
            }
            None => None,
        };
        // A first-parent walk visits this revision once. All lines it
        // claims share the next slot, filled only after comparison succeeds.
        let mut assigned = 0;
        let mut assign = |track: &mut Track| {
            track.owner = Some(owners.len());
            assigned += 1;
        };
        if let Some(older) = older {
            if current.value.content_root == older.value.content_root {
                node = parent.expect("parent");
                current = older;
                continue;
            }
            let bytes = root::size_in(reader, &current)?
                .saturating_add(root::size_in(reader, &older)?)
                .saturating_mul(3);
            if bytes > limits.bytes {
                history_limited = true;
                break;
            }
            limits.bytes -= bytes;
            let new = match carried.take() {
                Some((root, text)) if root == current.value.content_root => text,
                _ => text(reader, current)?,
            };
            let old = text(reader, older)?;
            if new.complete && old.complete {
                let a = old.prefix.iter().map(String::as_str).collect::<Vec<_>>();
                let b = new.prefix.iter().map(String::as_str).collect::<Vec<_>>();
                let (mapping, exact) = match_lines_with_exactness(&a, &b);
                coarse |= !exact;
                // The cursor below relies on strictly increasing matched indices.
                debug_assert!(mapping.iter().flatten().is_sorted_by(|x, y| x < y));
                debug_assert!(pending_in_order(&tracks));
                // Matches and unowned tracks stay in line order across revisions.
                // An inserted line must leave the next higher match for a later track.
                let mut matches = mapping
                    .iter()
                    .enumerate()
                    .filter_map(|(old, &new)| new.map(|new| (old, new)))
                    .peekable();
                for t in tracks.iter_mut().filter(|t| t.owner.is_none()) {
                    let target = t.number as usize - 1;
                    while matches.peek().is_some_and(|&(_, new)| new < target) {
                        matches.next();
                    }
                    if let Some((old, _)) = matches.next_if(|&(_, new)| new == target) {
                        t.number = old as u64 + 1;
                    } else {
                        assign(t);
                    }
                }
            } else {
                coarse = true;
                let (prefix, suffix) = equal_edges(reader, current, older)?;
                let size = root::size_in(reader, &current)?;
                debug_assert!(pending_in_order(&tracks));
                // One forward cursor over the pending lines, stopping after the last one.
                let mut wanted = tracks
                    .iter()
                    .filter(|t| t.owner.is_none())
                    .map(|t| t.number)
                    .peekable();
                let (mut offset, mut ranges) = (0u64, Vec::new());
                window::lines(reader, &current, 0, 1, |n, line| {
                    let start = offset;
                    offset += line.bytes;
                    if wanted.next_if_eq(&n).is_some() {
                        ranges.push((start, offset));
                    }
                    Ok(wanted.peek().is_some())
                })?;
                if wanted.peek().is_some() {
                    return Err(args::failed("blame line mapping"));
                }
                let pending = tracks.iter_mut().filter(|t| t.owner.is_none());
                for (t, &(start, end)) in pending.zip(&ranges) {
                    if end <= prefix {
                        continue;
                    }
                    if start >= size - suffix {
                        t.number = (t.number as i128 + old.lines as i128 - new.lines as i128)
                            .try_into()
                            .map_err(args::failed)?;
                    } else {
                        assign(t);
                    }
                }
            }
            carried = Some((older.value.content_root, old));
            current = older;
        } else {
            for t in tracks.iter_mut().filter(|t| t.owner.is_none()) {
                assign(t);
            }
        }
        if assigned != 0 {
            owners.push(Owner::read(rows, node)?);
            pending_lines -= assigned;
        }
        if pending_lines != 0 {
            node = parent.expect("lines still tracking an older file");
        }
    }
    // Admit complete line records together with their deduplicated origin facts.
    let display_clipped = tracks.iter().any(|t| t.clipped);
    let (mut lines, mut bytes) = (Vec::new(), 2048usize + path.len());
    for (i, t) in tracks.into_iter().enumerate() {
        let owner = t.owner.map(|index| &owners[index]);
        let origin_cost = owner
            .filter(|o| !o.admitted)
            .map_or(0, |o| super::super::facts::value_bytes(&o.value));
        let line = SdkValue::map([
            ("n", SdkValue::Int((from + i as u64) as i64)),
            ("owner", owner.map(|o| o.value.clone()).unwrap_or_default()),
            ("text", SdkValue::text(t.text.trim_end_matches('\n'))),
            ("lineTruncated", SdkValue::Bool(t.clipped)),
            ("clipped", SdkValue::Bool(t.clipped)),
            ("commit", SdkValue::opt_text(owner.map(|o| &o.id))),
            (
                "message",
                owner
                    .and_then(|o| o.value.get("message"))
                    .cloned()
                    .unwrap_or_default(),
            ),
        ]);
        let cost = super::super::facts::value_bytes(&line) + origin_cost;
        if bytes + cost > window::BYTES {
            if lines.is_empty() {
                return Err(super::super::paged::query::capacity(
                    "blame line and owner exceed reply budget",
                ));
            }
            next_line = Some(from + i as u64);
            break;
        }
        bytes += cost;
        if let Some(index) = t.owner {
            owners[index].admitted = true;
        }
        lines.push(line);
    }
    // A line that did not fit must not introduce an origin on this page.
    owners.retain(|o| o.admitted);
    owners.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let origins = owners.into_iter().map(|o| o.value).collect();
    let mut fields = root::header(snap, path);
    fields.extend([
        ("at", at),
        (
            "coverage",
            super::super::facts::coverage(
                if history_limited || display_clipped {
                    "partial"
                } else {
                    "complete"
                },
                Some(if coarse { "coarse" } else { "exact" }),
                if history_limited {
                    &["history_budget"]
                } else if display_clipped {
                    &["line_clipped"]
                } else {
                    &[]
                },
            ),
        ),
        ("lines", SdkValue::List(lines)),
        ("origins", SdkValue::List(origins)),
        ("versions", SdkValue::Int(versions)),
        ("comparisonCoarse", SdkValue::Bool(coarse)),
        (
            "nextLine",
            next_line.map_or(SdkValue::Null, |n| SdkValue::Int(n as i64)),
        ),
    ]);
    let answer = root::answer(fields)?;
    if super::super::facts::value_bytes(&answer) > window::BYTES {
        return Err(super::super::paged::query::capacity(
            "blame reply exceeds byte budget",
        ));
    }
    Ok(answer)
}
