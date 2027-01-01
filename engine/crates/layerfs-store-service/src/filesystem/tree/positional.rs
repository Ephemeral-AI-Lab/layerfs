//! Positional reads of one snapshot, with numeric paging and bounded
//! streaming text windows.
use super::{
    super::{
        cache::{self, Cached},
        facts,
        root::{answer, found, header, kind_name, size_in, Snap},
        text::{grep, search, sift, window},
    },
    visibility::Visibility,
    walk,
};
use crate::lookup::{self as args, invalid, Answer, Arg};
use layerfs_content::{
    compare::memo::Memo,
    filesystem::name::path::PathName,
    filesystem::tree::entries::EntryFacts,
    filesystem::tree::{
        attribute::{read_portable, AttributeReadWork},
        directory::read::{list_after, list_after_bytes_ahead, DirectoryReadWork},
        pages::DirectoryRoot,
    },
    object::inode_leaf::InodeKind,
    AuthenticatedObjects,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

pub const REPLY_BUDGET: usize = window::BYTES;
/// What a read adds to a listing's answer after its page is built: the
/// saved anchor (`at`, its Branch name escaped) and `removed_count`.
const ANCHOR_BYTES: usize = 1024;

/// The bytes a listing page's items and cursor may take: the reply budget
/// less the answer's other fields (`skeleton`, its cursor empty) and the
/// anchor, so the finished answer fits the budget.
fn room(skeleton: Vec<(&'static str, SdkValue)>) -> usize {
    let fixed = facts::value_bytes(&SdkValue::Map(
        skeleton
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ));
    REPLY_BUDGET.saturating_sub(fixed + ANCHOR_BYTES)
}

/// The bytes a `file.grep` page's items and cursor may take under the
/// answer `header`: the cursor's fixed fields at their largest, its file and
/// root charged with each item.
pub fn grep_room(mut skeleton: Vec<(&'static str, SdkValue)>) -> usize {
    skeleton.extend(paging_fields());
    skeleton.push(("skipped", SdkValue::Int(i64::MAX)));
    let cursor = SdkValue::map([
        ("path", SdkValue::text("")),
        ("skipped", SdkValue::Int(i64::MAX)),
        ("offset", SdkValue::Int(i64::MAX)),
        ("line", SdkValue::Int(i64::MAX)),
        ("following", SdkValue::Int(i64::MAX)),
        ("root", SdkValue::text("")),
        ("proof", SdkValue::text("0".repeat(64))),
    ]);
    skeleton.push(("nextResume", cursor));
    room(skeleton)
}

/// List and glob resume at the last admitted row, only when another row exists.
fn next_text(items: &[SdkValue], field: &str, more: bool) -> SdkValue {
    if more {
        SdkValue::opt_text(items.last().and_then(|row| row.get_text(field)))
    } else {
        SdkValue::Null
    }
}

/// A listing's paging fields at their largest, for [`room`].
fn paging_fields() -> [(&'static str, SdkValue); 3] {
    [
        ("items", SdkValue::List(Vec::new())),
        ("hasMore", SdkValue::Bool(true)),
        ("nextPagePos", SdkValue::Int(i64::MAX)),
    ]
}

/// One window of the file at `path`: lines `start` through `end`, as far as
/// the reply budget allows. With `binary`, a file that is not text answers
/// `binary: true` and its `size` instead of being refused `Binary`.
///
/// `entry` is the call's one path lookup (#818 R3), made through a memo
/// over `cached`; the file's own objects are read through the caches only.
#[allow(clippy::too_many_arguments)]
pub fn read(
    cached: &Cached,
    snap: &Snap,
    path: &str,
    entry: Option<EntryFacts>,
    start: Arg<u64>,
    end: Arg<u64>,
    start_offset: Option<u64>,
    binary: bool,
) -> Answer {
    let entry = found(snap, path, entry)?;
    let (start, end) = (start?, end?);
    if end < start {
        return Err(invalid("endLine must be at least startLine"));
    }
    let (scan_offset, scan_line) = match start_offset {
        Some(0) if start != 1 => return Err(invalid("startOffset 0 requires startLine 1")),
        Some(offset) => (offset, start),
        None => (0, 1),
    };

    let (mut content, mut next, mut clipped) = (String::new(), None, false);
    // a line past the asked end is the next line, but the read is whole
    let (mut last, mut last_end_offset, mut asked) = (None, None, false);
    let scanned = window::lines_from(
        cached,
        &entry,
        None,
        scan_offset,
        scan_line,
        REPLY_BUDGET,
        start,
        |n, line| {
            if n > end {
                (next, asked) = (Some(n), true);
                return Ok(false);
            }
            if !content.is_empty() && content.len() + line.text.len() > REPLY_BUDGET {
                next = Some(n);
                return Ok(false);
            }
            clipped |= line.truncated;
            last = Some(n);
            last_end_offset = Some(line.end_offset);
            content.push_str(&line.text);
            Ok(true)
        },
    );
    match scanned {
        Err(refusal) if binary && refusal.code == "Binary" => {
            let mut fields = header(snap, path);
            fields.extend([
                ("binary", SdkValue::Bool(true)),
                ("size", SdkValue::Int(size_in(cached, &entry)? as i64)),
            ]);
            return answer(fields);
        }
        other => other?,
    }
    let next_offset = next.and(last_end_offset);
    // Return either aggregate text or per-line data, avoiding duplicate payload on the wire.
    let mut fields = header(snap, path);
    fields.extend([
        ("text", SdkValue::text(content)),
        ("startLine", SdkValue::Int(start as i64)),
        (
            "endLine",
            last.map_or(SdkValue::Null, |n| SdkValue::Int(n as i64)),
        ),
        ("lineTruncated", SdkValue::Bool(clipped)),
        (
            "truncated",
            SdkValue::Bool(clipped || (next.is_some() && !asked)),
        ),
        (
            "nextLine",
            next.map_or(SdkValue::Null, |n| SdkValue::Int(n as i64)),
        ),
        (
            "nextOffset",
            next_offset.map_or(SdkValue::Null, |o| SdkValue::Int(o as i64)),
        ),
        ("size", SdkValue::Int(size_in(cached, &entry)? as i64)),
    ]);
    answer(fields)
}

/// The type, inode, size, permission mode and modification time of the
/// entry at `path`, the call's one lookup (#818 R3). An inline mode costs
/// no object read.
pub fn stat(cached: &Cached, snap: &Snap, path: &str, entry: Option<EntryFacts>) -> Answer {
    let entry = found(snap, path, entry)?;
    let metadata = read_portable(
        cached,
        entry.value.metadata_root,
        entry.value.kind,
        &mut AttributeReadWork::default(),
    )
    .map_err(args::content)?;
    let mut fields = header(snap, path);
    fields.extend([
        ("type", SdkValue::text(kind_name(entry.value.kind))),
        ("inode", SdkValue::Int(entry.serial as i64)),
        ("size", SdkValue::Int(size_in(cached, &entry)? as i64)),
        ("mode", SdkValue::Int(i64::from(metadata.mode))),
        (
            "modifiedMs",
            SdkValue::Int(
                metadata.mtime_seconds.saturating_mul(1000)
                    + i64::from(metadata.mtime_nanoseconds / 1_000_000),
            ),
        ),
        // The same time to the nanosecond, as saved: two times that differ
        // below a millisecond still read apart (layerfs-project#280).
        (
            "modifiedNs",
            SdkValue::Int(
                metadata
                    .mtime_seconds
                    .saturating_mul(1_000_000_000)
                    .saturating_add(i64::from(metadata.mtime_nanoseconds)),
            ),
        ),
    ]);
    answer(fields)
}

/// One page of the directory at `path`, the call's one lookup (#818 R3),
/// `paging` (limit, offset) from the caller.
///
/// The call's shared listing reader supplies previously decoded pages to the
/// directory and inode lookups. `seen` drops the hidden entries; a caller that
/// already counted the directory's hidden children passes `None` when it found
/// none, since then no listed entry is hidden.
#[allow(clippy::too_many_arguments)]
pub fn list(
    pages: &dyn AuthenticatedObjects,
    snap: &Snap,
    path: &str,
    entry: Option<EntryFacts>,
    seen: Option<&Visibility>,
    paging: Arg<(usize, u64)>,
    mut after: Option<PathName>,
    wide: bool,
) -> Answer {
    let dir = found(snap, path, entry)?;
    if dir.value.kind != InodeKind::Directory {
        return Err(args::refuse(
            "NotDirectory",
            "expected a directory",
            SdkValue::Null,
        ));
    }
    let (limit, pos) = paging?;
    let keyed = after.is_some();
    let mut skeleton = header(snap, path);
    skeleton.extend(paging_fields());
    let room = room(skeleton);
    let (mut skipped, mut items, mut spent, mut more) = (0u64, Vec::new(), 0, false);
    'pages: loop {
        let page = if wide {
            list_after_bytes_ahead(
                pages,
                DirectoryRoot(dir.value.content_root),
                after.as_ref().map(PathName::as_bytes),
                walk::WIDE_DIRECTORY_WINDOW,
                REPLY_BUDGET,
                &mut DirectoryReadWork::default(),
            )
        } else {
            list_after(
                pages,
                DirectoryRoot(dir.value.content_root),
                after.as_ref(),
                64,
                REPLY_BUDGET,
                &mut DirectoryReadWork::default(),
            )
        }
        .map_err(args::content)?;
        let mut taken = Vec::new();
        for (name, serial) in &page.entries {
            if seen.is_some_and(|seen| {
                seen.hidden(&layerfs_content::filesystem::tree::entries::join(
                    path, name,
                ))
                .is_some()
            }) {
                continue;
            }
            if skipped < pos {
                skipped += 1;
                continue;
            }
            // Charged as answered, the type at its longest name, with the
            // cursor (`nextAfterName`) it would end the page with.
            let joined = layerfs_content::filesystem::tree::entries::join(path, name);
            let cost = facts::entry_bytes(name.as_str(), &joined, *serial as i64) + 1;
            let cursor = facts::text_bytes(name.as_str());
            if !args::admit(
                items.len() + taken.len(),
                limit,
                spent,
                cost + cursor,
                room,
                || format!("entry {joined}"),
            )? {
                more = true;
                break;
            }
            spent += cost;
            taken.push((name, joined, *serial));
        }
        // The page's entries are looked up together, one descent per level.
        let serials: Vec<u64> = taken.iter().map(|(_, _, serial)| *serial).collect();
        let values = snap.tree.values(pages, &serials).map_err(args::content)?;
        for ((name, joined, serial), value) in taken.into_iter().zip(values) {
            let value = value.ok_or_else(|| args::failed("missing bound inode"))?;
            items.push(SdkValue::map([
                ("name", SdkValue::text(name.as_str())),
                ("path", SdkValue::text(joined)),
                ("type", SdkValue::text(kind_name(value.kind))),
                ("inode", SdkValue::Int(serial as i64)),
            ]));
        }
        if more {
            break 'pages;
        }
        match page.continuation {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let next = args::next_page(pos, items.len(), more && !keyed);
    let next_after_name = next_text(&items, "name", more);
    let mut fields = header(snap, path);
    fields.extend([
        ("items", SdkValue::List(items)),
        ("hasMore", SdkValue::Bool(more)),
        ("nextPagePos", next),
        ("nextAfterName", next_after_name),
    ]);
    answer(fields)
}

/// Keyset resume state for `file.grep`, avoiding O(N^2) re-scanning of earlier
/// files and earlier bytes within a file across pages.
#[derive(Clone, Copy, Debug)]
pub struct GrepResume<'a> {
    pub root: Option<&'a str>,
    pub path: &'a str,
    pub skip: u64,
    pub skipped: i64,
    pub offset: Option<u64>,
    pub line: Option<u64>,
    pub following: usize,
    pub done: bool,
}

/// Byte offset, line number and remaining context within a file.
type Position = (u64, u64, usize);

struct InFileResume<'a> {
    root: Option<&'a str>,
    path: &'a str,
    position: Position,
}

/// One page of the lines under `path` that contain `pattern`, a nonempty
/// literal the caller checked, in the files `filters` leave in; binary
/// files are skipped and counted. The walk starts from `entry`, the call's
/// one lookup (#818 R3), and reads through its `memo`.
#[allow(clippy::too_many_arguments)]
pub fn grep<'a>(
    cached: &'a Cached,
    memo: Memo<'a>,
    snap: &'a Snap,
    pattern: &str,
    path: Option<&str>,
    roots: BTreeMap<String, EntryFacts>,
    seen: &Visibility,
    filters: &search::Filters,
    options: &grep::Options,
    limit: usize,
    pos: u64,
    resume: Option<GrepResume<'_>>,
) -> Answer {
    let effective_pos = match resume {
        Some(r) if r.done || r.offset.is_some() => 0,
        Some(r) => r.skip,
        None => pos,
    };
    let in_file_resume = resume.and_then(|r| {
        if r.done {
            return None;
        }
        Some(InFileResume {
            root: r.root,
            path: r.path,
            position: (r.offset?, r.line?, r.following),
        })
    });
    let mut page = Page {
        room: grep_room(header(snap, path.unwrap_or("/"))),
        pattern,
        limit,
        pos: effective_pos,
        items: Vec::new(),
        found: 0,
        spent: 0,
        more: false,
        refused: None,
        skipped: resume.map_or(0, |r| r.skipped),
        fold: filters.fold,
        options,
        in_file_resume,
        active_root: String::new(),
        last_match: None,
        last_position: None,
        last_emitted_skipped: resume.map_or(0, |r| r.skipped),
        ahead: cache::ROOTS,
    };
    let mut reuse = search::Reuse::default();
    // The walk and the file scans share one call's read caches; files are
    // scanned in walk order, a window of them at a time.
    let mut window = Vec::new();
    let excluded = |file: &str| filters.excluded(file);
    let wide = cached.wide();
    let mut files = cache::ROOTS;
    let few = Cell::new(true);
    let mut walked = BTreeSet::new();
    let mut first_memo = Some(memo);
    let mut pending_resume = resume;
    for (root, entry) in roots {
        if page.more {
            break;
        }
        if walked.contains("/")
            || root
                .match_indices('/')
                .skip(1)
                .any(|(offset, _)| walked.contains(&root[..offset]))
        {
            continue;
        }
        let (after_path, inclusive) = match pending_resume {
            Some(r) => {
                if let Some(target_root) = r.root {
                    if root.as_str() < target_root {
                        walked.insert(root);
                        continue;
                    }
                    if root.as_str() == target_root {
                        pending_resume = None;
                        (Some(r.path), !r.done)
                    } else {
                        pending_resume = None;
                        (None, false)
                    }
                } else {
                    pending_resume = None;
                    (Some(r.path), !r.done)
                }
            }
            None => (None, false),
        };
        page.active_root.clear();
        page.active_root.push_str(&root);
        walk::search(
            first_memo.take().unwrap_or_else(|| Memo::new(cached)),
            snap,
            &root,
            entry,
            None,
            (!wide).then_some(&few),
            after_path,
            inclusive,
            excluded,
            |file, entry| {
                if entry.value.kind == InodeKind::RegularFile
                    && seen.hidden(file).is_none()
                    && filters.included(file)
                {
                    window.push((file.to_owned(), entry));
                }
                if window.len() == files {
                    page.scan(cached, &mut reuse, &mut window)?;
                    few.set(nearly_empty(page.items.len(), limit));
                    files = match wide {
                        true => (4 * files).min(cache::GATHERED),
                        false => page.ahead,
                    };
                }
                Ok(!page.more)
            },
        )?;
        if !page.more {
            page.scan(cached, &mut reuse, &mut window)?;
        }
        walked.insert(root);
    }
    if let Some(refusal) = page.refused {
        return Err(refusal);
    }
    let Page {
        items,
        more,
        skipped,
        last_match,
        last_position,
        last_emitted_skipped,
        ..
    } = page;
    let next = args::next_page(pos, items.len(), more);
    let next_resume = if more {
        last_match.map(|(file, root)| {
            let mut m = vec![
                ("path".to_owned(), SdkValue::text(file)),
                ("skipped".to_owned(), SdkValue::Int(last_emitted_skipped)),
            ];
            if let Some((offset, line, following)) = last_position {
                m.push(("offset".to_owned(), SdkValue::Int(offset as i64)));
                m.push(("line".to_owned(), SdkValue::Int(line as i64)));
                if following > 0 {
                    m.push(("following".to_owned(), SdkValue::Int(following as i64)));
                }
            } else {
                m.push(("done".to_owned(), SdkValue::Bool(true)));
            }
            m.push(("root".to_owned(), SdkValue::text(root)));
            SdkValue::Map(m)
        })
    } else {
        None
    };
    let mut fields = header(snap, path.unwrap_or("/"));
    fields.extend([
        ("items", SdkValue::List(items)),
        ("skipped", SdkValue::Int(skipped)),
        ("hasMore", SdkValue::Bool(!matches!(next, SdkValue::Null))),
        ("nextPagePos", next),
        ("nextResume", next_resume.unwrap_or(SdkValue::Null)),
    ]);
    answer(fields)
}

/// One grep page's results so far.
struct Page<'p> {
    /// The bytes its items and cursor may take.
    room: usize,
    pattern: &'p str,
    limit: usize,
    pos: u64,
    items: Vec<SdkValue>,
    found: u64,
    spent: usize,
    more: bool,
    /// Why the page stopped without an item: its first does not fit alone.
    refused: Option<SdkRefusal>,
    skipped: i64,
    fold: bool,
    options: &'p grep::Options,
    in_file_resume: Option<InFileResume<'p>>,
    active_root: String,
    /// The last file that contributed a row, and its search root.
    last_match: Option<(String, String)>,
    /// None means that file is finished, including a whole-file summary.
    last_position: Option<Position>,
    last_emitted_skipped: i64,
    /// Files the next window gathers where a demand is no round trip.
    ahead: usize,
}

impl Page<'_> {
    /// Scans `window`'s files in order until the page is full, their roots
    /// read a batch at a time as the scan comes to it, the batch before
    /// dropped; contents already scanned in this call are not read.
    fn scan(
        &mut self,
        cached: &Cached,
        reuse: &mut search::Reuse,
        window: &mut Vec<(String, EntryFacts)>,
    ) -> Result<(), SdkRefusal> {
        let needle = sift::Needle {
            pattern: self.pattern,
            fold: self.fold,
            options: self.options,
        };
        // One line past the limit ends the page.
        let need = (self.limit - self.items.len())
            .saturating_add(usize::try_from(self.pos - self.found).unwrap_or(usize::MAX))
            .saturating_add(1);
        // PG (cached.wide()) uses CARRIED_PACKS + ranges_sql (66 rt vs sift's 103 rt on 1 MiB windows).
        let sifted = if !cached.wide() {
            sift::sift(cached, needle, reuse, window, need)?
        } else {
            None
        };
        if let Some(sifted) = &sifted {
            self.ahead = sifted.ahead(window.len(), need);
        }
        let mut ids = Vec::new();
        if sifted.is_none() {
            let mut named = BTreeSet::new();
            let contents = window.iter().map(|(_, entry)| entry.value.content_root);
            ids.extend(contents.filter(|id| !reuse.kept(id) && named.insert(*id)));
        }
        let mut sifted = sifted.unwrap_or_default();
        let mut batches = cached.batched(&ids)?.into_iter();
        // The contents not yet scanned, and the views read of the first.
        let (mut unread, mut views) = (ids.iter().peekable(), Vec::new().into_iter());
        let (pattern, fold) = (self.pattern, self.fold);
        for (file, entry) in window.drain(..) {
            if self.more {
                continue;
            }
            let file_resume = self.in_file_resume.as_ref().and_then(|r| {
                let root_ok = r.root.is_none_or(|root| root == self.active_root);
                (root_ok && r.path == file).then_some(r.position)
            });
            if file_resume.is_some() {
                self.in_file_resume = None;
            }
            let content = entry.value.content_root;
            let refused = (sifted.refused.last()).is_some_and(|(first, _)| *first == content);
            if let Some((_, refusal)) = refused.then(|| sifted.refused.pop()).flatten() {
                return Err(refusal);
            }
            if file_resume.is_none() {
                if let Some(binary) = sifted.none.get(&content) {
                    self.skipped += i64::from(*binary);
                    continue;
                }
            }
            let mut view = sifted.views.get(&content).cloned();
            if unread.next_if_eq(&&content).is_some() {
                if views.len() == 0 {
                    let batch = batches.next().unwrap_or_default();
                    views = cached.open(&ids[batch])?.into_iter();
                }
                view = views.next();
            }
            let absent = file_resume.is_none() && self.options.absent(view.as_ref());
            if absent {
                reuse.none(content);
            }
            let before = self.items.len();
            let scan = if absent {
                Ok(())
            } else if self.options.uses_literal_scan() {
                if self.options.summary() {
                    if reuse.kept(&content) {
                        Ok(())
                    } else {
                        let (start_offset, start_line, _) = file_resume.unwrap_or((0, 1, 0));
                        let mut count = 0i64;
                        let options = self.options;
                        let result = search::matches_checked(
                            cached,
                            &entry,
                            view,
                            0,
                            pattern,
                            fold,
                            start_offset,
                            start_line,
                            Some(grep::MATCH_BYTES),
                            |_, _| {
                                count += 1;
                                Ok(!options.files_only)
                            },
                        );
                        if count == 0 && file_resume.is_none() && result.is_ok() {
                            reuse.none(content);
                        }
                        if count > 0
                            && (result.is_ok() || matches!(&result, Err(e) if e.code == "Binary"))
                        {
                            let mut item = vec![("path", SdkValue::text(&file))];
                            if options.count {
                                item.push(("count", SdkValue::Int(count)));
                            }
                            self.push(
                                &file,
                                SdkValue::Map(
                                    item.into_iter()
                                        .map(|(key, value)| (key.to_owned(), value))
                                        .collect(),
                                ),
                                None,
                            );
                        }
                        result
                    }
                } else if let Some((start_offset, start_line, _)) = file_resume {
                    search::matches_from(
                        cached,
                        &entry,
                        view,
                        1024,
                        pattern,
                        fold,
                        start_offset,
                        start_line,
                        |n, line| Ok(self.line(&file, n, line, 0)),
                    )
                } else {
                    reuse.matches(cached, &entry, view, 1024, pattern, fold, |n, line| {
                        Ok(self.line(&file, n, line, 0))
                    })
                }
            } else if reuse.kept(&content) {
                Ok(())
            } else {
                let (start_offset, start_line, start_following) = file_resume.unwrap_or((0, 1, 0));
                let mut count = 0;
                let options = self.options;
                let result = options.scan_from(
                    cached,
                    &entry,
                    view,
                    pattern,
                    fold,
                    start_offset,
                    start_line,
                    start_following,
                    |n, line, following| {
                        if options.summary() {
                            count += 1;
                            !options.files_only
                        } else {
                            self.line(&file, n, line, following)
                        }
                    },
                );
                if count > 0 && (result.is_ok() || matches!(&result, Err(e) if e.code == "Binary"))
                {
                    let mut item = vec![("path", SdkValue::text(&file))];
                    if options.count {
                        item.push(("count", SdkValue::Int(count)));
                    }
                    self.push(
                        &file,
                        SdkValue::Map(
                            item.into_iter()
                                .map(|(key, value)| (key.to_owned(), value))
                                .collect(),
                        ),
                        None,
                    );
                }
                result
            };
            match scan {
                Err(e) if e.code == "Binary" => self.skipped += 1,
                other => other?,
            }
            // Lookahead can finish other files without admitting a row.
            // Keep the position and skip count of the last admitted row.
            if self.items.len() != before {
                self.last_match = Some((file, self.active_root.clone()));
                if !self.more {
                    self.last_position = None;
                    self.last_emitted_skipped = self.skipped;
                }
            }
        }
        Ok(())
    }

    /// Takes one matching line; false when the page is full.
    fn line(&mut self, file: &str, n: u64, line: window::Line, following: usize) -> bool {
        let end_offset = line.end_offset;
        let mut fields = vec![
            ("path".to_owned(), SdkValue::text(file)),
            ("line".to_owned(), SdkValue::Int(n as i64)),
            ("text".to_owned(), SdkValue::text(line.text)),
            ("lineTruncated".to_owned(), SdkValue::Bool(line.truncated)),
        ];
        if !line.matched {
            fields.push(("context".to_owned(), SdkValue::Bool(true)));
        }
        self.push(
            file,
            SdkValue::Map(fields),
            Some((end_offset, n + 1, following)),
        )
    }

    fn push(&mut self, file: &str, item: SdkValue, position: Option<Position>) -> bool {
        if self.found < self.pos {
            self.found += 1;
            return true;
        }
        let cost = facts::value_bytes(&item) + 1;
        // The cursor this item would end the page with names its file and root.
        let cursor = facts::text_bytes(file) + facts::text_bytes(&self.active_root);
        match args::admit(
            self.items.len(),
            self.limit,
            self.spent,
            cost + cursor,
            self.room,
            || format!("match in {file}"),
        ) {
            Ok(true) => {}
            Ok(false) => {
                self.more = true;
                return false;
            }
            Err(refusal) => {
                (self.more, self.refused) = (true, Some(refusal));
                return false;
            }
        }
        self.spent += cost;
        self.last_position = position;
        self.last_emitted_skipped = self.skipped;
        self.items.push(item);
        true
    }
}

/// One page of the paths under `path` that one of `globs` matches and
/// that `filters` do not leave out, each `{ path, type, inode }` as a
/// folder listing's entry. The walk starts from `entry`, the call's one
/// lookup (#818 R3), and reads through its `memo`.
#[allow(clippy::too_many_arguments)]
pub fn glob<'a>(
    memo: Memo<'a>,
    snap: &'a Snap,
    globs: &search::Globs,
    path: &str,
    entry: Option<EntryFacts>,
    seen: &Visibility,
    filters: &search::Filters,
    limit: usize,
    pos: u64,
    after_path: Option<&str>,
    wide: bool,
) -> Answer {
    let effective_pos = if after_path.is_some() { 0 } else { pos };
    let mut skeleton = header(snap, path);
    skeleton.extend(paging_fields());
    let room = room(skeleton);
    let (mut items, mut found, mut spent, mut more) = (Vec::new(), 0u64, 0, false);
    // Only the folders the pattern's literal leading folders allow.
    let top = super::super::root::found(snap, path, entry)?;
    let within = globs.leading();
    let excluded = |file: &str| filters.excluded(file);
    let few = Cell::new(true);
    walk::search(
        memo,
        snap,
        path,
        top,
        within,
        (!wide).then_some(&few),
        after_path,
        false,
        excluded,
        |file, entry| {
            if seen.hidden(file).is_some() {
                return Ok(true);
            }
            if !globs.matches_path(file) {
                return Ok(true);
            }
            if found < effective_pos {
                found += 1;
                return Ok(true);
            }
            let item = glob_item(file, &entry);
            // The path answers twice on a page it ends: in its item and as
            // the cursor.
            let cost = facts::value_bytes(&item) + 1;
            let cursor = facts::text_bytes(file);
            if !args::admit(items.len(), limit, spent, cost + cursor, room, || {
                format!("path {file}")
            })? {
                more = true;
                return Ok(false);
            }
            spent += cost;
            items.push(item);
            few.set(nearly_empty(items.len(), limit));
            Ok(true)
        },
    )?;
    let next = args::next_page(pos, items.len(), more);
    let next_after = next_text(&items, "path", more);
    let mut fields = header(snap, path);
    fields.extend([
        ("items", SdkValue::List(items)),
        ("hasMore", SdkValue::Bool(!matches!(next, SdkValue::Null))),
        ("nextPagePos", next),
        ("nextAfterPath", next_after),
    ]);
    answer(fields)
}

/// Whether a search is far from the end of its page: under a sixteenth of the
/// rows it may take ([`walk::search`]).
fn nearly_empty(rows: usize, limit: usize) -> bool {
    16 * rows < limit
}

/// One path a glob matched, as a folder listing's entry: `{ path, type,
/// inode }`.
pub fn glob_item(path: &str, entry: &EntryFacts) -> SdkValue {
    SdkValue::map([
        ("path", SdkValue::text(path)),
        ("type", SdkValue::text(kind_name(entry.value.kind))),
        ("inode", SdkValue::Int(entry.serial as i64)),
    ])
}
