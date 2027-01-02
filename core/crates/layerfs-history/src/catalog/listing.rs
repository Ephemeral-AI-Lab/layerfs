//! A Commit list has a fixed start and a moving position. Resolve both
//! against the same Branch. A pin may be on a merged side, but the rows
//! after it can follow only first parents.
use super::{ChainRow, HistoryCatalog, NodeRecord};
use crate::{BranchRecord, CommitId, HistoryName, HistoryResult, LayerStackRecord, NodeId};

/// The identities named by a list, after resolving any prefixes.
#[derive(Clone, Copy)]
pub struct CommitList<'a> {
    /// The project and its current main Layer.
    pub stack: &'a LayerStackRecord,
    /// None lists main's publications.
    pub branch: Option<&'a HistoryName>,
    /// Start of the first page.
    pub at: Option<NodeId>,
    /// Last row returned on the previous page.
    pub after: Option<NodeId>,
}

/// The result of locating the next row. Keep missing and out-of-scope
/// nodes distinct so callers can preserve their existing refusals.
#[derive(Debug)]
pub enum ListPosition {
    /// No live Branch of the requested name.
    NoBranch,
    /// A node has no stored record.
    Missing(NodeId),
    /// A node belongs to a different project.
    OtherProject(NodeId),
    /// A node cannot occur at the requested position.
    Outside(NodeId),
    /// The list may proceed.
    Found(ListStart),
}

/// A validated position and the Branch that supplied it.
#[derive(Debug)]
pub struct ListStart {
    /// The selected Branch, absent on main.
    pub branch: Option<Box<BranchRecord>>,
    /// The initial pin, or the pin supplied on a continuation.
    pub start: Option<NodeId>,
    /// First row to inspect, absent at the end.
    pub next: Option<NodeId>,
}

impl CommitList<'_> {
    /// The default, using the catalog's individual reads.
    pub fn serial<C: HistoryCatalog + ?Sized>(self, catalog: &C) -> HistoryResult<ListPosition> {
        self.locate(
            |name| catalog.branch_named(self.stack.id, name),
            |node| match node {
                NodeId::Commit(id) => Ok(catalog.commit(id)?.map(Box::new).map(NodeRecord::Commit)),
                NodeId::Layer(id) => Ok(catalog.layer(id)?.map(NodeRecord::Layer)),
            },
            |a, d| catalog.is_ancestor(a, d),
            |head, target| catalog.on_first_parent_chain(head, target),
        )
    }

    /// Shared validation for individual reads and a provider's single snapshot.
    pub fn locate(
        self,
        named: impl FnOnce(&HistoryName) -> HistoryResult<Option<BranchRecord>>,
        read: impl Fn(NodeId) -> HistoryResult<Option<NodeRecord>>,
        is_ancestor: impl Fn(NodeId, NodeId) -> HistoryResult<bool>,
        on_chain: impl FnOnce(CommitId, CommitId) -> HistoryResult<bool>,
    ) -> HistoryResult<ListPosition> {
        use ListPosition::*;
        let branch = match self.branch {
            Some(name) => match named(name)? {
                Some(row) => Some(Box::new(row)),
                None => return Ok(NoBranch),
            },
            None => None,
        };
        let (head, fork) = match &branch {
            Some(b) => (
                b.head_commit
                    .map_or(NodeId::Layer(b.base_layer), NodeId::Commit),
                Some(b.forked_from.unwrap_or(NodeId::Layer(b.base_layer))),
            ),
            None => (NodeId::Layer(self.stack.head_layer), None),
        };
        let start = if let Some(pin) = self.at {
            let Some(row) = read(pin)? else {
                return Ok(Missing(pin));
            };
            if row.stack() != self.stack.id {
                return Ok(OtherProject(pin));
            }
            if (fork.is_none() && matches!(pin, NodeId::Commit(_)))
                || (pin != head && !is_ancestor(pin, head)?)
            {
                return Ok(Outside(pin));
            }
            Some(pin)
        } else {
            (fork != Some(head) && (fork.is_none() || matches!(head, NodeId::Commit(_))))
                .then_some(head)
        };
        let next = if let Some(id) = self.after {
            let Some(row) = read(id)? else {
                return Ok(Missing(id));
            };
            if row.stack() != self.stack.id {
                return Ok(OtherProject(id));
            }
            match (fork, start, row) {
                (None, Some(layer), NodeRecord::Layer(row)) if is_ancestor(id, layer)? => {
                    row.parent.map(NodeId::Layer)
                }
                (Some(fork), Some(NodeId::Commit(pin)), NodeRecord::Commit(row)) => {
                    if (pin != row.id && !on_chain(pin, row.id)?)
                        || (NodeId::Layer(row.base_layer) != fork && is_ancestor(id, fork)?)
                    {
                        return Ok(Outside(id));
                    }
                    row.parent.map(NodeId::Commit)
                }
                _ => return Ok(Outside(id)),
            }
        } else {
            start.filter(|node| fork.is_none() || matches!(node, NodeId::Commit(_)))
        };
        // A bare after uses the current head for validation without
        // introducing a pin into the reply.
        Ok(Found(ListStart {
            branch,
            start: if self.after.is_some() { self.at } else { start },
            next,
        }))
    }
}

/// The part of a first-parent window owned by the Branch.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct BranchWindow {
    /// Decoding failures remain attached to the row a caller would reach.
    pub rows: Vec<HistoryResult<ChainRow>>,
    /// The next row belongs to the fork's history. An empty window without
    /// this flag means the caller must read the missing row itself.
    pub reached_fork: bool,
}

impl BranchWindow {
    /// Ancestors of the fork form a suffix, even on a merged side that
    /// skips the fork itself. Probe the oldest row, then bisect a crossing.
    pub fn trim(
        mut rows: Vec<HistoryResult<ChainRow>>,
        head: CommitId,
        fork: NodeId,
        mut inherited: impl FnMut(CommitId) -> HistoryResult<bool>,
    ) -> HistoryResult<Self> {
        // An error can only be the final entry. Find the boundary among
        // decoded records first, so even a missing lineage row after the
        // fork can neither hide that boundary nor replace a decode error.
        let decoded = rows.len() - usize::from(rows.last().is_some_and(Result::is_err));
        let mut outside = |index: usize| {
            let row = &rows[index].as_ref().map_err(Clone::clone)?.record;
            if NodeId::Layer(row.base_layer) == fork {
                return Ok(false);
            }
            inherited(row.id)
        };
        let mut end = rows.len();
        if let Some(index) = rows.iter().position(|r| {
            r.as_ref()
                .is_ok_and(|r| NodeId::Commit(r.record.id) == fork)
        }) {
            end = index;
        } else if decoded > 0 && outside(decoded - 1)? {
            let mut start = 0;
            end = decoded - 1;
            while start < end {
                let mid = start + (end - start) / 2;
                if outside(mid)? {
                    end = mid;
                } else {
                    start = mid + 1;
                }
            }
        } else if decoded < end {
            let id = rows[..decoded]
                .last()
                .and_then(|row| row.as_ref().ok()?.record.parent)
                .unwrap_or(head);
            if NodeId::Commit(id) == fork || matches!(inherited(id), Ok(true)) {
                end = decoded;
            }
        }
        let reached_fork = end < rows.len();
        rows.truncate(end);
        Ok(Self { rows, reached_fork })
    }
}
