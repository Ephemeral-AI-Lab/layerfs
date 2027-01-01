//! Literal search for `file.grep`: a vector substring search over a whole
//! text part, with line numbers counted across the gaps and line
//! bounds found only around a match. A call scans each content once.
use super::window::{self, after_last_newline, newlines, Line, Open};
use layerfs_content::merge::{Rule, Rules};
use layerfs_content::{
    file::FileView, filesystem::tree::entries::EntryFacts, AuthenticatedObjects, ObjectId,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::HashMap;

/// Which paths a search reads and how it matches: each glob in the rules
/// syntax matches a path or one of its folders (`node_modules` leaves out
/// everything under such a folder), and `fold` matches ASCII letters of
/// either case.
#[derive(Default)]
pub struct Filters {
    /// Only paths this matches, when given.
    pub include: Option<Rules>,
    /// No path this matches.
    pub exclude: Option<Rules>,
    /// Whether ASCII letters match in either case.
    pub fold: bool,
}

impl Filters {
    /// The filters a search method's `include`, `exclude` and `ignoreCase`
    /// arguments ask for.
    pub fn of(args: &SdkValue) -> Result<Self, SdkRefusal> {
        let rules = |name: &str| match args.get(name) {
            None | Some(SdkValue::Null) => Ok(None),
            Some(SdkValue::Text(glob)) if !glob.is_empty() => {
                Ok(Some(Rules::of(std::slice::from_ref(glob))))
            }
            Some(_) => Err(crate::lookup::invalid(format!(
                "{name} must be a nonempty glob"
            ))),
        };
        Ok(Self {
            include: rules("include")?,
            exclude: rules("exclude")?,
            fold: match args.get("ignoreCase") {
                None | Some(SdkValue::Null) => false,
                Some(SdkValue::Bool(fold)) => *fold,
                Some(_) => return Err(crate::lookup::invalid("ignoreCase must be a boolean")),
            },
        })
    }

    /// Whether any filter was given.
    pub fn any(&self) -> bool {
        self.include.is_some() || self.exclude.is_some() || self.fold
    }

    /// Whether the walk leaves out `path` and, when a folder, what is under it.
    pub fn excluded(&self, path: &str) -> bool {
        self.exclude
            .as_ref()
            .is_some_and(|rules| rules.matching(path).is_some())
    }

    /// Whether the file at `path`, not excluded, is searched.
    pub fn included(&self, path: &str) -> bool {
        self.include
            .as_ref()
            .is_none_or(|rules| rules.matching(path).is_some())
    }
}

/// The globs of a `file.glob`: its `pattern` and the `patterns` given
/// beside it. A path is a result when any of them matches it.
pub struct Globs {
    rules: Vec<Rule>,
    patterns: Vec<String>,
}

impl Globs {
    /// The globs a `file.glob` call's `pattern` and `patterns` arguments
    /// name, in that order.
    pub fn of(args: &SdkValue) -> Result<Self, SdkRefusal> {
        let invalid =
            |what: &str| crate::lookup::invalid(format!("{what} must be a nonempty glob"));
        let mut patterns = match args.get("pattern") {
            Some(SdkValue::Text(glob)) if !glob.is_empty() => vec![glob.clone()],
            _ => return Err(invalid("pattern")),
        };
        match args.get("patterns") {
            None | Some(SdkValue::Null) => {}
            Some(SdkValue::List(more)) => {
                for glob in more {
                    match glob {
                        SdkValue::Text(glob) if !glob.is_empty() => patterns.push(glob.clone()),
                        _ => return Err(invalid("each of patterns")),
                    }
                }
            }
            Some(_) => {
                return Err(crate::lookup::invalid(
                    "patterns must be a list of nonempty globs",
                ))
            }
        }
        let rules = patterns.iter().map(|glob| Rule::glob(glob)).collect();
        Ok(Self { rules, patterns })
    }

    /// The globs, in the order given.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Whether more than the one `pattern` was given.
    pub fn several(&self) -> bool {
        self.patterns.len() > 1
    }

    /// Whether any glob matches the whole absolute `path`.
    pub fn matches_path(&self, path: &str) -> bool {
        self.rules.iter().any(|rule| rule.matches_path(path))
    }

    /// The literal folders every glob's results start with, as
    /// [`walk::leading`](crate::filesystem::tree::walk::leading) gives one
    /// glob's: their common folders, none when any glob may match anywhere.
    pub fn leading(&self) -> Option<String> {
        let mut common: Option<String> = None;
        for glob in &self.patterns {
            let folders = crate::filesystem::tree::walk::leading(glob)?;
            common = Some(match common {
                None => folders,
                Some(held) => {
                    let same = (held.bytes().zip(folders.bytes()))
                        .take_while(|(a, b)| a == b)
                        .count();
                    let cut = (held.as_bytes()[..same].iter())
                        .rposition(|byte| *byte == b'/')
                        .map_or(0, |slash| slash + 1);
                    held[..cut].to_owned()
                }
            });
        }
        common
    }
}

/// Every line holding `pattern`, in order, until `visit` stops. A line is its
/// bytes with its final LF, so a pattern with an LF anywhere but last matches
/// nothing. Fails `Binary` as [`window::lines`] does, after the lines before
/// the failing window.
pub fn matches(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    prefix: usize,
    pattern: &str,
    fold: bool,
    visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    matches_from(reader, entry, view, prefix, pattern, fold, 0, 1, visit)
}

/// [`matches`] resumed from a known `(start_offset, start_line)` line boundary.
#[allow(clippy::too_many_arguments)]
pub fn matches_from(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    prefix: usize,
    pattern: &str,
    fold: bool,
    start_offset: u64,
    start_line: u64,
    visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    matches_bounded_from(
        reader,
        entry,
        view,
        prefix,
        pattern,
        fold,
        start_offset,
        start_line,
        u64::MAX,
        visit,
    )
    .map(|_| ())
    .map_err(window::without_scan_detail)
}

/// Literal matching with an actual delivered-byte budget; the legacy wrapper is unchanged.
/// With `fold`, ASCII letters match in either case: the search runs over
/// a lowercased copy of each part, as long as the part, and lines are
/// taken from the part itself.
#[allow(clippy::too_many_arguments)]
pub fn matches_bounded(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    prefix: usize,
    pattern: &str,
    fold: bool,
    budget: u64,
    visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<window::Scan, SdkRefusal> {
    matches_bounded_from(
        reader, entry, view, prefix, pattern, fold, 0, 1, budget, visit,
    )
}

/// [`matches_bounded`] resumed from a known `(start_offset, start_line)` line boundary.
#[allow(clippy::too_many_arguments)]
pub fn matches_bounded_from(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    prefix: usize,
    pattern: &str,
    fold: bool,
    start_offset: u64,
    start_line: u64,
    budget: u64,
    mut visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<window::Scan, SdkRefusal> {
    let folded = fold.then(|| pattern.to_ascii_lowercase());
    let pattern = folded.as_deref().unwrap_or(pattern);
    let never = pattern.as_bytes()[..pattern.len() - 1].contains(&b'\n');
    // The open line's last bytes, for a match that crosses into the next part.
    let keep = pattern.len() - 1;
    let finder = memchr::memmem::Finder::new(pattern.as_bytes());
    let (mut open, mut matched, mut tail, mut stopped) =
        (Open::from_line(start_line), false, String::new(), false);
    let mut offset = start_offset;
    let scan = window::texts_bounded_from(reader, entry, view, start_offset, budget, |text| {
        let lowered = fold.then(|| text.to_ascii_lowercase());
        let hay = lowered.as_deref().unwrap_or(text);
        let bytes = text.as_bytes();
        let chunk_start = offset;
        offset += bytes.len() as u64;
        if never {
            open.number += newlines(bytes);
            return Ok(true);
        }
        if !matched && !tail.is_empty() {
            let line = memchr::memchr(b'\n', bytes).map_or(bytes.len(), |i| i + 1);
            let mut reach = line.min(keep);
            while !text.is_char_boundary(reach) {
                reach += 1;
            }
            matched = format!("{tail}{}", &hay[..reach]).contains(pattern);
        }
        let mut at = 0;
        loop {
            if matched {
                let Some(i) = memchr::memchr(b'\n', &bytes[at..]) else {
                    open.take(&bytes[at..], prefix);
                    return Ok(true);
                };
                open.take(&bytes[at..at + i + 1], prefix);
                let end_offset = chunk_start + (at + i + 1) as u64;
                if !visit(open.number, open.finish(true, end_offset))? {
                    stopped = true;
                    return Ok(false);
                }
                (open.number, matched, at) = (open.number + 1, false, at + i + 1);
                tail.clear();
                continue;
            }
            let found = finder.find(&hay.as_bytes()[at..]).map(|i| at + i);
            let end = found.unwrap_or(bytes.len());
            let gap = &bytes[at..end];
            let begin = match after_last_newline(gap) {
                Some(after) => {
                    open.number += newlines(gap);
                    open.clear();
                    tail.clear();
                    at + after
                }
                None => at,
            };
            open.take(&bytes[begin..end], prefix);
            if let Some(found) = found {
                (matched, at) = (true, found);
                continue;
            }
            let part = &hay[begin..];
            let mut cut = part.len().saturating_sub(keep);
            while !part.is_char_boundary(cut) {
                cut -= 1;
            }
            tail.push_str(&part[cut..]);
            let mut cut = tail.len().saturating_sub(keep);
            while !tail.is_char_boundary(cut) {
                cut -= 1;
            }
            tail.drain(..cut);
            return Ok(true);
        }
    })?;
    if !stopped && matched {
        visit(open.number, open.finish(true, offset))?;
    }
    Ok(scan)
}

/// What one content's complete scan reported: its lines, then whether it
/// failed `Binary`.
struct Found {
    lines: Vec<(u64, Line)>,
    binary: bool,
}

/// Bytes of scan results one call keeps for its other paths with the same
/// content: the reply budget. A result is kept whole or not at all, and
/// nothing outlives the call.
const KEPT: usize = super::super::tree::positional::REPLY_BUDGET;
/// Bytes a kept result costs beyond its lines' text.
const ENTRY: usize = 64;

/// One call's reuse of scans by content identity: files with one content
/// give the same lines, so the second and later are answered from the first.
#[derive(Default)]
pub struct Reuse {
    found: HashMap<ObjectId, Found>,
    spent: usize,
}

impl Reuse {
    /// True when a scan of the content `id` is kept.
    pub fn kept(&self, id: &ObjectId) -> bool {
        self.found.contains_key(id)
    }

    /// Keeps that the content `id` has no matching line, as a scan of it
    /// would.
    pub fn none(&mut self, id: ObjectId) {
        if self.spent + ENTRY <= KEPT && !self.kept(&id) {
            self.spent += ENTRY;
            let (lines, binary) = (Vec::new(), false);
            self.found.insert(id, Found { lines, binary });
        }
    }

    /// [`matches`] for `entry`, from a kept result when its content was
    /// scanned before in this call.
    #[allow(clippy::too_many_arguments)]
    pub fn matches(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        entry: &EntryFacts,
        view: Option<FileView>,
        prefix: usize,
        pattern: &str,
        fold: bool,
        mut visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
    ) -> Result<(), SdkRefusal> {
        let id = entry.value.content_root;
        if let Some(found) = self.found.get(&id) {
            for (n, line) in &found.lines {
                if !visit(*n, line.clone())? {
                    return Ok(());
                }
            }
            return if found.binary {
                Err(window::binary())
            } else {
                Ok(())
            };
        }
        let (mut lines, mut cost, mut complete) = (Vec::new(), ENTRY, true);
        let result = matches(reader, entry, view, prefix, pattern, fold, |n, line| {
            cost += line.text.len() + ENTRY;
            if self.spent + cost <= KEPT {
                lines.push((n, line.clone()));
            }
            let more = visit(n, line)?;
            complete &= more;
            Ok(more)
        });
        let binary = match &result {
            Ok(()) => false,
            Err(refusal) if refusal.code == "Binary" => true,
            Err(_) => return result,
        };
        if complete && self.spent + cost <= KEPT {
            self.spent += cost;
            self.found.insert(id, Found { lines, binary });
        }
        result
    }
}
