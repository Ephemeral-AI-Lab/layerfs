//! Unified diffs over UTF-8 regular files in the private change Workspace.
use super::mutation::{read_failure, Mutation, Result};
use super::preview::Preview;
use crate::filesystem::path::path;
use crate::lookup::{invalid, refuse};
use layerfs_content::compare::{as_text, MAXIMUM_TEXT_BYTES};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_protocol::sdk::SdkValue;
use layerfs_vfs::ViewStat;

const NO_NEWLINE: &str = r"\ No newline at end of file";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Modify,
    Add,
    Delete,
}

impl Action {
    pub fn parse(action: &str) -> Result<Self> {
        match action {
            "modify" => Ok(Self::Modify),
            "add" => Ok(Self::Add),
            "delete" => Ok(Self::Delete),
            _ => Err(invalid("patch action must be modify, add or delete")),
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::Modify => "modify",
            Self::Add => "add",
            Self::Delete => "delete",
        }
    }
}

fn check_text(input: &str) -> Result<()> {
    if input.len() as u64 > MAXIMUM_TEXT_BYTES || input.contains('\0') {
        return Err(invalid(
            "a patch must be UTF-8 text of at most 1 MiB without NUL",
        ));
    }
    Ok(())
}

/// Validate a unified diff and partition it into atomic file.apply changes.
pub fn changes(input: &str) -> Result<SdkValue> {
    check_text(input)?;
    let lines: Vec<_> = input.split_inclusive('\n').collect();
    let mut rest = lines.as_slice();
    let mut changes = Vec::new();
    while let Some(head) = rest.first().map(|line| header(line)) {
        let git = head.starts_with("diff --git ");
        let mut mode = None;
        if git {
            rest = &rest[1..];
            while let Some(line) = rest.first().map(|line| header(line)) {
                if let Some(bits) = line.strip_prefix("new file mode ") {
                    mode = Some(match bits {
                        "100644" => "0644",
                        "100755" => "0755",
                        _ => return Err(invalid("a patch can only create regular files")),
                    });
                } else if let Some(bits) = line.strip_prefix("deleted file mode ") {
                    if !matches!(bits, "100644" | "100755") {
                        return Err(invalid("a patch can only delete regular files"));
                    }
                } else if !line.starts_with("index ") {
                    break;
                }
                rest = &rest[1..];
            }
        }
        let (old, new) = match rest {
            [old, new, tail @ ..] => {
                rest = tail;
                (filename(old, "--- ")?, filename(new, "+++ ")?)
            }
            _ => return Err(invalid("expected --- and +++ file headers in the patch")),
        };
        let (action, name) = match (old, new) {
            ("/dev/null", "/dev/null") => return Err(invalid("both patch paths are /dev/null")),
            ("/dev/null", new) => (Action::Add, new.strip_prefix("b/").unwrap_or(new)),
            (old, "/dev/null") => (Action::Delete, old.strip_prefix("a/").unwrap_or(old)),
            (old, new) => {
                let (old, new) = match (old.strip_prefix("a/"), new.strip_prefix("b/")) {
                    (Some(old), Some(new)) => (old, new),
                    _ => (old, new),
                };
                if old != new {
                    return Err(invalid("patch renames are unsupported; use file mv"));
                }
                (Action::Modify, new)
            }
        };
        let path = if name.starts_with('/') {
            path(name)?
        } else {
            path(&format!("/{name}"))?
        };
        if path == "/" {
            return Err(invalid("a patch needs a regular file path"));
        }
        let body = rest;
        hunks(&mut rest)?;
        let body = body[..body.len() - rest.len()].concat();
        let mut fields = vec![
            ("op".to_owned(), SdkValue::text("patch")),
            ("path".to_owned(), SdkValue::text(path)),
            ("action".to_owned(), SdkValue::text(action.word())),
            ("patch".to_owned(), SdkValue::text(body)),
        ];
        if let Some(mode) = mode {
            if action != Action::Add {
                return Err(invalid("new file mode belongs to an added file"));
            }
            fields.push(("mode".to_owned(), SdkValue::text(mode)));
        }
        changes.push(SdkValue::Map(fields));
    }
    if changes.is_empty() {
        return Err(invalid("patch is empty"));
    }
    Ok(SdkValue::List(changes))
}

fn header(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

fn filename<'a>(line: &'a str, prefix: &str) -> Result<&'a str> {
    let raw = header(line)
        .strip_prefix(prefix)
        .ok_or_else(|| invalid(format!("expected the {prefix:?} patch file header")))?;
    let name = raw.split('\t').next().unwrap_or_default();
    if name.is_empty() || name.starts_with('"') {
        return Err(invalid("patch paths must be nonempty and unquoted"));
    }
    Ok(name)
}

struct Hunk<'a> {
    old: usize,
    new: usize,
    lines: Vec<(u8, &'a str)>,
}

fn coordinate(word: &str, sign: char) -> Result<(usize, usize)> {
    let bad = || invalid("invalid unified diff hunk range");
    let word = word.strip_prefix(sign).ok_or_else(bad)?;
    let (start, count) = word.split_once(',').unwrap_or((word, "1"));
    let start: usize = start.parse().map_err(|_| bad())?;
    let count: usize = count.parse().map_err(|_| bad())?;
    let position = if count == 0 {
        start
    } else {
        start.checked_sub(1).ok_or_else(bad)?
    };
    Ok((position, count))
}

fn hunks<'a>(rest: &mut &[&'a str]) -> Result<Vec<Hunk<'a>>> {
    let mut hunks = Vec::new();
    while let Some(head) = rest
        .first()
        .and_then(|line| header(line).strip_prefix("@@ "))
    {
        let (ranges, _) = head
            .split_once(" @@")
            .ok_or_else(|| invalid("invalid unified diff hunk header"))?;
        let (left, right) = ranges
            .split_once(' ')
            .ok_or_else(|| invalid("expected two hunk ranges"))?;
        let (old, mut removed) = coordinate(left, '-')?;
        let (new, mut added) = coordinate(right, '+')?;
        *rest = &rest[1..];
        let mut lines = Vec::new();
        while removed > 0 || added > 0 {
            let Some((line, tail)) = rest.split_first() else {
                return Err(invalid("patch ended inside a hunk"));
            };
            let (op, text) = match line.as_bytes().first() {
                Some(op @ (b' ' | b'-' | b'+')) => (*op, &line[1..]),
                _ => return Err(invalid("invalid unified diff hunk line")),
            };
            let mismatch = || invalid("patch hunk line count does not match its header");
            if op != b'+' {
                removed = removed.checked_sub(1).ok_or_else(mismatch)?;
            }
            if op != b'-' {
                added = added.checked_sub(1).ok_or_else(mismatch)?;
            }
            *rest = tail;
            let text = if rest.first().is_some_and(|line| header(line) == NO_NEWLINE) {
                *rest = &rest[1..];
                text.strip_suffix('\n')
                    .filter(|line| !line.is_empty())
                    .ok_or_else(|| invalid("invalid no-newline marker"))?
            } else if text.ends_with('\n') {
                text
            } else {
                return Err(invalid(
                    "patch line has no newline; use the no-newline marker",
                ));
            };
            lines.push((op, text));
        }
        hunks.push(Hunk { old, new, lines });
    }
    if hunks.is_empty() {
        return Err(invalid(
            "expected a unified diff hunk after the file headers",
        ));
    }
    Ok(hunks)
}

enum Direction {
    Forward,
    Reverse,
}

fn patched(before: &str, body: &str, path: &str, direction: Direction) -> Result<String> {
    let lines: Vec<_> = body.split_inclusive('\n').collect();
    let mut rest = lines.as_slice();
    let mut hunks = hunks(&mut rest)?;
    if !rest.is_empty() {
        return Err(invalid("unexpected text after the last patch hunk"));
    }
    // The first validated section describes the deleted lines as well
    // as the additions. Its inverse recovers the input from the overlay
    // with the same position, context and newline checks as the edit.
    if matches!(direction, Direction::Reverse) {
        for hunk in &mut hunks {
            std::mem::swap(&mut hunk.old, &mut hunk.new);
            for (op, _) in &mut hunk.lines {
                *op = match *op {
                    b'+' => b'-',
                    b'-' => b'+',
                    other => other,
                };
            }
        }
    }
    let old: Vec<_> = before.split_inclusive('\n').collect();
    let mut current = 0;
    let mut written = 0;
    let mut after = String::new();
    let mismatch = |line| {
        refuse(
            "Conflict",
            format!("patch does not match {path} at line {line}"),
            SdkValue::Null,
        )
    };
    for hunk in hunks {
        if hunk.old < current || hunk.old > old.len() || hunk.new != written + hunk.old - current {
            return Err(mismatch(hunk.old.saturating_add(1)));
        }
        if hunk.old > current && !after.is_empty() && !after.ends_with('\n') {
            return Err(mismatch(current + 1));
        }
        for line in &old[current..hunk.old] {
            after.push_str(line);
        }
        written = hunk.new;
        current = hunk.old;
        for (op, line) in hunk.lines {
            if op != b'+' {
                if old.get(current) != Some(&line) {
                    return Err(mismatch(current + 1));
                }
                current += 1;
            }
            if op != b'-' {
                if !after.is_empty() && !after.ends_with('\n') {
                    return Err(mismatch(current.max(1)));
                }
                after.push_str(line);
                written += 1;
            }
        }
    }
    if current < old.len() && !after.is_empty() && !after.ends_with('\n') {
        return Err(mismatch(current + 1));
    }
    for line in &old[current..] {
        after.push_str(line);
    }
    if after.len() as u64 > MAXIMUM_TEXT_BYTES {
        return Err(invalid("the patched file would exceed 1 MiB"));
    }
    Ok(after)
}

/// Keep only unified hunks for multiply named files, bounded by the
/// input diff. No copies of the original or resulting files are retained.
#[derive(Default)]
pub(super) struct Sections(std::collections::BTreeMap<u64, Applied>);

struct Applied {
    // Modifying a second name ends same-path sequencing. A sequence of multiple
    // sections has no single hunk body we can compare verbatim.
    path: Option<String>,
    body: Option<String>,
}

impl Sections {
    fn alias(
        &mut self,
        stat: &ViewStat,
        path: &str,
        action: Action,
        body: &str,
    ) -> Option<&Applied> {
        use std::collections::btree_map::Entry;
        // A preceding deletion may have left just one name. The link
        // count limits new entries only, never lookups of earlier ones.
        match self.0.entry(stat.serial) {
            Entry::Vacant(entry) => {
                if stat.namespace_refs > 1 && action == Action::Modify {
                    entry.insert(Applied {
                        path: Some(path.to_owned()),
                        body: Some(body.to_owned()),
                    });
                }
                None
            }
            Entry::Occupied(entry) => {
                let first = entry.into_mut();
                let same_name = first.path.as_deref() == Some(path);
                if action == Action::Modify {
                    if same_name {
                        first.body = None;
                    } else {
                        first.path = None;
                    }
                }
                (!same_name).then_some(first)
            }
        }
    }
}

impl Mutation<'_> {
    fn patch_text(&self, stat: &ViewStat, path: &str) -> Result<String> {
        let mut bytes = Vec::with_capacity(stat.logical_len as usize);
        while (bytes.len() as u64) < stat.logical_len {
            let next = self.read(stat.serial, bytes.len() as u64, 32768)?;
            if next.is_empty() {
                return Err(crate::lookup::failed("patch target shortened"));
            }
            bytes.extend(next);
        }
        as_text(&bytes)
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("{path} is not UTF-8 text")))
    }

    // A deletion checks only the original, which can be much smaller
    // than the replacement. A sequence of edits has no single inverse.
    fn original_text(&self, serial: u64, path: &str) -> Result<String> {
        let base = self.view.base();
        let inode = base
            .inode(serial)
            .map_err(|error| read_failure(error.into()))?;
        let file = base
            .content(inode.value.content_root.to_bytes())
            .map_err(|error| read_failure(error.into()))?;
        if file.length() > MAXIMUM_TEXT_BYTES {
            return Err(invalid(format!(
                "{path}: a patch requires a regular text file of at most 1 MiB"
            )));
        }
        let mut bytes = Vec::new();
        file.read(0, file.length(), &mut bytes)
            .map_err(|error| read_failure(error.into()))?;
        String::from_utf8(bytes).map_err(|_| invalid(format!("{path} is not UTF-8 text")))
    }

    pub(super) fn patch(
        &mut self,
        path: &str,
        action: Action,
        body: &str,
        mode: Option<u32>,
        sections: Option<&mut Sections>,
        preview: Option<(&mut Preview, usize)>,
    ) -> Result<()> {
        check_text(body)?;
        let stat = self.optional(path)?;
        let before = match (action, stat) {
            (Action::Add, None) => String::new(),
            (Action::Add, Some(_)) => {
                return Err(refuse(
                    "Exists",
                    format!("{path} already exists"),
                    SdkValue::Null,
                ));
            }
            (_, None) => {
                return Err(refuse(
                    "NoSuchPath",
                    format!("{path} does not exist"),
                    SdkValue::Null,
                ))
            }
            (_, Some(stat)) => {
                if stat.kind != InodeKind::RegularFile || stat.logical_len > MAXIMUM_TEXT_BYTES {
                    return Err(invalid(format!(
                        "{path}: a patch requires a regular text file of at most 1 MiB"
                    )));
                }
                let replay = sections.and_then(|seen| seen.alias(&stat, path, action, body));
                match replay {
                    None => self.patch_text(&stat, path)?,
                    Some(_) if action == Action::Delete => self.original_text(stat.serial, path)?,
                    Some(first) => {
                        if first.body.as_deref() == Some(body) {
                            // Identical hunks already matched this exact inode.
                            return Ok(());
                        }
                        let current = self.patch_text(&stat, path)?;
                        let original = match &first.body {
                            Some(prior) => patched(&current, prior, path, Direction::Reverse)?,
                            None => self.original_text(stat.serial, path)?,
                        };
                        if patched(&original, body, path, Direction::Forward)? != current {
                            return Err(refuse(
                                "Conflict",
                                format!("patches disagree for hard links of {path}"),
                                SdkValue::Null,
                            ));
                        }
                        return Ok(());
                    }
                }
            }
        };
        let after = patched(&before, body, path, Direction::Forward)?;
        if action == Action::Delete {
            if !after.is_empty() {
                return Err(invalid(format!(
                    "deletion patch would leave content in {path}"
                )));
            }
            self.remove(path, false)?;
        } else {
            self.write(path, after.as_bytes(), mode)?;
        }
        if let Some((preview, index)) = preview {
            preview.record(path, index, Some(&before), Some(&after));
        }
        Ok(())
    }
}
