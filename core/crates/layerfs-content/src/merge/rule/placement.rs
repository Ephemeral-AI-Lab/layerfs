//! Reconcile unit decisions with the ordinary serial plan before writing
//! the only candidate. The two sets of rows share the Store's scratch scope.
use super::inputs::{Entries, Inputs};
use super::selection::{choice, conflict, invalid, Selection, PICK, PLACE};
use super::units::{below, is_directory};
use crate::compare::tree::{same_value, EntryFacts};
use crate::error::ContentResult;
use crate::filesystem::construction::input::{
    DirectoryChangeLookup, DirectoryChangeSource, StreamedRowSource,
};

use crate::filesystem::tree::directory::read::{list_after, lookup, DirectoryReadWork};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::filesystem::{FilesystemRootId, PathName};
use crate::merge::decide::entries::{split, BASE, OURS, THEIRS};
use crate::merge::plan::build;
use crate::merge::plan::rows::{ChangeWriter, PlanRows};
use crate::merge::plan::spill::{single, Spill};
use crate::merge::serial::walk::{built, Ctx};
use crate::merge::ConflictKind;
use crate::object::inode_leaf::InodeValue;
use crate::object::AuthenticatedObjects;

const CONNECTOR: u32 = 0x4D47_0020;
impl Selection<'_> {
    pub(crate) fn apply(&mut self, ctx: &mut Ctx<'_, '_>) -> ContentResult<FilesystemRootId> {
        let inputs = Inputs::new(ctx)?;
        let original = ctx.resolver.trees[BASE];
        let ordinary = PlanRows::new(
            ctx.spill,
            ctx.resolver.roots[THEIRS],
            original.root.scope(),
            original.root_serial(),
            ctx.plan.counts,
        );
        // The serial plan is only a source of ordinary answers. Keep its rows
        // separate from the final update, sharing the operation's record scope.
        let mut backing = ctx.spill.backing();
        let spill = Spill::attempt(&mut backing, 2);
        let mut output = build::Plan::new(&spill);
        let root = original.root_serial();
        let value = ctx
            .plan
            .planned(root)?
            .or(ctx.resolver.value(THEIRS, root)?)
            .ok_or_else(invalid)?;
        let mut stack = vec![Frame::root(root, value)];
        let ordinary_conflicts = std::mem::take(&mut ctx.decider.conflicts);
        let ordinary_lww = std::mem::take(&mut ctx.decider.lww);
        self.collect(ctx, &inputs)?;
        for c in ordinary_conflicts {
            if self.ordinary(ctx, &c.path)? {
                ctx.decider.conflicts.push(c);
            }
        }
        for c in ordinary_lww {
            if self.ordinary(ctx, &c.path)? {
                ctx.decider.lww.push(c);
            }
        }
        inputs.walk(|path, entries| {
            self.advance(ctx, &ordinary, &spill, &mut output, &mut stack, Some(path))?;
            let parent = stack.last_mut().ok_or_else(invalid)?;
            let name = PathName::new(split(path).1)?;
            let winner = self.winner(path);
            if winner.is_none() {
                self.check_moved_edit(ctx, entries)?;
            }
            let direct = winner.is_some() || parent.direct;
            let mut chosen = if let Some(won) = winner {
                self.count_link(ctx, path, entries, won)?;
                entries[won]
            } else if parent.direct {
                let choice = ctx.decide(path, entries)?;
                ctx.merge_replaced(path, entries, choice)?.map(|e| match e {
                    Ok(f) => f,
                    Err((f, value)) => EntryFacts { value, ..f },
                })
            } else {
                parent.ordinary(ctx, &ordinary, &name, entries)?
            };
            if let Some(e) = &mut chosen {
                if winner.is_none() {
                    self.resolve_value(ctx, e)?;
                }
            }
            if entries.iter().copied().any(is_directory) || is_directory(chosen) {
                stack.push(Frame::new(
                    self, ctx, &ordinary, path, entries, chosen, direct,
                )?);
            } else {
                parent.bind(ctx, &spill, &mut output, &name, entries[BASE], chosen)?;
            }
            Ok(())
        })?;
        self.advance(ctx, &ordinary, &spill, &mut output, &mut stack, None)?;
        if !ctx.decider.conflicts.is_empty() {
            return Ok(ctx.resolver.roots[THEIRS]);
        }
        let result = build::finish(
            ctx.objects,
            ctx.resolver.roots[BASE],
            original,
            output,
            ctx.writer.timing,
        )?;
        self.verify(ctx, result)?;
        Ok(result)
    }
}

// A directory is bound on the way out. A required descendant can therefore
// keep its ancestor, but never the ancestor's other, discarded children.
struct Frame<'a> {
    carried: Option<Carried<'a>>,
    path: String,
    direct: bool,
    base: Option<EntryFacts>,
    chosen: Option<EntryFacts>,
    dir: EntryFacts,
    out: ChangeWriter,
    old: Option<Listing>,
    children: bool,
    connector: Option<u64>,
}

impl<'a> Frame<'a> {
    fn root(serial: u64, value: InodeValue) -> Self {
        let dir = EntryFacts { serial, value };
        Self {
            connector: None,
            carried: None,
            path: "/".into(),
            base: Some(dir),
            chosen: Some(dir),
            dir,
            direct: false,
            out: ChangeWriter::new(serial),
            old: None,
            children: false,
        }
    }

    fn new(
        selection: &Selection<'_>,
        ctx: &mut Ctx<'_, '_>,
        rows: &'a PlanRows<'_, '_>,
        path: &str,
        entries: Entries,
        chosen: Option<EntryFacts>,
        direct: bool,
    ) -> ContentResult<Self> {
        let base = entries[BASE];
        let mut dir = chosen
            .filter(|_| is_directory(chosen))
            .or_else(|| entries.iter().copied().find(|e| is_directory(*e)).flatten())
            .ok_or_else(invalid)?;
        let mut fresh = false;
        let mut connector = None;
        if !is_directory(chosen) {
            let identity = dir.serial;
            let mut free = ctx.spill.get(PLACE, single(identity))?.is_none();
            for side in [OURS, THEIRS] {
                if entries[side].is_none_or(|e| e.serial != identity)
                    && ctx.resolver.value(side, identity)?.is_some()
                {
                    let other = ctx.path(side, identity)?;
                    if selection.winner(&other).is_none() {
                        free = false;
                    }
                }
            }
            if free {
                connector = Some(identity);
                fresh = ctx.spill.get(CONNECTOR, single(identity))?.is_some();
            } else {
                fresh = true;
            }
        }
        if let Some(record) = ctx.spill.get(PLACE, single(dir.serial))? {
            if direct && choice(&record)?.1 != path {
                fresh = true;
            }
        }
        if selection.winner(path).is_some()
            && is_directory(chosen)
            && base.is_some_and(|b| b.serial == dir.serial)
        {
            // A move into ordinary space keeps the original serial. Restoring
            // its old name for a unit creates a distinct directory.
            for side in [OURS, THEIRS] {
                if entries[side].is_none_or(|e| e.serial != dir.serial)
                    && ctx.resolver.value(side, dir.serial)?.is_some()
                {
                    let other = ctx.path(side, dir.serial)?;
                    if other != path && selection.winner(&other).is_none() {
                        fresh = true;
                    }
                }
            }
        }
        if fresh {
            dir.serial = (ctx.writer.fresh)()?;
        }
        let old = if base.is_none_or(|b| b.serial != dir.serial) {
            ctx.resolver
                .value(BASE, dir.serial)?
                .map(|e| Listing::new(e.content_root))
        } else {
            None
        };
        let relocated = entries
            .iter()
            .any(|e| e.is_none_or(|f| f.serial != dir.serial));
        let carried = if !direct && is_directory(chosen) && relocated {
            Some(Carried::new(ctx, rows, dir.serial)?)
        } else {
            None
        };
        Ok(Self {
            connector,
            carried,
            path: path.into(),
            base,
            chosen,
            dir,
            direct,
            out: ChangeWriter::new(dir.serial),
            old,
            children: false,
        })
    }

    fn ordinary(
        &self,
        ctx: &Ctx<'_, '_>,
        rows: &PlanRows<'_, '_>,
        name: &PathName,
        entries: Entries,
    ) -> ContentResult<Option<EntryFacts>> {
        if !is_directory(self.chosen) {
            return Ok(None);
        }
        let parent = self.dir.serial;
        let serial = match rows.directory_change(parent, name)? {
            DirectoryChangeLookup::Removed => None,
            DirectoryChangeLookup::Bound(s) => Some(s),
            DirectoryChangeLookup::Unchanged => match ctx.resolver.value(THEIRS, parent)? {
                Some(v) => lookup(ctx.reader, DirectoryRoot(v.content_root), name)?,
                None => None,
            },
        };
        let Some(serial) = serial else {
            return Ok(None);
        };
        // The move of a parent cannot carry a name that another unit
        // independently kept at its old location.
        if entries.iter().any(Option::is_some)
            && !entries.iter().flatten().any(|e| e.serial == serial)
            && ctx.spill.get(PICK, single(serial))?.is_some()
        {
            return Ok(None);
        }
        let value = match ctx.plan.planned(serial)? {
            Some(v) => v,
            None => ctx.resolver.value(THEIRS, serial)?.ok_or_else(invalid)?,
        };
        Ok(Some(EntryFacts { serial, value }))
    }

    fn bind(
        &mut self,
        ctx: &Ctx<'_, '_>,
        spill: &Spill<'_>,
        output: &mut build::Plan<'_, '_>,
        name: &PathName,
        base: Option<EntryFacts>,
        entry: Option<EntryFacts>,
    ) -> ContentResult<()> {
        let current = if let Some(old) = &mut self.old {
            old.before(ctx.reader, &mut self.out, spill, Some(name))?
        } else if self.base.is_some_and(|b| b.serial == self.dir.serial) {
            base.map(|b| b.serial)
        } else {
            None
        };
        let want = entry.map(|e| e.serial);
        if current != want {
            self.out.push(spill, name, want)?;
        }
        if let Some(e) = entry {
            self.children = true;
            if !is_directory(entry) {
                let old = match base {
                    Some(b) if b.serial == e.serial => Some(b.value),
                    _ => ctx.resolver.value(BASE, e.serial)?,
                };
                if old.is_none() {
                    output.fresh(e.serial)?;
                }
                if old.is_none_or(|v| !same_value(&v, &e.value)) {
                    output.value(e.serial, e.value)?;
                }
            }
        }
        Ok(())
    }
}

fn finish(
    ctx: &mut Ctx<'_, '_>,
    spill: &Spill<'_>,
    output: &mut build::Plan<'_, '_>,
    stack: &mut Vec<Frame<'_>>,
) -> ContentResult<()> {
    let mut frame = stack.pop().ok_or_else(invalid)?;
    let mut chosen = frame.chosen;
    if frame.children && chosen.is_some() && !is_directory(chosen) {
        ctx.decider
            .conflicts
            .push(conflict(&frame.path, ConflictKind::Type));
    }
    if is_directory(chosen) || (frame.children && chosen.is_none()) {
        let e = frame.dir;
        if let Some(serial) = frame.connector {
            let key = single(serial);
            if let Some(first) = ctx.spill.get(CONNECTOR, key)? {
                let first = std::str::from_utf8(&first).map_err(|_| invalid())?;
                ctx.decider
                    .conflicts
                    .push(conflict(first, ConflictKind::Type));
                return Ok(());
            }
            ctx.spill
                .insert(CONNECTOR, key, frame.path.as_bytes().to_vec())?;
        }
        if let Some(old) = &mut frame.old {
            old.before(ctx.reader, &mut frame.out, spill, None)?;
        }
        let held = ctx.resolver.value(BASE, e.serial)?;
        match held {
            None => {
                output.fresh(e.serial)?;
                output.value(e.serial, built(e.value)?)?;
            }
            Some(value) if value.metadata_root != e.value.metadata_root => {
                output.value(
                    e.serial,
                    InodeValue {
                        metadata_root: e.value.metadata_root,
                        ..value
                    },
                )?;
            }
            _ => {}
        }
        if held.is_none() || !frame.out.is_empty() {
            frame.out.finish(spill, &mut output.counts)?;
        }
        chosen = Some(e);
    }
    if let Some(parent) = stack.last_mut() {
        parent.bind(
            ctx,
            spill,
            output,
            &PathName::new(split(&frame.path).1)?,
            frame.base,
            chosen,
        )?;
    }
    Ok(())
}

// A relocated directory still has its old listing in the base inode table.
// Merge it with the complete stream at the new path so omitted names go away.
struct Listing {
    root: DirectoryRoot,
    after: Option<PathName>,
    items: std::vec::IntoIter<(PathName, u64)>,
    more: bool,
}
impl Listing {
    fn new(id: crate::object::ObjectId) -> Self {
        Self {
            root: DirectoryRoot(id),
            after: None,
            items: Vec::new().into_iter(),
            more: true,
        }
    }
    fn peek(&mut self, reader: &dyn AuthenticatedObjects) -> ContentResult<Option<&PathName>> {
        if self.items.len() == 0 && self.more {
            let page = list_after(
                reader,
                self.root,
                self.after.as_ref(),
                64,
                8192,
                &mut DirectoryReadWork::default(),
            )?;
            self.more = page.continuation.is_some();
            self.after = page.continuation;
            self.items = page.entries.into_iter();
        }
        Ok(self.items.as_slice().first().map(|e| &e.0))
    }
    fn before(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        out: &mut ChangeWriter,
        spill: &Spill<'_>,
        name: Option<&PathName>,
    ) -> ContentResult<Option<u64>> {
        loop {
            let Some(n) = self.peek(reader)? else {
                return Ok(None);
            };
            if name.is_some_and(|x| x < n) {
                return Ok(None);
            }
            let (n, s) = self.items.next().ok_or_else(invalid)?;
            if Some(&n) == name {
                return Ok(Some(s));
            }
            out.push(spill, &n, None)?;
        }
    }
}

// A parent moved on one side and its child on the other can produce a
// binding at a path in none of the three input trees. Merge the incoming
// listing and provisional name changes with the input streams there.
struct Carried<'a> {
    incoming: Option<Listing>,
    edits: Box<dyn DirectoryChangeSource + 'a>,
    edit: Option<(PathName, Option<u64>)>,
}

impl<'a> Carried<'a> {
    fn new(ctx: &Ctx<'_, '_>, rows: &'a PlanRows<'_, '_>, parent: u64) -> ContentResult<Self> {
        let incoming = ctx
            .resolver
            .value(THEIRS, parent)?
            .map(|e| Listing::new(e.content_root));
        let mut edits = rows.directory_changes(parent)?;
        let edit = edits.next_row()?;
        Ok(Self {
            incoming,
            edits,
            edit,
        })
    }
    fn before(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        until: Option<&PathName>,
    ) -> ContentResult<Option<PathName>> {
        loop {
            let from = self.edit.as_ref().map(|e| &e.0);
            let into = match &mut self.incoming {
                Some(list) => list.peek(reader)?,
                None => None,
            };
            let Some(name) = from.into_iter().chain(into).min().cloned() else {
                return Ok(None);
            };
            if until.is_some_and(|n| n < &name) {
                return Ok(None);
            }
            if into == Some(&name) {
                self.incoming.as_mut().ok_or_else(invalid)?.items.next();
            }
            let mut removed = false;
            if from == Some(&name) {
                removed = self.edit.as_ref().ok_or_else(invalid)?.1.is_none();
                self.edit = self.edits.next_row()?;
            }
            if until == Some(&name) {
                return Ok(None);
            }
            if !removed {
                return Ok(Some(name));
            }
        }
    }
}

impl Selection<'_> {
    // Interleave composed names with real input paths, including their own
    // descendants. Each iteration consumes one name or closes one directory.
    fn advance<'a>(
        &self,
        ctx: &mut Ctx<'_, '_>,
        rows: &'a PlanRows<'_, '_>,
        spill: &Spill<'_>,
        output: &mut build::Plan<'_, '_>,
        stack: &mut Vec<Frame<'a>>,
        until: Option<&str>,
    ) -> ContentResult<()> {
        while let Some(parent) = stack.last_mut() {
            let next = until
                .filter(|p| below(p, &parent.path))
                .map(|p| PathName::new(split(p).1))
                .transpose()?;
            let extra = match &mut parent.carried {
                Some(c) => c.before(ctx.reader, next.as_ref())?,
                None => None,
            };
            let Some(name) = extra else {
                if next.is_some() {
                    break;
                }
                finish(ctx, spill, output, stack)?;
                continue;
            };
            let path = crate::compare::tree::join(&parent.path, &name);
            let Some(mut e) = parent.ordinary(ctx, rows, &name, [None; 3])? else {
                continue;
            };
            let mut supplied = false;
            let mut governed = false;
            for side in [OURS, THEIRS] {
                if ctx.resolver.value(side, parent.dir.serial)?.is_none() {
                    continue;
                }
                let original =
                    crate::compare::tree::join(&ctx.path(side, parent.dir.serial)?, &name);
                if ctx
                    .resolver
                    .entry(side, &original)?
                    .is_some_and(|o| o.serial == e.serial)
                {
                    if self.winner(&original).is_some() {
                        governed = true;
                    } else {
                        supplied = true;
                    }
                }
            }
            if governed && !supplied {
                continue;
            }
            if self.winner(&path).is_some() {
                ctx.decider
                    .conflicts
                    .push(conflict(&path, ConflictKind::Content));
                continue;
            }
            if is_directory(Some(e)) {
                stack.push(Frame::new(
                    self,
                    ctx,
                    rows,
                    &path,
                    [None; 3],
                    Some(e),
                    false,
                )?);
            } else {
                self.resolve_value(ctx, &mut e)?;
                parent.bind(ctx, spill, output, &name, None, Some(e))?;
            }
        }
        Ok(())
    }
}
