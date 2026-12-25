//! Differences between saved snapshots, for `commit.diff`.
//!
//! Tree differences use Content's bounded directory listings and grouped inode
//! demands; a changed text file's lines use its bounded line difference. A
//! directory whose only change is its children is not listed, as in the
//! simulator. Every answer fits one control record: tree differences resume
//! after `nextPagePos`, and lines that do not fit the remaining budget are left
//! out (`hunksOmitted`); a page narrowed by `path` has a larger budget
//! ([`SCOPED_REPLY_BUDGET`]). A changed regular file with no lines to
//! compare says why (`noText`: `binary`, or `too_large` past the text bound).
use super::super::cache::Together;
use super::super::root::{self, kind_name, Snap};
use super::super::tree::positional::REPLY_BUDGET;
use super::super::tree::visibility::Visibility;
use crate::lookup::{self as args, invalid, Arg};
use crate::store::{CatalogHints, Store, StorePorts};
use layerfs_content::compare::tree::{same_inode, same_metadata};
use layerfs_content::compare::{
    below, line_diff, same_file_bytes, ChangeKind, ChangeWalk, DiffLine, EntryFacts, LineOp, Memo,
    Pair, PathChange, Plan, TreeTable,
};
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{AuthenticatedObjects, ObjectId};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::VecDeque;
use std::sync::Arc;

/// Budget one listed change costs besides its path and lines.
const ITEM_COST: usize = 160;
/// The reply budget of a page narrowed by `path` (`commit diff --path`):
/// one file's lines are charged with every line both sides share, so a
/// 50 KiB lockfile does not fit [`REPLY_BUDGET`] even alone. A host-worker
/// reply frame (1 MiB) still holds this page with every byte escaped
/// six-fold in JSON (`host_worker/read.rs` asserts it).
pub const SCOPED_REPLY_BUDGET: usize = 128 * 1024;

/// Lines as SDK values, or `None` when they do not fit `budget`.
pub(crate) fn hunks(lines: &[DiffLine], budget: &mut usize) -> Option<SdkValue> {
    let cost = lines.iter().map(|line| line.text.len() + 24).sum::<usize>();
    if cost > *budget {
        return None;
    }
    *budget -= cost;
    Some(SdkValue::List(
        lines
            .iter()
            .map(|line| {
                SdkValue::map([
                    (
                        "op",
                        SdkValue::text(match line.op {
                            LineOp::Same => " ",
                            LineOp::Removed => "-",
                            LineOp::Added => "+",
                        }),
                    ),
                    ("text", SdkValue::text(line.text.as_str())),
                ])
            })
            .collect(),
    ))
}

/// Whether two entries hold the same content: the same kind and root, or two
/// regular files whose different roots hold the same bytes. A root depends on
/// how the file was built, so a file edited away and back can keep its bytes
/// under a new root (#352 F-073).
pub fn same_content(
    reader: &dyn AuthenticatedObjects,
    left: &EntryFacts,
    right: &EntryFacts,
) -> Result<bool, SdkRefusal> {
    if left.value.kind != right.value.kind {
        return Ok(false);
    }
    if left.value.content_root == right.value.content_root {
        return Ok(true);
    }
    if left.value.kind != InodeKind::RegularFile {
        return Ok(false);
    }
    crate::telemetry::timed("sdk.compare", |timing| {
        same_file_bytes(
            reader,
            left.value.content_root,
            right.value.content_root,
            timing.child("content.compare"),
        )
    })
    .map_err(args::content)
}

fn facts(entry: Option<EntryFacts>) -> SdkValue {
    entry.map_or(SdkValue::Null, |entry| {
        SdkValue::map([
            ("type", SdkValue::text(kind_name(entry.value.kind))),
            ("inode", SdkValue::Int(entry.serial as i64)),
        ])
    })
}

/// One listed change, or `None` for a directory whose children changed.
/// A pair with the same kind, content and mode (a folder's content is not
/// compared: its children are listed on their own) is listed by what else
/// differs:
/// - `Mtime` when only its modification time differs (the same inode): a
///   Branch merge stamps the files it changes with its own time, so two
///   merges of the same sides differ there alone;
/// - `Identity` when its inode differs, with or without its time: a tool
///   that writes a file elsewhere and renames it over the old one (git, an
///   editor, `cp` then `mv`) replaces the inode, not the bytes (#1233); a
///   name hard-linked to another inode with the same bytes and mode too.
pub(crate) fn change(
    reader: &dyn AuthenticatedObjects,
    change: &PathChange,
    budget: &mut usize,
    with_hunks: bool,
) -> Result<Option<SdkValue>, SdkRefusal> {
    let mut kind = match change.kind {
        ChangeKind::Added => "Added",
        ChangeKind::Removed => "Removed",
        ChangeKind::Modified => "Modified",
    };
    let shown = change.right.or(change.left).map(|entry| entry.value.kind);
    let (mut content, mut identity, mut metadata, mut lines) =
        (false, false, false, SdkValue::Null);
    let mut fields = Vec::new();
    let mut work = AttributeReadWork::default();
    let mut omitted = false;
    // why a changed regular file has no lines: binary, or past the text bound
    let mut no_text = None;
    if let (Some(l), Some(r)) = (change.left, change.right) {
        let directories = l.value.kind == InodeKind::Directory && l.value.kind == r.value.kind;
        identity = l.serial != r.serial;
        // Which portable field differs, mode or mtime, not only that one
        // does (layerfs-project#280); equal fields cost no read.
        if l.value.metadata_root != r.value.metadata_root {
            let before = read_portable(reader, l.value.metadata_root, l.value.kind, &mut work)
                .map_err(args::content)?;
            let after = read_portable(reader, r.value.metadata_root, r.value.kind, &mut work)
                .map_err(args::content)?;
            if before.mode != after.mode {
                fields.push(SdkValue::text("mode"));
            }
            if (before.mtime_seconds, before.mtime_nanoseconds)
                != (after.mtime_seconds, after.mtime_nanoseconds)
            {
                fields.push(mtime_field());
            }
        }
        metadata = !fields.is_empty();
        if directories && !identity && !metadata {
            return Ok(None);
        }
        content = !directories && !same_content(reader, &l, &r)?;
        let same = !content
            && l.value.kind == r.value.kind
            && fields.iter().all(|field| *field == mtime_field());
        if same && identity {
            kind = "Identity";
        } else if same && metadata {
            kind = "Mtime";
        }
        if with_hunks
            && content
            && l.value.kind == InodeKind::RegularFile
            && r.value.kind == l.value.kind
        {
            let sides = (
                root::text_or_why(reader, Some(l))?,
                root::text_or_why(reader, Some(r))?,
            );
            match sides {
                (Some(Ok(a)), Some(Ok(b))) => match hunks(&line_diff(&a, &b), budget) {
                    Some(value) => lines = value,
                    None => omitted = true,
                },
                (a, b) => no_text = why(a).max(why(b)),
            }
        }
    } else if with_hunks {
        // an added or removed text file: every line `+`, or every line `-`
        let side = change.right.or(change.left);
        let text = root::text_or_why(reader, side)?;
        no_text = why(text.clone());
        if let Some(Ok(text)) = text {
            let op = match change.right {
                Some(_) => LineOp::Added,
                None => LineOp::Removed,
            };
            let all: Vec<DiffLine> = (layerfs_content::compare::lines(&text).into_iter())
                .map(|line| DiffLine {
                    op,
                    text: line.to_owned(),
                })
                .collect();
            match hunks(&all, budget) {
                Some(value) => lines = value,
                None => omitted = true,
            }
        }
    }
    let mut row = vec![
        ("path", SdkValue::text(change.path.as_str())),
        ("kind", SdkValue::text(kind)),
        ("type", SdkValue::opt_text(shown.map(kind_name))),
        ("before", facts(change.left)),
        ("after", facts(change.right)),
        ("content", SdkValue::Bool(content)),
        ("identity", SdkValue::Bool(identity)),
        ("metadata", SdkValue::Bool(metadata)),
        ("metadataFields", SdkValue::List(fields)),
        ("hunks", lines),
        ("hunksOmitted", SdkValue::Bool(omitted)),
    ];
    if let Some(reason) = no_text {
        row.push(("noText", SdkValue::text(reason.as_str())));
    }
    Ok(Some(SdkValue::Map(
        row.into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )))
}

/// The `metadataFields` name of the modification time.
fn mtime_field() -> SdkValue {
    SdkValue::text("mtime")
}

/// Why one side has no text, when it is a regular file without any.
fn why(side: Option<Result<String, root::NoText>>) -> Option<root::NoText> {
    side.and_then(Result::err)
}

/// Where a page starts and what it lists: the caller's cursor (the last path
/// an earlier page listed), and whether line hunks are wanted.
pub struct Request {
    pub limit: usize,
    pub cursor: Option<String>,
    pub hunks: bool,
    /// Only this path and what is under it, when given.
    pub scope: Option<String>,
}

/// Where `path` is from `scope`: in it, on the way to it, or elsewhere.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Within {
    In,
    Above,
    Out,
}

/// Where `path` lies from `scope` (everything is in no scope).
pub(crate) fn within(path: &str, scope: Option<&str>) -> Within {
    let Some(scope) = scope.filter(|scope| *scope != "/") else {
        return Within::In;
    };
    if below(scope, path).is_some() {
        Within::In
    } else if below(path, scope).is_some() {
        Within::Above
    } else {
        Within::Out
    }
}

/// Component order of the walk: each directory before its children, names in
/// byte order.
fn order(a: &str, b: &str) -> std::cmp::Ordering {
    a.split('/').cmp(b.split('/'))
}

/// The listed changes from `left` to `right` after the cursor, within the
/// reply budget, and the next page's cursor (`Null` when complete). Content's change walk reads
/// what changed; without recorded bindings it is the full walk of both trees.
pub(crate) fn changes(
    store: &Arc<Store>,
    reader: &StorePorts,
    left: &Snap,
    right: &Snap,
    request: Arg<Request>,
) -> Result<(Vec<SdkValue>, SdkValue), SdkRefusal> {
    let request = request?;
    if left.root == right.root {
        return Ok((Vec::new(), SdkValue::Null));
    }
    let hints = CatalogHints::new(store.history());
    // One memo for the page: lookups share the B-trees' upper pages. The
    // page reads ahead of what it lists; an object that fails refuses it only
    // where the page comes to it.
    let together = Together::new(reader);
    let memo = Memo::new(&together);
    let key = (left.root, right.root);
    let plan = match super::plans::find(key) {
        Some(kept) => kept,
        None => {
            let made = Plan::make(&memo, &hints, &left.tree, &right.tree);
            if let Some(error) = hints.failure.take() {
                return Err(args::history(error));
            }
            let plan = made.map_err(args::content)?.map(Arc::new);
            super::plans::keep(key, plan.clone());
            plan
        }
    };
    let walks = Walks {
        reader: &memo,
        trees: [&left.tree, &right.tree],
        plan: plan.as_deref(),
        request: &request,
    };
    let walk = walks.start(true)?;
    // §4.3: a hidden entry is absent on its own side, so a removed path is an
    // `Added`/`Removed` change, never a spurious `Modified`.
    let left_seen = Visibility::for_snap(store, left)?;
    let right_seen = Visibility::for_snap(store, right)?;
    emit(Rows {
        together: &together,
        walks,
        walk,
        seen: [&left_seen, &right_seen],
        enter: None,
        gathered: VecDeque::new(),
        read: 0,
        passed: 0,
        ended: false,
    })
}

/// How a page starts to walk the two trees.
struct Walks<'a> {
    reader: &'a Memo<'a>,
    trees: [&'a TreeTable; 2],
    plan: Option<&'a Plan>,
    request: &'a Request,
}

impl<'a> Walks<'a> {
    /// The walk from the page's cursor; with `ahead`, one that reads the
    /// pages of its next windows together.
    fn start(&self, ahead: bool) -> Result<ChangeWalk<'a>, SdkRefusal> {
        let (reader, [left, right], request) = (self.reader, self.trees, self.request);
        let first = match &request.cursor {
            Some(cursor) => component(cursor, "/")?,
            None => None,
        };
        let Some(plan) = self.plan else {
            return ChangeWalk::full(reader, left, right, first.as_ref()).map_err(args::content);
        };
        let walk =
            ChangeWalk::planned_page(reader, left, right, plan, first.as_ref(), request.limit)
                .map_err(args::content)?;
        Ok(match ahead {
            true => walk.reading_ahead(request.cursor.as_deref(), request.scope.as_deref()),
            false => walk,
        })
    }
}

/// The component of `cursor` right below directory `path`, when `cursor`
/// lies below it.
fn component(cursor: &str, path: &str) -> Result<Option<PathName>, SdkRefusal> {
    match below(path, cursor).and_then(|rest| rest.split('/').next()) {
        Some(name) if !name.is_empty() => PathName::new(name)
            .map(Some)
            .map_err(|_| invalid("cursor must be a path or null")),
        _ => Ok(None),
    }
}

/// Rows a page gathers before it reads their contents together.
const ROWS_AHEAD: usize = 64;
/// Most stored bytes of contents a page reads together; one row's may be
/// more. A demand's packs, their decoded groups and its answer are in memory
/// at once, and each of a worker's threads keeps the peak it reached: with
/// this bound, and no caches kept between demands, a worker's stays near the
/// one it had when each object was read alone.
const CONTENT_BYTES: usize = 128 * 1024;

/// A pair that may be listed: its path, its visible entry on each side, and
/// the bytes of the contents its row reads (none known: 0).
struct Row {
    path: String,
    before: Option<EntryFacts>,
    after: Option<EntryFacts>,
    contents: Vec<ObjectId>,
    bytes: usize,
}

/// The rows of a page before they are decided: the walk goes ahead of the
/// page by at most [`ROWS_AHEAD`] rows, so their contents are read together,
/// [`CONTENT_BYTES`] at a time. Once an object read ahead fails, the page
/// goes on from its last decided row with one row after another, each read
/// when the page comes to it: that refuses, or not, where it is needed.
struct Rows<'a> {
    together: &'a Together<'a>,
    walks: Walks<'a>,
    walk: ChangeWalk<'a>,
    seen: [&'a Visibility; 2],
    /// The last pair handed on, which the walk enters when it goes on.
    enter: Option<Pair>,
    gathered: VecDeque<Row>,
    /// Gathered rows whose contents were read.
    read: usize,
    /// Rows handed to the page.
    passed: usize,
    ended: bool,
}

impl Rows<'_> {
    /// The next row, of at most `left` more that the page can hold.
    fn next(&mut self, left: usize) -> Result<Option<Row>, SdkRefusal> {
        if self.gathered.is_empty() && !self.together.failed() {
            let together = self.together;
            if together.ahead(|| self.gather(left.min(ROWS_AHEAD))).is_ok() {
                self.measure();
            } else {
                // Not the page's failure yet: back to where the page is.
                self.gathered.clear();
                (self.enter, self.ended) = (None, false);
                self.walk = self.walks.start(false)?;
                for _ in 0..self.passed {
                    self.walk_on()?;
                }
            }
        }
        if self.gathered.is_empty() {
            self.gather(1)?;
        }
        if self.read == 0 && !self.together.failed() {
            self.read_contents();
        }
        self.read = self.read.saturating_sub(1);
        self.passed += 1;
        Ok(self.gathered.pop_front())
    }

    fn gather(&mut self, rows: usize) -> Result<(), SdkRefusal> {
        while !self.ended && self.gathered.len() < rows {
            match self.walk_on()? {
                Some(row) => self.gathered.push_back(row),
                None => self.ended = true,
            }
        }
        Ok(())
    }

    /// The stored bytes of the contents of each gathered row.
    fn measure(&mut self) {
        let contents = self.gathered.iter().flat_map(|row| row.contents.clone());
        let ids: Vec<ObjectId> = contents.collect();
        if ids.is_empty() {
            return;
        }
        // One of them is lost: each row's contents are read alone.
        let lengths = self.walks.reader.canonical_lengths(&ids).ok().flatten();
        let lengths = lengths.unwrap_or_else(|| vec![CONTENT_BYTES; ids.len()]);
        let mut lengths = lengths.into_iter();
        for row in &mut self.gathered {
            row.bytes = lengths.by_ref().take(row.contents.len()).sum();
        }
    }

    /// Reads the contents of the next rows into the page's memo: those that
    /// fit [`CONTENT_BYTES`], one row at least.
    fn read_contents(&mut self) {
        let (mut ids, mut bytes) = (Vec::new(), 0usize);
        for row in &self.gathered {
            bytes = bytes.saturating_add(row.bytes);
            if self.read > 0 && bytes > CONTENT_BYTES {
                break;
            }
            self.read += 1;
            ids.extend_from_slice(&row.contents);
        }
        if ids.len() > 1 {
            // Not the page's failure yet: the row that needs it meets it.
            let _ = self.walks.reader.hold(&ids);
        }
    }

    /// Walks to the next pair that may be listed. A cursor resumes the walk:
    /// pairs at or before it are passed over and only the directories on its
    /// path are entered, so a later page does not walk what earlier pages
    /// listed.
    fn walk_on(&mut self) -> Result<Option<Row>, SdkRefusal> {
        let (request, walk) = (self.walks.request, &mut self.walk);
        let mut work = AttributeReadWork::default();
        if let Some(pair) = self.enter.take() {
            walk.enter(&pair).map_err(args::content)?;
        }
        while let Some(pair) = walk.next_pair().map_err(args::content)? {
            let (path, raw_before, raw_after) = &pair;
            let before = (*raw_before).filter(|_| self.seen[0].hidden(path).is_none());
            let after = (*raw_after).filter(|_| self.seen[1].hidden(path).is_none());
            // Outside the scope: neither listed nor entered; on the way to it:
            // entered only.
            match within(path, request.scope.as_deref()) {
                Within::Out => continue,
                Within::Above => {
                    walk.enter(&pair).map_err(args::content)?;
                    continue;
                }
                Within::In => {}
            }
            // Both hidden: the path is absent on both sides, not a change.
            if before.is_none() && after.is_none() {
                walk.enter(&pair).map_err(args::content)?;
                continue;
            }
            if let Some(cursor) = &request.cursor {
                if order(path, cursor) != std::cmp::Ordering::Greater {
                    if below(path, cursor).is_some() {
                        let from = component(cursor, path)?;
                        walk.enter_from(&pair, from.as_ref())
                            .map_err(args::content)?;
                    }
                    continue;
                }
            }
            let children_only = match (before, after) {
                (Some(x), Some(y))
                    if x.serial == y.serial
                        && x.value.kind == InodeKind::Directory
                        && y.value.kind == InodeKind::Directory =>
                {
                    same_metadata(
                        self.walks.reader,
                        x.value.kind,
                        x.value.metadata_root,
                        y.value.metadata_root,
                        &mut work,
                    )
                    .map_err(args::content)?
                }
                _ => false,
            };
            if children_only {
                walk.enter(&pair).map_err(args::content)?;
                continue;
            }
            let row = Row {
                contents: contents(before, after, request.hunks),
                path: path.clone(),
                before,
                after,
                bytes: 0,
            };
            self.enter = Some(pair);
            return Ok(Some(row));
        }
        Ok(None)
    }
}

/// The contents a row reads: of two files whose roots differ both, and with
/// lines the one file of a side alone.
fn contents(
    before: Option<EntryFacts>,
    after: Option<EntryFacts>,
    with_hunks: bool,
) -> Vec<ObjectId> {
    let file = |entry: Option<EntryFacts>| {
        entry
            .filter(|entry| entry.value.kind == InodeKind::RegularFile)
            .map(|entry| entry.value.content_root)
    };
    match (before, after) {
        (Some(_), Some(_)) => match (file(before), file(after)) {
            (Some(a), Some(b)) if a != b => vec![a, b],
            _ => Vec::new(),
        },
        _ if with_hunks => file(before.or(after)).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Lists the differing pairs after the cursor, at most `limit` and
/// within budget.
fn emit(mut rows: Rows<'_>) -> Result<(Vec<SdkValue>, SdkValue), SdkRefusal> {
    let (reader, request) = (rows.walks.reader, rows.walks.request);
    let limit = request.limit;
    let budget = match request.scope {
        Some(_) => SCOPED_REPLY_BUDGET,
        None => REPLY_BUDGET,
    };
    let (mut items, mut budget, mut more) = (Vec::new(), budget, false);
    let mut work = AttributeReadWork::default();
    let mut last = None;
    // One row past the limit says whether there are more.
    while let Some(row) = rows.next(limit - items.len() + 1)? {
        let (before, after) = (row.before, row.after);
        let pair_differs = match (before, after) {
            (Some(x), Some(y)) if x.serial == y.serial => {
                // Bytes are compared only when the roots differ and nothing else did.
                let same = same_inode(reader, &x.value, &y.value, &mut work)
                    .map_err(args::content)?
                    || (same_metadata(
                        reader,
                        x.value.kind,
                        x.value.metadata_root,
                        y.value.metadata_root,
                        &mut work,
                    )
                    .map_err(args::content)?
                        && same_content(reader, &x, &y)?);
                !same
            }
            _ => before != after,
        };
        if !pair_differs {
            continue;
        }
        let cost = row.path.len() + ITEM_COST;
        if items.len() == limit || cost > budget {
            more = true;
            break;
        }
        budget -= cost;
        let kind = match (before, after) {
            (None, _) => ChangeKind::Added,
            (_, None) => ChangeKind::Removed,
            _ => ChangeKind::Modified,
        };
        let listed = PathChange {
            path: row.path,
            kind,
            left: before,
            right: after,
        };
        if let Some(item) = change(reader, &listed, &mut budget, request.hunks)? {
            items.push(item);
            last = Some(listed.path);
        }
    }
    let next = match (more, last) {
        (true, Some(path)) => SdkValue::Text(path),
        (true, None) => request
            .cursor
            .clone()
            .map_or(SdkValue::Null, SdkValue::Text),
        (false, _) => SdkValue::Null,
    };
    Ok((items, next))
}
