//! Merge by serial (#355 M1).
//!
//! Only the `from` side's changes are walked: the page-skipping difference
//! of the base and `from` inode tables. Each changed serial's value on the
//! `into` side is read by serial. Unchanged there, the serial takes `from`'s
//! value; equal to `from`'s, nothing changes; otherwise both sides changed it
//! and it is decided: a file or symlink by the existing rules on the three
//! values, a directory by name. A directory's changed names (its *name
//! points*) bind what `from` bound unless `into` rebound the same name, which
//! is decided by the entries the name binds; a file `from` deleted and `into`
//! changed is decided like a deletion at its path. So a move follows its
//! serial: an edit inside a directory one side moved lands at the new path.
//!
//! The work follows `from`'s changes, never the tree; paths are named only
//! where a rule needs one (a decision's path, a deleted directory that keeps
//! a changed descendant, a revived parent, a moved directory's checks). Two
//! passes run over the changes: the first decides and writes its decisions
//! and corrections as records, the second writes the plan's directory rows
//! with them applied. [`super::places`] holds the structural corrections and
//! [`super::names`] the name points.

use layerfs_telemetry::timer::{Active, TimingScope};

use super::names::{Listing, Mode, PathSlot};
use crate::compare::tree::{inode_changes, same_value, EntryFacts};
use crate::compare::{BindingHints, DifferenceWork, NamingWork};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::FilesystemObjects;
use crate::merge::decide::entries::{Decider, Pick, Resolver, BASE, OURS, THEIRS};
use crate::merge::plan::build::{Plan, Writer};
use crate::merge::plan::codec::{put_entry, Cursor};
use crate::merge::plan::spill::{
    single, Run, RunReader, RunWriter, Spill, DROP, REVIVE, REVIVE_ALL, SURVIVE,
};
use crate::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use crate::object::{AuthenticatedObjects, FinalizedConsumer, FinalizedObject, ObjectId};

/// Changed serials whose other values are read together.
const WINDOW: usize = 256;
/// Files a bounded merge takes whose inline mode or time alone the walked
/// side changed, for each other change its bound allows.
pub(crate) const TIMES_PER_BOUND: usize = 8;

/// One changed serial: its base, `from` and `into` values.
#[derive(Clone, Copy)]
pub(super) struct Change {
    pub(super) serial: u64,
    pub(super) b: Option<InodeValue>,
    pub(super) f: Option<InodeValue>,
    pub(super) i: Option<InodeValue>,
}

/// Both absent, or equal apart from the derived reference count.
pub(super) fn same(x: Option<InodeValue>, y: Option<InodeValue>) -> bool {
    match (x, y) {
        (None, None) => true,
        (Some(a), Some(b)) => same_value(&a, &b),
        _ => false,
    }
}

pub(super) fn is_directory(value: Option<InodeValue>) -> bool {
    value.is_some_and(|value| value.kind == InodeKind::Directory)
}

/// The listing of a directory value; `None` for anything else.
pub(super) fn listing(value: Option<InodeValue>) -> Option<ObjectId> {
    value
        .filter(|value| value.kind == InodeKind::Directory)
        .map(|value| value.content_root)
}

/// A new directory's value: the update builds its page from its bindings.
pub(crate) fn built(value: InodeValue) -> ContentResult<InodeValue> {
    Ok(InodeValue {
        content_root: ObjectId::from_bytes(&[0; 32])?,
        namespace_ref_count: 1,
        ..value
    })
}

/// True when nothing about the metadata and kinds of an inode's three values
/// needs its path: all are of one kind, with inline metadata and no mode
/// changed two ways.
fn nameless([b, f, i]: [InodeValue; 3]) -> bool {
    let [InodeMetadata::Inline(pb), InodeMetadata::Inline(pf), InodeMetadata::Inline(pi)] =
        [b, f, i].map(|side| side.metadata_root)
    else {
        return false;
    };
    let modes_differ = pf.mode != pb.mode && pi.mode != pb.mode && pf.mode != pi.mode;
    !modes_differ && f.kind == b.kind && i.kind == b.kind
}

/// One merge's state.
pub(crate) struct Ctx<'a, 'r> {
    pub(crate) reader: &'a dyn AuthenticatedObjects,
    pub(crate) resolver: Resolver<'a>,
    pub(crate) from: usize,
    pub(crate) into: usize,
    pub(crate) spill: &'a Spill<'r>,
    pub(crate) decider: Decider<'a>,
    pub(crate) hints: Option<&'a dyn BindingHints>,
    pub(crate) naming: NamingWork,
    /// True while every path was named from recorded bindings.
    pub(crate) hinted: bool,
    pub(crate) work: DifferenceWork,
    pub(crate) plan: Plan<'a, 'r>,
    pub(crate) writer: Writer<'a>,
    pub(crate) objects: &'a mut FilesystemObjects<'a>,
    pub(crate) paths: std::collections::HashMap<(usize, u64), String>,
    /// Changed serials decided, and the caller's bound on them.
    pub(crate) decided: usize,
    /// Of them, the files whose inline metadata alone the walked side changed.
    pub(crate) times: usize,
    pub(crate) bound: Option<usize>,
    /// Set when a walk of theirs meets a case only a walk of ours decides
    /// as today: the merge walks ours instead.
    pub(crate) rerun: bool,
}

/// What a decision gives one name or serial: nothing, an entry, or a file
/// written now with the entry whose serial it is like.
pub(super) type Decided = Option<Result<EntryFacts, (EntryFacts, InodeValue)>>;

/// Emits constructed file objects through the operation's own boundary.
struct Emit<'x, 'y>(&'x mut FilesystemObjects<'y>);

impl FinalizedConsumer for Emit<'_, '_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.emit(object).map(|_| ())
    }
}

impl Ctx<'_, '_> {
    /// The value `side` holds at `serial`.
    pub(super) fn value(&self, side: usize, serial: u64) -> ContentResult<Option<InodeValue>> {
        self.resolver.value(side, serial)
    }

    /// Values of many serials on one side, in the order asked.
    pub(super) fn values(
        &self,
        side: usize,
        serials: &[u64],
    ) -> ContentResult<Vec<Option<InodeValue>>> {
        self.resolver.trees[side].values(self.reader, serials)
    }

    /// The decider's entries, base then ours then theirs, from entries given
    /// by side: `[base, from, into]`.
    pub(super) fn by_side(&self, [b, f, i]: [Option<EntryFacts>; 3]) -> [Option<EntryFacts>; 3] {
        if self.from == OURS {
            [b, f, i]
        } else {
            [b, i, f]
        }
    }

    /// Decides between three entries given as `[base, from, into]`; returns
    /// the result entry. A written file is constructed now and carries the
    /// written kind's serial `like` unless `serial` names the carrier.
    pub(super) fn decide(
        &mut self,
        path: &str,
        entries: [Option<EntryFacts>; 3],
    ) -> ContentResult<Decided> {
        self.decide_writing(path, entries, true)?
            .ok_or(ContentError::InvalidRecord("merge written file"))
    }

    /// [`Self::decide`]; without `write`, a decision that writes a file
    /// constructs nothing and answers `None`.
    pub(super) fn decide_writing(
        &mut self,
        path: &str,
        entries: [Option<EntryFacts>; 3],
        write: bool,
    ) -> ContentResult<Option<Decided>> {
        let ordered = self.by_side(entries);
        let mut written = None;
        let pick = self
            .decider
            .decide(&mut self.resolver, path, ordered, &mut |bytes| {
                written = Some(bytes);
                Ok(0)
            })?;
        Ok(Some(match pick {
            Pick::Keep => ordered[THEIRS].map(Ok),
            Pick::Absent => None,
            Pick::Take(entry) => Some(Ok(entry)),
            Pick::Write { .. } if !write => return Ok(None),
            Pick::Write { like, .. } => {
                let bytes = written.ok_or(ContentError::InvalidRecord("merge written bytes"))?;
                let file = crate::file::construct_bytes(
                    self.writer.policy,
                    self.writer.capacities,
                    &bytes,
                    &mut Emit(self.objects),
                    self.writer.timing.child("merge.write"),
                )?;
                // A conflicted file's verdict, from the bytes written (#272).
                let last = self.decider.conflicts.last();
                if last.is_some_and(|conflict| conflict.path == path) {
                    let marked = crate::merge::text_has_markers(&bytes);
                    self.decider.verdicts.push((file.root, marked));
                }
                Some(Err((
                    like,
                    InodeValue {
                        kind: InodeKind::RegularFile,
                        content_root: file.root,
                        ..like.value
                    },
                )))
            }
        }))
    }

    /// The side that names a changed serial's path: ours when ours holds it,
    /// else theirs. Decisions, `.lww` rules and conflicts then see one path
    /// whichever side the merge walks. The bounded lane names on the side it
    /// walks, as before: its ours is a Workspace's tree, which recorded
    /// bindings do not name, and its hold must not grow with that tree.
    pub(super) fn namer(&self, c: Change) -> usize {
        if self.bound.is_some() {
            return self.from;
        }
        let ours = if self.from == OURS { c.f } else { c.i };
        if ours.is_some() {
            OURS
        } else {
            THEIRS
        }
    }

    /// Counts one decided serial against the caller's bound. A file whose
    /// inline mode or time alone the walked side changed costs no lookup and
    /// no payload, and another Workspace's merge can write such times to all
    /// the files of one large change (#1409): those are held to
    /// [`TIMES_PER_BOUND`] times the bound.
    fn count(&mut self, c: Change) -> ContentResult<()> {
        self.decided += 1;
        if let (Some(b), Some(f), Some(i)) = (c.b, c.f, c.i) {
            let content = f.content_root == b.content_root;
            if content && f.kind != InodeKind::Directory && nameless([b, f, i]) {
                self.times += 1;
            }
        }
        let (times, others) = (self.times, self.decided - self.times);
        let refused = |limit: usize| {
            let most = limit.saturating_mul(TIMES_PER_BOUND);
            let over = |count, limit| (count > limit).then_some((count, limit));
            over(others, limit).or(over(times, most))
        };
        match self.bound.and_then(refused) {
            Some((actual, limit)) => Err(ContentError::BoundedCapacityExceeded {
                what: "merge.bound",
                limit: limit as u64,
                actual: actual as u64,
            }),
            None => Ok(()),
        }
    }

    /// Both passes, then the plan is complete; false when the merge must
    /// walk ours instead ([`Self::rerun`]), before any of the plan.
    pub(crate) fn run(&mut self, timing: &TimingScope<'_, Active>) -> ContentResult<bool> {
        let deferred = timing
            .child("merge.decide")
            .run(|_| self.changes(Mode::Decide))?;
        if self.rerun {
            return Ok(false);
        }
        let deferred = deferred.ok_or(ContentError::InvalidRecord("merge deferred run"))?;
        timing.child("merge.places").run(|_| {
            self.moved()?;
            self.deferred(deferred)?;
            self.survivors()
        })?;
        if self.rerun {
            return Ok(false);
        }
        timing.child("merge.plan").run(|_| {
            self.changes(Mode::Emit)?;
            self.rest()
        })?;
        Ok(true)
    }

    /// True when this walk of theirs may stop for a walk of ours: the
    /// bounded lane walks theirs to the end.
    pub(super) fn rerunnable(&self) -> bool {
        self.into == OURS && self.bound.is_none()
    }

    /// One pass over `from`'s changed serials. Deciding, it returns the
    /// serials `into` lacks for [`Self::deferred`]; it stops at the first
    /// case only a walk of ours decides ([`Self::rerun`]) and returns none.
    fn changes(&mut self, mode: Mode) -> ContentResult<Option<Run>> {
        let reader = self.reader;
        let (base, side) = (self.resolver.trees[BASE], self.resolver.trees[self.from]);
        let mut window: Vec<(u64, Option<InodeValue>, Option<InodeValue>)> = Vec::new();
        let mut deferred = RunWriter::new(self.spill);
        let mut work = DifferenceWork::default();
        let mut failed = None;
        let mut stopped = false;
        let walked = inode_changes(reader, &base, &side, &mut work, |serial, b, f| {
            window.push((serial, b.copied(), f.copied()));
            if window.len() == WINDOW {
                let done = self.window(std::mem::take(&mut window), mode, &mut deferred);
                // A walk stopped for a walk of ours ran nothing after its
                // trigger: the rerun wins.
                if self.rerun {
                    stopped = true;
                    return Err(ContentError::InvalidRecord("merge rerun"));
                }
                if let Err(error) = done {
                    failed = Some(error);
                    return Err(ContentError::InvalidRecord("merge window"));
                }
            }
            Ok(())
        })
        .map_err(|error| failed.take().unwrap_or(error));
        if !stopped {
            walked?;
            let done = self.window(window, mode, &mut deferred);
            if !self.rerun {
                done?;
            }
        }
        if mode == Mode::Decide {
            self.work.add(work);
            if self.rerun {
                return Ok(None);
            }
            Ok(Some(deferred.finish(self.spill)?))
        } else {
            Ok(None)
        }
    }

    fn window(
        &mut self,
        window: Vec<(u64, Option<InodeValue>, Option<InodeValue>)>,
        mode: Mode,
        deferred: &mut RunWriter,
    ) -> ContentResult<()> {
        if window.is_empty() {
            return Ok(());
        }
        let serials: Vec<u64> = window.iter().map(|(serial, _, _)| *serial).collect();
        let into = self.values(self.into, &serials)?;
        self.locate_listings(&window, &into)?;
        for ((serial, b, f), i) in window.into_iter().zip(into) {
            if self.rerun {
                break;
            }
            let change = Change { serial, b, f, i };
            if same(i, f) {
                continue;
            }
            match mode {
                Mode::Decide => self.decide_change(change, deferred)?,
                Mode::Emit => self.emit_change(change)?,
                Mode::Count => unreachable!("a count is per directory"),
            }
        }
        Ok(())
    }

    /// Locates, in one demand, the listing roots the window's changed
    /// directories read in [`Self::names`]: base and `from` where they
    /// differ, and `into` for the lookups of the changed names. Each
    /// directory's reads then send no locate of their own (#355). At most
    /// 3 x [`WINDOW`] ids, dropped with the window; the reader keeps only
    /// what its existing bounded caches keep. Fewer than two ids are left
    /// to the reads, which locate them as they always did.
    fn locate_listings(
        &self,
        window: &[(u64, Option<InodeValue>, Option<InodeValue>)],
        into: &[Option<InodeValue>],
    ) -> ContentResult<()> {
        let mut ids = Vec::new();
        for (&(_, b, f), &i) in window.iter().zip(into) {
            if !is_directory(f) || same(i, f) || listing(b) == listing(f) {
                continue;
            }
            ids.extend([listing(b), listing(f), listing(i)].into_iter().flatten());
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.len() < 2 {
            return Ok(());
        }
        self.reader.prelocate(&ids)
    }

    /// Deciding pass, one changed serial.
    fn decide_change(&mut self, c: Change, deferred: &mut RunWriter) -> ContentResult<()> {
        self.count(c)?;
        let one_sided = same(c.i, c.b);
        let deleted_and_changed = match (c.b, c.f, c.i) {
            (Some(_), Some(_), None) => true,
            (Some(_), None, Some(_)) => !one_sided,
            _ => false,
        };
        if deleted_and_changed && self.rerunnable() {
            // One side deleted what the other changed: walking ours
            // decides what survives of it, and where.
            self.rerun = true;
            return Ok(());
        }
        match (c.b, c.f, c.i) {
            (_, Some(f), _) if f.kind == InodeKind::Directory => {
                if let (Some(b), None) = (c.b, c.i) {
                    if let Some((path, there)) = self.replacement(c.serial, b, f)? {
                        let facts = |value| EntryFacts {
                            serial: c.serial,
                            value,
                        };
                        if self.absorb_replaced(&path, facts(b), facts(f), there)? {
                            return Ok(());
                        }
                    }
                }
                let mut listing = self.listing_of(c, PathSlot::Name(self.namer(c), c.serial));
                self.names(&mut listing, Mode::Decide)?;
                if self.rerun {
                    return Ok(());
                }
                if c.i.is_none() && c.b.is_some() {
                    self.defer(deferred, c)?;
                }
            }
            (_, Some(f), Some(i)) if !one_sided => {
                if let Some(value) = self.unnamed(c)? {
                    if !same_value(&value, &i) {
                        self.plan.value(c.serial, value)?;
                    }
                    return Ok(());
                }
                let path = self.path(self.namer(c), c.serial)?;
                let entry = |value| {
                    Some(EntryFacts {
                        serial: c.serial,
                        value,
                    })
                };
                let result = self.decide(&path, [c.b.and_then(entry), entry(f), entry(i)])?;
                if let Some(value) = self.result_value(c, result, Some(&path))? {
                    if !same_value(&value, &i) {
                        self.plan.value(c.serial, value)?;
                    }
                }
            }
            (Some(_), Some(_), None) => self.defer(deferred, c)?,
            (Some(b), None, Some(i)) if !one_sided => self.deleted_and_changed(c.serial, b, i)?,
            _ => {}
        }
        Ok(())
    }

    fn defer(&self, deferred: &mut RunWriter, c: Change) -> ContentResult<()> {
        let (Some(b), Some(f)) = (c.b, c.f) else {
            return Err(ContentError::InvalidRecord("merge deferred change"));
        };
        let mut bytes = Vec::new();
        put_entry(
            &mut bytes,
            &EntryFacts {
                serial: c.serial,
                value: b,
            },
        );
        put_entry(
            &mut bytes,
            &EntryFacts {
                serial: c.serial,
                value: f,
            },
        );
        deferred.push(self.spill, &bytes)
    }

    /// The value a decision gives one serial present on both sides: the
    /// decided entry's, with its metadata merged field by field
    /// ([`Self::merged_metadata`]). `path` names a decided file, whose
    /// conflicting modes are reported there.
    pub(super) fn result_value(
        &mut self,
        c: Change,
        result: Option<Result<EntryFacts, (EntryFacts, InodeValue)>>,
        path: Option<&str>,
    ) -> ContentResult<Option<InodeValue>> {
        let Some(result) = result else {
            return Ok(None);
        };
        let mut value = match result {
            Ok(entry) => entry.value,
            Err((_, value)) => value,
        };
        if let (Some(b), Some(f), Some(i)) = (c.b, c.f, c.i) {
            if f.kind == i.kind && value.kind == i.kind {
                value.metadata_root = self.merged_metadata([b, f, i], value, path)?;
            }
        }
        Ok(Some(value))
    }

    /// What a decision gives a name whose entries `[base, from, into]` are
    /// not one serial, with the metadata merged as [`Self::result_value`]
    /// merges one serial's. A program that saves a file by writing a new one
    /// over it changes its inode, and a mode it gave the new one is a change
    /// of the file like any other. Entries of different kinds, folders and a
    /// name one side does not bind keep the decided entry's metadata.
    pub(super) fn merge_replaced(
        &mut self,
        path: &str,
        entries: [Option<EntryFacts>; 3],
        result: Decided,
    ) -> ContentResult<Decided> {
        let (Some(decided), [Some(b), Some(f), Some(i)]) = (result, entries) else {
            return Ok(result);
        };
        let (like, value) = match decided {
            Ok(entry) => (entry, entry.value),
            Err(written) => written,
        };
        let sides = [b.value, f.value, i.value];
        if value.kind == InodeKind::Directory || sides.iter().any(|side| side.kind != value.kind) {
            return Ok(result);
        }
        let metadata_root = self.merged_metadata(sides, value, Some(path))?;
        if metadata_root == value.metadata_root {
            return Ok(result);
        }
        let value = InodeValue {
            metadata_root,
            ..value
        };
        Ok(Some(Err((like, value))))
    }

    /// The value of a file both sides changed, when nothing about it needs
    /// its path (#1409): at most one side changed its content root, and its
    /// inline metadata has no mode changed two ways, so no `/.lww` rule and
    /// no conflict applies. The side that changed the content gives it,
    /// theirs when neither did. The times other Commits' merges write make
    /// most files two Workspaces of one Branch edit such files, and naming
    /// one asks the Store for its recorded names.
    fn unnamed(&mut self, c: Change) -> ContentResult<Option<InodeValue>> {
        let (Some(b), Some(f), Some(i)) = (c.b, c.f, c.i) else {
            return Ok(None);
        };
        if !nameless([b, f, i]) {
            return Ok(None);
        }
        let (o, t) = if self.from == OURS { (f, i) } else { (i, f) };
        let value = if [b.content_root, t.content_root].contains(&o.content_root) {
            t
        } else if t.content_root == b.content_root {
            o
        } else {
            return Ok(None);
        };
        let serial = c.serial;
        self.result_value(c, Some(Ok(EntryFacts { serial, value })), None)
    }

    /// The three listings of one changed directory, built on its own serial.
    fn listing_of(&self, c: Change, path: PathSlot) -> Listing {
        Listing {
            target: c.serial,
            base: listing(c.b),
            from: listing(c.f),
            into: listing(c.i),
            path,
        }
    }

    /// Writing pass, one changed serial.
    fn emit_change(&mut self, c: Change) -> ContentResult<()> {
        let s = c.serial;
        if self.absorbed(s)? {
            return Ok(());
        }
        let one_sided = same(c.i, c.b);
        match (c.b, c.f, c.i) {
            (_, Some(f), i) if f.kind == InodeKind::Directory => {
                if self.spill.get(REVIVE_ALL, single(s))?.is_some() {
                    return self.emit_resurrected(s, f);
                }
                let new = i.is_none();
                if new && c.b.is_some() && self.spill.get(REVIVE, single(s))?.is_none() {
                    return Ok(());
                }
                if new {
                    self.plan.fresh(s)?;
                    self.plan.value(s, built(f)?)?;
                } else if let Some(i) = i {
                    // Two directories are one entry: when both sides changed
                    // its metadata differently, theirs is kept.
                    let theirs = if self.into == THEIRS { i } else { f };
                    let metadata = if one_sided {
                        f.metadata_root
                    } else {
                        self.result_value(
                            c,
                            Some(Ok(EntryFacts {
                                serial: s,
                                value: theirs,
                            })),
                            None,
                        )?
                        .map_or(i.metadata_root, |value| value.metadata_root)
                    };
                    if metadata != i.metadata_root {
                        self.plan.value(
                            s,
                            InodeValue {
                                metadata_root: metadata,
                                ..i
                            },
                        )?;
                    }
                }
                let mut listing = self.listing_of(c, PathSlot::Name(self.namer(c), s));
                self.names(&mut listing, Mode::Emit)?;
            }
            // A new file keeps `from`'s value, unless a decision at a name
            // gave this serial its result.
            (None, Some(f), None) if !self.plan.valued(s)? => {
                self.plan.fresh(s)?;
                self.plan.value(s, f)?;
            }
            (_, Some(f), Some(_)) if one_sided => self.plan.value(s, f)?,
            (Some(b), None, Some(_))
                if is_directory(Some(b)) && self.spill.get(SURVIVE, single(s))?.is_some() =>
            {
                let mut listing = self.listing_of(c, PathSlot::Name(self.into, s));
                self.names(&mut listing, Mode::Emit)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The serials `into` lacks that `from` changed: decided once every
    /// moved directory is known, so a resurrected subtree takes `from`'s.
    fn deferred(&mut self, run: Run) -> ContentResult<()> {
        let mut reader = RunReader::new(run);
        while let Some(bytes) = reader.next(self.spill)? {
            let mut cursor = Cursor(&bytes);
            let (b, f) = (cursor.entry()?, cursor.entry()?);
            cursor.end()?;
            self.deferred_one(b, f)?;
        }
        Ok(())
    }

    fn deferred_one(&mut self, b: EntryFacts, f: EntryFacts) -> ContentResult<()> {
        let s = f.serial;
        if self.spill.get(REVIVE_ALL, single(s))?.is_some() {
            if f.value.kind != InodeKind::Directory {
                // A file `from` edited in a subtree `into` deleted: decided
                // as a deletion against an edit, as it is the other way.
                let path = self.path(self.from, s)?;
                match self.decide(&path, [Some(b), Some(f), None])? {
                    Some(Ok(kept)) => self.plan.value(s, kept.value)?,
                    Some(Err((_, value))) => self.plan.value(s, value)?,
                    None => self.spill.insert(DROP, single(s), Vec::new())?,
                }
            }
            return Ok(());
        }
        if f.value.kind == InodeKind::Directory {
            if let Some((path, there)) = self.replacement(s, b.value, f.value)? {
                return self.replaced_directory(&path, b, f, there);
            }
            let c = Change {
                serial: s,
                b: Some(b.value),
                f: Some(f.value),
                i: None,
            };
            let mut listing = self.listing_of(c, PathSlot::Name(self.from, s));
            if self.names(&mut listing, Mode::Count)? > 0 {
                self.revive(s)?;
            }
            return Ok(());
        }
        let from_path = self.path(self.from, s)?;
        if let Some(there) = self.rebound_at(s, &from_path)? {
            return self.replaced(&from_path, b, f, there);
        }
        let result = self.decide(&from_path, [Some(b), Some(f), None])?;
        let c = Change {
            serial: s,
            b: Some(b.value),
            f: Some(f.value),
            i: None,
        };
        if let Some(value) = self.result_value(c, result, None)? {
            self.plan.fresh(s)?;
            self.plan.value(s, value)?;
            self.place(s, &from_path)?;
        }
        Ok(())
    }

    /// The inode `into` binds at `path`, `from`'s path of a serial `into`
    /// lacks, when that is the serial's base path: another inode `into`
    /// put there, decided at the path.
    fn rebound_at(&mut self, serial: u64, path: &str) -> ContentResult<Option<EntryFacts>> {
        if path != self.path(BASE, serial)? {
            return Ok(None);
        }
        self.resolver.entry(self.into, path)
    }

    /// A directory `from` changed the names of and `into` lacks: its path
    /// and the inode `into` put there instead, if any.
    fn replacement(
        &mut self,
        serial: u64,
        b: InodeValue,
        f: InodeValue,
    ) -> ContentResult<Option<(String, EntryFacts)>> {
        if f.content_root == b.content_root {
            return Ok(None);
        }
        let path = self.path(self.from, serial)?;
        Ok(self.rebound_at(serial, &path)?.map(|there| (path, there)))
    }

    /// A deferred file whose path `into` rebound to `there`. A result
    /// carried by the deferred serial, which `into` lacks, is written as
    /// new with its value, as [`Self::deferred_one`] writes one it places.
    fn replaced(
        &mut self,
        path: &str,
        b: EntryFacts,
        f: EntryFacts,
        there: EntryFacts,
    ) -> ContentResult<()> {
        let entries = [Some(b), Some(f), Some(there)];
        let result = self.decide(path, entries)?;
        let result = self.merge_replaced(path, entries, result)?;
        if let Some(Ok(kept)) = result {
            if kept.serial == f.serial {
                self.plan.fresh(kept.serial)?;
                self.plan.value(kept.serial, kept.value)?;
            }
        }
        let carrier = self.carrier(result, Some(there))?;
        if carrier != Some(there.serial) {
            let (parent, name) = crate::merge::decide::entries::split(path);
            let parent = self
                .resolver
                .entry(self.into, parent)?
                .ok_or(ContentError::InvalidRecord("merge replaced parent"))?;
            self.extra(parent.serial, name, carrier)?;
        }
        Ok(())
    }

    /// The serial that carries a decided entry at a name, with its value
    /// written when it is new or changed.
    pub(super) fn carrier(
        &mut self,
        result: Option<Result<EntryFacts, (EntryFacts, InodeValue)>>,
        here: Option<EntryFacts>,
    ) -> ContentResult<Option<u64>> {
        Ok(match result {
            None => None,
            Some(Ok(entry)) => Some(entry.serial),
            Some(Err((like, value))) => Some(self.plan.assign(
                &self.resolver,
                self.into,
                &mut self.writer,
                like,
                value,
                here,
            )?),
        })
    }

    /// A deleted `from` serial `into` changed: kept if the rules keep it.
    fn deleted_and_changed(&mut self, s: u64, b: InodeValue, i: InodeValue) -> ContentResult<()> {
        if self.rebound_by_from(s)? {
            // `from` bound something else at its name: decided there.
            return Ok(());
        }
        if b.kind == InodeKind::Directory {
            if self.keeps_names(b, i)? {
                self.spill.insert(SURVIVE, single(s), Vec::new())?;
                self.survive(s)?;
            }
            return Ok(());
        }
        let path = self.path(self.into, s)?;
        let entry = |value| Some(EntryFacts { serial: s, value });
        let result = self.decide(&path, [entry(b), None, entry(i)])?;
        let c = Change {
            serial: s,
            b: Some(b),
            f: None,
            i: Some(i),
        };
        if let Some(value) = self.result_value(c, result, None)? {
            if !same_value(&value, &i) {
                self.plan.value(s, value)?;
            }
            self.survive(s)?;
        }
        Ok(())
    }

    /// True when the directory `into` changed binds a name the base did not.
    fn keeps_names(&mut self, b: InodeValue, i: InodeValue) -> ContentResult<bool> {
        let mut kept = false;
        crate::compare::tree::binding_changes(
            self.reader,
            Some(b.content_root),
            Some(i.content_root),
            &mut self.work,
            |_, _, now| {
                kept |= now.is_some();
                Ok(())
            },
        )?;
        Ok(kept)
    }
}
