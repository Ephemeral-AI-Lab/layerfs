//! The decision between three entries, with the simulator's rules: an entry
//! is its kind plus, for a file or symlink, its content (two directories are
//! the same entry; their children decide). The entries are one serial on each
//! side, or what one name binds on each side (#355 M1).

use std::collections::HashMap;

use layerfs_telemetry::timer::{Active, TimingScope};

use super::text::{deletion_markers, merge3, Hunk};
use crate::compare::bytes::same_content;
use crate::compare::text::{
    as_text, MAXIMUM_MERGE_TEXT_BYTES, MAXIMUM_MERGE_TEXT_LINES, MAXIMUM_TEXT_BYTES,
};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::limits::{MAXIMUM_PATH_BYTES, MAXIMUM_PATH_COMPONENTS};
use crate::filesystem::name::path::PathName;
use crate::filesystem::root::FilesystemRootId;
use crate::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use crate::filesystem::tree::directory::read::lookup;
use crate::filesystem::tree::entries::{EntryFacts, TreeTable};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::merge::rule::lww::{Rule, Rules};
use crate::merge::{Conflict, ConflictKind, LwwDecision};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Paths one side's resolution cache holds before it starts again: a cache,
/// so its bound changes work, never an answer.
const RESOLVED: usize = 1 << 16;

/// The bytes a side too large to read whole is judged text by: git's
/// `FIRST_FEW_BYTES` (#1265).
const TEXT_HEAD_BYTES: u64 = 8000;

/// Base, ours and theirs, in that order.
pub(crate) const BASE: usize = 0;
pub(crate) const OURS: usize = 1;
pub(crate) const THEIRS: usize = 2;

/// The result at one decided path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Pick {
    /// Whatever theirs holds (possibly nothing).
    Keep,
    /// Nothing.
    Absent,
    /// Our entry.
    Take(EntryFacts),
    /// New file bytes, spilled as text `text`, with the kind and metadata of
    /// `like`.
    Write { like: EntryFacts, text: u64 },
}

/// Path resolution in the three trees, with a bounded cache per side.
pub(crate) struct Resolver<'r> {
    pub(super) reader: &'r dyn AuthenticatedObjects,
    pub(crate) roots: [FilesystemRootId; 3],
    pub(crate) trees: [TreeTable; 3],
    cache: [HashMap<String, Option<EntryFacts>>; 3],
}

/// Parent path and last name of an absolute path other than the root.
pub(crate) fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(index) => (&path[..index], &path[index + 1..]),
        None => ("/", path),
    }
}

impl<'r> Resolver<'r> {
    pub(crate) fn new(
        reader: &'r dyn AuthenticatedObjects,
        roots: [FilesystemRootId; 3],
    ) -> ContentResult<Self> {
        let open = |root| TreeTable::open(reader, root);
        Ok(Self {
            reader,
            roots,
            trees: [open(roots[0])?, open(roots[1])?, open(roots[2])?],
            cache: Default::default(),
        })
    }

    /// The entry at `path` in one tree.
    ///
    /// A loop walks the names down, from the nearest folder already asked
    /// for, and caches each one, absent ones too: a climb from a deleted file
    /// asks for all of them. An `%include` of `/.lww` can name a path past any
    /// bound, whose names must cost no stack and no cached path each (#1684):
    /// it is walked from the root and ends at the first name absent.
    pub(crate) fn entry(&mut self, side: usize, path: &str) -> ContentResult<Option<EntryFacts>> {
        if let Some(hit) = self.cache[side].get(path) {
            return Ok(*hit);
        }
        if path == "/" {
            return self.bound(side, None, path);
        }
        // A rooted path's leading separator is not a component, so a path at
        // the component bound has one separator fewer than the count below
        // (#1683).
        let within = path.len() <= MAXIMUM_PATH_BYTES
            && path.matches('/').count().saturating_sub(1) <= MAXIMUM_PATH_COMPONENTS;
        let mut known = if within { split(path).0 } else { "/" };
        while known != "/" && !self.cache[side].contains_key(known) {
            known = split(known).0;
        }
        let mut found = self.entry(side, known)?;
        let walked = known.trim_end_matches('/').len();
        for (end, _) in path.match_indices('/').filter(|(at, _)| *at > walked) {
            if found.is_none() && !within {
                break;
            }
            let folder = &path[..end];
            found = match self.cache[side].get(folder) {
                Some(hit) => *hit,
                None => self.bound(side, found, folder)?,
            };
        }
        self.bound(side, found, path)
    }

    /// What the last name of `path` binds in `dir`, the entry of its parent;
    /// `/` is the root. The answer is cached.
    fn bound(
        &mut self,
        side: usize,
        dir: Option<EntryFacts>,
        path: &str,
    ) -> ContentResult<Option<EntryFacts>> {
        let tree = self.trees[side];
        let serial = if path == "/" {
            Some(tree.root_serial())
        } else {
            match dir {
                Some(dir) if dir.value.kind == InodeKind::Directory => lookup(
                    self.reader,
                    DirectoryRoot(dir.value.content_root),
                    &PathName::new(split(path).1)?,
                )?,
                _ => None,
            }
        };
        let found = match serial {
            Some(serial) => Some(EntryFacts {
                serial,
                value: tree
                    .value(self.reader, serial)?
                    .ok_or(ContentError::InvalidRecord("bound inode record"))?,
            }),
            None => None,
        };
        if self.cache[side].len() >= RESOLVED {
            self.cache[side].clear();
        }
        self.cache[side].insert(path.to_owned(), found);
        Ok(found)
    }

    /// The serial's value in one tree.
    pub(crate) fn value(&self, side: usize, serial: u64) -> ContentResult<Option<InodeValue>> {
        self.trees[side].value(self.reader, serial)
    }
}

/// Everything one decision pass needs besides the resolver.
pub(crate) struct Decider<'a> {
    pub(crate) labels: [&'a str; 2],
    pub(crate) rules: &'a Rules,
    pub(crate) timing: &'a TimingScope<'a, Active>,
    pub(crate) conflicts: Vec<Conflict>,
    pub(crate) lww: Vec<LwwDecision>,
    /// [`crate::merge::MergeOutcome::verdicts`], as written.
    pub(crate) verdicts: Vec<(ObjectId, bool)>,
    /// The largest file whose bytes [`Self::same`] compares when the roots
    /// differ: unbounded before the lane; in the publication lane the text
    /// bound, which the lane's text merge already reads per side.
    pub(crate) compared: u64,
    /// True in the publication lane: a file both sides changed is merged
    /// line by line only within [`MAXIMUM_TEXT_BYTES`] there
    /// ([`Self::merge_texts`]).
    pub(crate) lane: bool,
}

fn is_file(entry: Option<EntryFacts>) -> bool {
    entry.is_some_and(|entry| entry.value.kind == InodeKind::RegularFile)
}

/// Whether the first bytes of a file can begin text: no NUL, and UTF-8 but
/// for a character the cut splits at the end.
fn text_head(head: &[u8]) -> bool {
    !head.contains(&0)
        && std::str::from_utf8(head).map_or_else(|error| error.error_len().is_none(), |_| true)
}

impl<'a> Decider<'a> {
    /// Same entry: both absent, or same kind and, below a directory, same
    /// content. A regular file's content is its bytes, whatever its root
    /// (#352 F-073): two sides that wrote the same bytes did not both change it.
    pub(crate) fn same(
        &self,
        reader: &dyn AuthenticatedObjects,
        x: Option<EntryFacts>,
        y: Option<EntryFacts>,
    ) -> ContentResult<bool> {
        match (x, y) {
            (None, None) => Ok(true),
            (Some(a), Some(b)) if a.value.kind == InodeKind::Directory => {
                Ok(b.value.kind == InodeKind::Directory)
            }
            (Some(a), Some(b)) => same_content(
                reader,
                &a.value,
                &b.value,
                self.compared,
                self.timing.child("merge.compare"),
            ),
            _ => Ok(false),
        }
    }

    /// Text of a regular file within the text bound, else `None`.
    pub(crate) fn text(
        &self,
        reader: &dyn AuthenticatedObjects,
        entry: Option<EntryFacts>,
    ) -> ContentResult<Option<String>> {
        let Some(entry) = entry.filter(|entry| entry.value.kind == InodeKind::RegularFile) else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        match crate::file::read_all_bounded(
            reader,
            entry.value.content_root,
            MAXIMUM_TEXT_BYTES,
            &mut bytes,
            self.timing.child("merge.read"),
        ) {
            Err(ContentError::BoundedCapacityExceeded { .. }) => return Ok(None),
            other => {
                other?;
            }
        }
        // The bytes become the text without a copy (#273): `as_text` checked
        // them whole.
        let text = as_text(&bytes).is_some();
        Ok(text.then(|| String::from_utf8(bytes).ok()).flatten())
    }

    /// The base, ours and theirs texts of a file both sides changed, for the
    /// line merge, or the kind of the first that is not one: `binary` for
    /// bytes that are not text, `too_large` past the bounds (#1265). An
    /// absent base is empty text. A side past the bound is judged text by
    /// its first [`TEXT_HEAD_BYTES`]. Sides are read base, ours, theirs:
    /// the first that is not text decides the kind.
    ///
    /// Before the lane a side may hold [`MAXIMUM_MERGE_TEXT_BYTES`], and one
    /// past [`MAXIMUM_TEXT_BYTES`] at most [`MAXIMUM_MERGE_TEXT_LINES`]
    /// lines. In the publication lane, whose hold
    /// must not grow with a file's size, it may hold [`MAXIMUM_TEXT_BYTES`];
    /// a text side past that but within the merge's byte bound is refused
    /// `BoundedCapacityExceeded { what: "merge.lane.text" }`: nothing is
    /// published, and the next Commit decides it before the lane: it merges
    /// the file, or reports its conflict (`binary`, `too_large`).
    fn merge_texts(
        &self,
        reader: &dyn AuthenticatedObjects,
        sides: [Option<EntryFacts>; 3],
    ) -> ContentResult<Result<[String; 3], ConflictKind>> {
        let limit = if self.lane {
            MAXIMUM_TEXT_BYTES
        } else {
            MAXIMUM_MERGE_TEXT_BYTES
        };
        let mut texts: [String; 3] = Default::default();
        for (text, side) in texts.iter_mut().zip(sides) {
            let Some(entry) = side else {
                continue;
            };
            if entry.value.kind != InodeKind::RegularFile {
                return Ok(Err(ConflictKind::Binary));
            }
            let mut bytes = Vec::new();
            match crate::file::read_all_bounded(
                reader,
                entry.value.content_root,
                limit,
                &mut bytes,
                self.timing.child("merge.read"),
            ) {
                Err(ContentError::BoundedCapacityExceeded { actual, .. }) => {
                    // A side too large to read whole is judged by its head,
                    // as git does: a large binary stays `binary`, and the
                    // lane does not refuse it.
                    let mut head = Vec::new();
                    crate::file::read_range(
                        reader,
                        entry.value.content_root,
                        0..TEXT_HEAD_BYTES,
                        &mut head,
                        self.timing.child("merge.read"),
                    )?;
                    if !text_head(&head) {
                        return Ok(Err(ConflictKind::Binary));
                    }
                    if self.lane && actual <= MAXIMUM_MERGE_TEXT_BYTES {
                        return Err(ContentError::BoundedCapacityExceeded {
                            what: "merge.lane.text",
                            limit,
                            actual,
                        });
                    }
                    return Ok(Err(ConflictKind::TooLarge));
                }
                other => {
                    other?;
                }
            }
            if as_text(&bytes).is_none() {
                return Ok(Err(ConflictKind::Binary));
            }
            if bytes.len() as u64 > MAXIMUM_TEXT_BYTES
                && bytes.iter().filter(|&&byte| byte == b'\n').count() >= MAXIMUM_MERGE_TEXT_LINES
            {
                return Ok(Err(ConflictKind::TooLarge));
            }
            // The bytes become the text without a copy (#273): `as_text`
            // checked them whole.
            *text = match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => return Ok(Err(ConflictKind::Binary)),
            };
        }
        Ok(Ok(texts))
    }

    /// Modification time of one side's entry, as that side holds it, which can
    /// be at another path; a deletion takes the time of the nearest surviving
    /// parent directory.
    fn time(
        &self,
        resolver: &mut Resolver<'_>,
        side: usize,
        path: &str,
        entry: Option<EntryFacts>,
    ) -> ContentResult<(i64, u32)> {
        let mut held = match entry {
            Some(entry) => resolver.value(side, entry.serial)?,
            None => None,
        };
        let mut path = path.to_owned();
        loop {
            if let Some(value) = held {
                let metadata = read_portable(
                    resolver.reader,
                    value.metadata_root,
                    value.kind,
                    &mut AttributeReadWork::default(),
                )?;
                return Ok((metadata.mtime_seconds, metadata.mtime_nanoseconds));
            }
            held = resolver.entry(side, &path)?.map(|entry| entry.value);
            path = split(&path).0.to_owned();
        }
    }

    /// Whether [`Self::decide`] keeps the file or symlink `kept`, which the
    /// side `holder` holds at `path` and the other side deleted: that
    /// decision, with nothing reported and nothing written.
    pub(crate) fn keeps(
        &self,
        resolver: &mut Resolver<'_>,
        path: &str,
        b: Option<EntryFacts>,
        kept: EntryFacts,
        holder: usize,
    ) -> ContentResult<bool> {
        let kept = Some(kept);
        let entries = [
            b,
            kept.filter(|_| holder == OURS),
            kept.filter(|_| holder == THEIRS),
        ];
        let gets = self.gets(resolver, path, entries)?;
        Ok(gets.is_none_or(|(side, _)| side == holder))
    }

    /// The side whose entry [`Self::decide`] gives `path` without a conflict,
    /// with the rule that does when both sides changed it.
    pub(crate) fn gets(
        &self,
        resolver: &mut Resolver<'_>,
        path: &str,
        [b, o, t]: [Option<EntryFacts>; 3],
    ) -> ContentResult<Option<(usize, Option<&'a Rule>)>> {
        let reader = resolver.reader;
        if self.same(reader, o, t)? || self.same(reader, b, o)? {
            return Ok(Some((THEIRS, None)));
        }
        if self.same(reader, b, t)? {
            return Ok(Some((OURS, None)));
        }
        let rules: &'a Rules = self.rules;
        let Some(rule) = rules.matching(path) else {
            return Ok(None);
        };
        let ours = self.time(resolver, OURS, path, o)? >= self.time(resolver, THEIRS, path, t)?;
        Ok(Some((if ours { OURS } else { THEIRS }, Some(rule))))
    }

    /// The pick between the base, ours and theirs entries `[b, o, t]`
    /// reported at `path`: one serial on every side, or the entries one name
    /// binds. `write` spills a merged file's bytes and returns their number.
    pub(crate) fn decide(
        &mut self,
        resolver: &mut Resolver<'_>,
        path: &str,
        [b, o, t]: [Option<EntryFacts>; 3],
        write: &mut dyn FnMut(Vec<u8>) -> ContentResult<u64>,
    ) -> ContentResult<Pick> {
        let reader = resolver.reader;
        if let Some((side, rule)) = self.gets(resolver, path, [b, o, t])? {
            let kept_ours = side == OURS;
            if let Some(rule) = rule {
                self.lww.push(LwwDecision {
                    path: path.to_owned(),
                    kept_ours,
                    deleted: if kept_ours { o.is_none() } else { t.is_none() },
                    rule: rule.pattern.clone(),
                });
            }
            return Ok(match kept_ours {
                true => o.map_or(Pick::Absent, Pick::Take),
                false => Pick::Keep,
            });
        }
        let conflict = |kind, hunks: Vec<Hunk>| Conflict {
            path: path.to_owned(),
            kind,
            hunks,
        };
        if let (true, true, Some(like)) = (is_file(o), is_file(t), o) {
            let [base_text, ot, tt] = match self.merge_texts(reader, [b, o, t])? {
                Ok(texts) => texts,
                Err(kind) => {
                    self.conflicts.push(conflict(kind, Vec::new()));
                    return Ok(Pick::Take(like));
                }
            };
            let Some(merged) = merge3(&base_text, &ot, &tt, self.labels) else {
                self.conflicts
                    .push(conflict(ConflictKind::TooLarge, Vec::new()));
                return Ok(Pick::Take(like));
            };
            // The inputs are freed before the merged bytes are written.
            drop((base_text, ot, tt));
            if !merged.hunks.is_empty() {
                let kind = if b.is_some() {
                    ConflictKind::Content
                } else {
                    ConflictKind::AddAdd
                };
                self.conflicts.push(conflict(kind, merged.hunks));
            }
            return Ok(Pick::Write {
                like,
                text: write(merged.text.into_bytes())?,
            });
        }
        let present = match (o, t) {
            (Some(kept), None) if kept.value.kind != InodeKind::Directory => Some((kept, true)),
            (None, Some(kept)) if kept.value.kind != InodeKind::Directory => Some((kept, false)),
            _ => None,
        };
        if let Some((kept, kept_ours)) = present {
            let kind = if kept_ours {
                ConflictKind::ModifyDelete
            } else {
                ConflictKind::DeleteModify
            };
            let text = self.text(reader, Some(kept))?;
            self.conflicts.push(conflict(kind, Vec::new()));
            let index = self.conflicts.len() - 1;
            return Ok(match text {
                Some(text) => {
                    let marked = deletion_markers(&text, kept_ours, self.labels);
                    let lines = text.split('\n').map(str::to_owned).collect::<Vec<_>>();
                    self.conflicts[index].hunks.push(Hunk {
                        line: 1,
                        ours: if kept_ours { lines.clone() } else { Vec::new() },
                        theirs: if kept_ours { Vec::new() } else { lines },
                    });
                    Pick::Write {
                        like: kept,
                        text: write(marked.into_bytes())?,
                    }
                }
                None if kept_ours => Pick::Take(kept),
                None => Pick::Keep,
            });
        }
        self.conflicts
            .push(conflict(ConflictKind::Type, Vec::new()));
        Ok(o.map_or(Pick::Keep, Pick::Take))
    }
}
