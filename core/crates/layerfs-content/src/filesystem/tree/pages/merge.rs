//! Sorted final-state merge: split, sibling redistribution and untouched reuse.
//!
//! Only the last sibling of a page stays private until its neighbour establishes
//! the final partition. A child whose key range holds no change is emitted as the
//! identity its parent row records, without being read: an update reads the
//! children its changes reach, the neighbour an underfull one joins, and the
//! other children of a branch page only when that page splits or when it and its
//! neighbour do not fit into one. The new parent's totals are the stored
//! parent's totals less the children that were read plus what replaced them.
//! Input order is checked once: a duplicate or unsorted change fails the attempt
//! instead of being normalized.

use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::pages::budget::{Budget, Lease};
use crate::filesystem::tree::pages::format::Format;
use crate::filesystem::tree::pages::page::{Engine, Entry, Node, Page, ReadPage};
use crate::object::ObjectId;
use std::{collections::VecDeque, rc::Rc};

/// One strictly ordered final-state change stream.
pub(crate) struct Changes<I, K, V> {
    source: I,
    pub(crate) next: Option<(K, Option<V>)>,
    ahead: VecDeque<(K, Option<V>)>,
    ahead_lease: Option<Lease>,
    end: bool,
}

impl<I, K, V> Changes<I, K, V>
where
    I: Iterator<Item = ContentResult<(K, Option<V>)>>,
    K: Ord,
{
    /// Starts the stream by checking its first row.
    pub(crate) fn new(mut source: I) -> ContentResult<Self> {
        let next = source.next().transpose()?;
        Ok(Self {
            source,
            next,
            ahead: VecDeque::new(),
            ahead_lease: None,
            end: false,
        })
    }

    /// True while the next change still belongs to the current subtree.
    pub(crate) fn in_range(&self, bound: Option<&K>) -> bool {
        self.next
            .as_ref()
            .is_some_and(|next| bound.is_none_or(|bound| &next.0 <= bound))
    }

    /// The next ordered keys, including the current one. A source refusal
    /// ends the merge before it can issue a lookup or emit another object.
    pub(crate) fn keys_ahead(
        &mut self,
        budget: &Rc<Budget>,
        limit: usize,
    ) -> ContentResult<Option<impl Iterator<Item = &K>>> {
        if self.ahead_lease.is_none() && !self.end {
            let rows = limit - 1;
            let bytes = rows * std::mem::size_of::<(K, Option<V>)>();
            let Ok(lease) = budget.reserve(bytes) else {
                return Ok(None);
            };
            self.ahead = VecDeque::with_capacity(rows);
            self.ahead_lease = Some(lease);
        }
        while self.ahead.len() + 1 < limit && !self.end {
            let Some(following) = self.source.next().transpose()? else {
                self.end = true;
                break;
            };
            let previous = self.ahead.back().or(self.next.as_ref());
            if previous.is_some_and(|previous| previous.0 >= following.0) {
                return Err(ContentError::NonCanonicalOrdering);
            }
            self.ahead.push_back(following);
        }
        Ok(Some(
            self.next.iter().chain(&self.ahead).map(|(key, _)| key),
        ))
    }

    /// Takes the next change, rejecting a duplicate or descending key.
    pub(crate) fn take(&mut self) -> ContentResult<(K, Option<V>)> {
        let current = self.next.take().ok_or(ContentError::UnexpectedEof)?;
        self.next = if let Some(row) = self.ahead.pop_front() {
            Some(row)
        } else if self.end {
            None
        } else {
            self.source.next().transpose()?
        };
        if self.ahead.is_empty() && self.ahead_lease.is_some() {
            self.ahead = VecDeque::new();
            self.ahead_lease = None;
        }
        if self.next.as_ref().is_some_and(|next| next.0 <= current.0) {
            return Err(ContentError::NonCanonicalOrdering);
        }
        Ok(current)
    }
}

#[allow(clippy::needless_lifetimes)]
impl<'o, 'e, F: Format> Engine<'o, 'e, F> {
    /// Appends one entry, splitting the page when it no longer fits.
    pub(crate) fn push(
        &mut self,
        page: &mut Page<F::Key, F::Value>,
        entry: Entry<F::Key, F::Value>,
    ) -> ContentResult<Option<Node<F::Key, F::Value>>> {
        if page.entries.len() == F::page_items(page.level) {
            return Err(ContentError::ObjectLimitExceeded {
                limit: F::page_items(page.level),
                actual: page.entries.len() + 1,
            });
        }
        // Keep the outermost child private: a neighbouring parent's underfull
        // singleton chain can still redistribute its rows. Interior children
        // cannot meet that chain after this final-state merge.
        if page.level > 0 && page.entries.len() > 1 {
            let last = page.entries.len() - 1;
            self.persist_entry(&mut page.entries[last], page.level)?;
        }
        self.append_entry(page, entry)?;
        let size = crate::filesystem::tree::pages::format::EMPTY_PAGE_BYTES + page.widths;
        if F::fits(size, page.entries.len(), page.level) {
            return Ok(None);
        }
        // Each half records its own totals, so every row needs its summary.
        self.resolve(page)?;
        let widths = page
            .entries
            .iter()
            .map(|entry| F::width(&entry.key, page.level))
            .collect::<Vec<_>>();
        let split = crate::filesystem::tree::pages::format::nearest_half(&widths);
        let mut right = self.page(page.level)?;
        // Both halves keep the stored page they came from as a delta hint (#92):
        // the left half is its prefix, the right half its suffix.
        let hint = page.origin.or(page.hint);
        right.hint = hint;
        for entry in page.entries.drain(split..) {
            // The row leaves this page and lands in `right`, whose own running
            // total `append_entry` maintains.
            page.widths = page.widths.saturating_sub(F::width(&entry.key, page.level));
            self.append_entry(&mut right, entry)?;
        }
        page.origin = None;
        page.hint = hint;
        let left = std::mem::replace(page, right);
        self.node(left).map(Some)
    }

    /// True when all rows of two neighbouring branch pages are filled children
    /// that one page can hold: joining the two moves rows and splits nothing.
    fn joins(left: &Page<F::Key, F::Value>, right: &Page<F::Key, F::Value>) -> bool {
        let rows = left.entries.len() + right.entries.len();
        let size = super::format::EMPTY_PAGE_BYTES + left.widths + right.widths;
        let filled = |entry: &Entry<F::Key, F::Value>| {
            let items = entry
                .pending
                .as_ref()
                .map_or(entry.items, |page| page.entries.len());
            entry.unread || F::filled(entry.size, items, left.level - 1)
        };
        rows <= F::page_items(left.level)
            && F::fits(size, rows, left.level)
            && left.entries.iter().chain(&right.entries).all(filled)
    }

    /// Merges one underfull neighbour pair and re-partitions them together. Two
    /// branch pages that fit into one are joined under the sum of the totals they
    /// record: a total that was recorded wrong is carried on and not found here,
    /// as in a page no change reaches, because their children are not read.
    #[allow(clippy::type_complexity)]
    pub(crate) fn merge(
        &mut self,
        left: Node<F::Key, F::Value>,
        right: Node<F::Key, F::Value>,
        output: &mut dyn FnMut(&mut Self, Node<F::Key, F::Value>) -> ContentResult<()>,
    ) -> ContentResult<()> {
        let mut left = self.open(left)?;
        let mut right = self.open(right)?;
        if left.level != right.level {
            return Err(ContentError::WrongLogicalRole);
        }
        let hint = left.origin.or(left.hint).or(right.origin).or(right.hint);
        left.origin = None;
        left.hint = hint;
        if left.level == 0 {
            for entry in right.entries {
                if let Some(node) = self.push(&mut left, entry)? {
                    output(self, node)?;
                }
            }
        } else {
            // The joined page's totals are those of the two. Only when their
            // rows are shared out between pages again must each row carry its
            // own, for which the children not read so far are read.
            if !Self::joins(&left, &right) {
                self.resolve(&mut left)?;
                self.resolve(&mut right)?;
            }
            let carried = match (left.carried, right.carried) {
                (Some(left), Some(right)) => Some((
                    left.0
                        .checked_add(right.0)
                        .ok_or(ContentError::LengthOverflow)?,
                    left.1
                        .checked_add(right.1)
                        .ok_or(ContentError::LengthOverflow)?,
                )),
                (left, right) => left.or(right),
            };
            let mut page = self.page(left.level)?;
            page.hint = hint;
            let mut pending = None;
            let level = left.level - 1;
            for entry in left.entries.into_iter().chain(right.entries) {
                self.sibling(
                    &mut pending,
                    Self::child(entry, level),
                    &mut |engine, child| {
                        let entry = engine.entry(child)?;
                        if let Some(node) = engine.push(&mut page, entry)? {
                            output(engine, node)?;
                        }
                        Ok(())
                    },
                )?;
            }
            if let Some(child) = pending {
                let entry = self.entry(child)?;
                if let Some(node) = self.push(&mut page, entry)? {
                    output(self, node)?;
                }
            }
            page.carried = carried;
            left = page;
        }
        output(self, self.node(left)?)
    }

    /// Emits the previous node when both neighbours are filled, else redistributes.
    #[allow(clippy::type_complexity)]
    pub(crate) fn sibling(
        &mut self,
        pending: &mut Option<Node<F::Key, F::Value>>,
        next: Node<F::Key, F::Value>,
        output: &mut dyn FnMut(&mut Self, Node<F::Key, F::Value>) -> ContentResult<()>,
    ) -> ContentResult<()> {
        let Some(previous) = pending.take() else {
            *pending = Some(next);
            return Ok(());
        };
        if Self::filled(&previous) && Self::filled(&next) {
            output(self, previous)?;
            *pending = Some(next);
        } else {
            self.merge(previous, next, &mut |engine, node| {
                if let Some(previous) = pending.replace(node) {
                    output(engine, previous)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Merges one subtree's changes into its final pages.
    #[allow(clippy::type_complexity)]
    pub(crate) fn edit<I>(
        &mut self,
        id: Option<ObjectId>,
        read: ReadPage<F::Key, F::Value>,
        bound: Option<&F::Key>,
        changes: &mut Changes<I, F::Key, F::Value>,
        output: &mut dyn FnMut(&mut Self, Node<F::Key, F::Value>) -> ContentResult<()>,
    ) -> ContentResult<()>
    where
        I: Iterator<Item = ContentResult<(F::Key, Option<F::Value>)>>,
    {
        let mut page = self.page(read.wire.level)?;
        page.origin = id;
        if page.level == 0 {
            let mut old = read
                .wire
                .entries
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .peekable();
            while old.peek().is_some() || changes.in_range(bound) {
                let delta_first = changes.in_range(bound)
                    && old.peek().is_none_or(|old| {
                        old.0 >= changes.next.as_ref().expect("pending change").0
                    });
                let (key, value) = if delta_first {
                    let (key, value) = changes.take()?;
                    self.work.change_keys = self.work.change_keys.saturating_add(1);
                    let previous = if old.peek().is_some_and(|old| old.0 == key) {
                        old.next().map(|(_, value)| value)
                    } else {
                        None
                    };
                    (self.observe)(&key, previous.flatten(), value.clone())?;
                    (key, value)
                } else {
                    let (key, value) = old.next().ok_or(ContentError::UnexpectedEof)?;
                    (key, value)
                };
                if let Some(value) = value {
                    let entry = Entry {
                        bytes: F::width(&key, 0) as u64,
                        key,
                        id: None,
                        value: Some(value),
                        count: 1,
                        size: 0,
                        items: 0,
                        unread: false,
                        pending: None,
                    };
                    if let Some(node) = self.push(&mut page, entry)? {
                        output(self, node)?;
                    }
                }
            }
        } else {
            let level = page.level;
            let count = read.wire.entries.len();
            let mut pending = None;
            self.known[usize::from(level - 1)] = (0, 0);
            let mut ahead = super::read_ahead::Leaves::default();
            for (index, entry) in read.wire.entries.iter().enumerate() {
                let child_id = entry
                    .child
                    .ok_or(ContentError::InvalidRecord("branch row"))?;
                let child_bound = if index + 1 == count {
                    bound
                } else {
                    Some(&entry.key)
                };
                let mut emit = |engine: &mut Self, node| {
                    engine.sibling(&mut pending, node, &mut |engine, node| {
                        let entry = engine.entry(node)?;
                        if let Some(node) = engine.push(&mut page, entry)? {
                            output(engine, node)?;
                        }
                        Ok(())
                    })
                };
                if !changes.in_range(child_bound) {
                    // No change reaches this child: it stays the identity this
                    // row records and is not read.
                    self.work.untouched_subtrees = self.work.untouched_subtrees.saturating_add(1);
                    emit(self, Node::stored(child_id, entry.key.clone(), level - 1))?;
                    continue;
                }
                let child = if level == 1
                    && F::role(0) == super::format::INODE_LEAF_ROLE
                    && self.objects.inode_read_ahead()
                {
                    ahead.read(self, child_id, &read.wire.entries[index..], bound, changes)?
                } else {
                    self.read(child_id, false)?
                };
                self.check_child(level, &entry.key, &child.wire)?;
                self.credit(&child.wire)?;
                self.edit(Some(child_id), child, child_bound, changes, &mut emit)?;
            }
            if let Some(node) = pending {
                let entry = self.entry(node)?;
                if let Some(node) = self.push(&mut page, entry)? {
                    output(self, node)?;
                }
            }
            // The stored page recorded the totals of all its children. Those
            // that were read are accounted for exactly; what is left belongs to
            // the unread ones, each of which holds at least one entry.
            let known = self.known[usize::from(level - 1)];
            let rest = read
                .wire
                .count
                .checked_sub(known.0)
                .zip(read.wire.bytes.checked_sub(known.1));
            let unread = page.unread as u64;
            match rest {
                Some((0, 0)) if unread == 0 => {}
                Some(rest) if unread > 0 && rest.0 >= unread && rest.1 >= unread => {
                    page.carried = Some(rest);
                }
                _ => return Err(ContentError::InvalidRecord("tree subtree summary")),
            }
        }
        if !page.entries.is_empty() {
            let node = self.node(page)?;
            output(self, node)?;
        }
        Ok(())
    }
}
