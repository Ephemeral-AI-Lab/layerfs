//! Ancestry over the history graph: merge base and reachability.
//!
//! A Commit reaches its parent (or, without one, its base Layer) and its
//! second parent; a Layer reaches its parent Layer and the Commit it was
//! published from. A stack's Layers form one chain, so a node's ancestry is
//! its *local* Commits, reached without passing a Layer, plus the ancestry of
//! the newest Layer it reaches. The lineage records (`lineage.rs`) answer the
//! Layer part by height and absorption; only local Commits that no older
//! Layer absorbed are explored, a run segment and a merge at a time. No walk
//! has a budget: answers are exact whatever the history's size.

use super::super::statement::transaction::Transaction;
use super::records::{self, CommitLine, Segment};
use layerfs_history::error::HistoryResult;
use layerfs_history::identity::{CommitId, LayerStackId, NodeId};
use layerfs_history::records::Relation;
use std::collections::HashMap;

enum Line {
    Layer(LayerStackId, i64),
    Commit(CommitLine),
}

impl Line {
    fn read(tx: &Transaction<'_>, node: NodeId) -> HistoryResult<Self> {
        Ok(match node {
            NodeId::Layer(id) => {
                let line = records::layer_line(tx, id)?;
                Self::Layer(line.stack, line.height)
            }
            NodeId::Commit(id) => Self::Commit(records::commit_line(tx, id)?),
        })
    }

    fn stack(&self) -> LayerStackId {
        match self {
            Self::Layer(stack, _) => *stack,
            Self::Commit(line) => line.stack,
        }
    }

    /// Height of the newest Layer in this node's ancestry.
    fn newest(&self) -> i64 {
        match self {
            Self::Layer(_, height) => *height,
            Self::Commit(line) => line.newest,
        }
    }

    /// Order among maximal common ancestors: newest Layer, then deepest
    /// first parent, then smallest identity.
    fn rank(&self, node: NodeId) -> (i64, i64, std::cmp::Reverse<Vec<u8>>) {
        let depth = match self {
            Self::Layer(..) => 0,
            Self::Commit(line) => line.depth,
        };
        (
            self.newest(),
            depth,
            std::cmp::Reverse(node.as_slice().to_vec()),
        )
    }
}

/// True when node `a` is in the ancestry of node `d` (same stack).
fn contains(tx: &Transaction<'_>, a: &Line, d: &Line) -> HistoryResult<bool> {
    contains_with(tx, a, d, |commit, descendant, absorbed| {
        // Regions absorbed below this height lie in Layers that do not hold a.
        let below = [absorbed, descendant.newest + 1];
        records::explore(tx, descendant, &below, |segment| {
            Ok(
                segment.run == commit.run
                    && segment.lo < commit.depth
                    && commit.depth <= segment.hi,
            )
        })
    })
}

/// Check the common lineage shortcuts before choosing how far to walk.
fn contains_with(
    tx: &Transaction<'_>,
    a: &Line,
    d: &Line,
    walk: impl FnOnce(&CommitLine, &CommitLine, i64) -> HistoryResult<bool>,
) -> HistoryResult<bool> {
    let Line::Commit(commit) = a else {
        return Ok(a.newest() <= d.newest());
    };
    if commit.newest > d.newest() {
        return Ok(false);
    }
    // A run is one first-parent path. A deeper Commit on it cannot
    // also be an ancestor of an earlier one, even through a merge.
    if let Line::Commit(other) = d {
        if other.run == commit.run {
            return Ok(commit.depth <= other.depth);
        }
    }
    let absorbed = records::absorbed_height(tx, commit)?;
    if absorbed <= d.newest() {
        return Ok(true);
    }
    let Line::Commit(descendant) = d else {
        return Ok(false);
    };
    walk(commit, descendant, absorbed)
}

/// A fork can prove ancestry through Layers and first parents in the writer.
/// A miss with a Commit head still needs a full walk outside the writer.
pub(crate) fn fork_contains(
    tx: &Transaction<'_>,
    commit: CommitId,
    source: &layerfs_history::records::BranchRecord,
) -> HistoryResult<bool> {
    let target = Line::read(tx, NodeId::Commit(commit))?;
    let Some(head) = source.head_commit else {
        return contains(
            tx,
            &target,
            &Line::read(tx, NodeId::Layer(source.base_layer))?,
        );
    };
    if head == commit {
        return Ok(true);
    }
    let from = Line::read(tx, NodeId::Commit(head))?;
    contains_with(tx, &target, &from, |target, from, _| {
        super::super::graph::commit::first_parent_contains(tx, commit, target, from)
    })
}

/// True when `ancestor` is `descendant` or reachable from it.
pub(crate) fn is_ancestor(
    tx: &Transaction<'_>,
    ancestor: NodeId,
    descendant: NodeId,
) -> HistoryResult<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let (a, d) = (Line::read(tx, ancestor)?, Line::read(tx, descendant)?);
    if a.stack() != d.stack() {
        return Ok(false);
    }
    contains(tx, &a, &d)
}

/// All probes in one window ask about the same fork. Build its local
/// segments lazily, only if the indexed ancestry shortcuts cannot decide.
pub(crate) fn branch_window(
    tx: &Transaction<'_>,
    head: CommitId,
    fork: NodeId,
    rows: Vec<HistoryResult<layerfs_history::ChainRow>>,
) -> HistoryResult<layerfs_history::catalog::listing::BranchWindow> {
    let mut local = None;
    let mut line = None;
    layerfs_history::catalog::listing::BranchWindow::trim(rows, head, fork, |id| {
        let fork = match &line {
            Some(line) => line,
            None => line.insert(Line::read(tx, fork)?),
        };
        let candidate = Line::read(tx, NodeId::Commit(id))?;
        if candidate.stack() != fork.stack() {
            return Ok(false);
        }
        contains_with(tx, &candidate, fork, |commit, _, _| {
            if local.is_none() {
                local = Some(segments(tx, fork, fork.newest() + 1)?);
            }
            Ok(local
                .as_ref()
                .and_then(|runs| runs.get(&commit.run))
                .is_some_and(|s| commit.depth <= s.hi))
        })
    })
}

/// How `left` and `right` stand to each other. Whether one holds the other
/// is asked first, both ways: that walk ends where it finds it. Only for two
/// sides that grew apart their [`merge_base`] is looked for, which goes
/// through all that each reached since its newest Layer. One read
/// transaction reads what these ask in common once.
pub(crate) fn relation(
    tx: &Transaction<'_>,
    left: NodeId,
    right: NodeId,
) -> HistoryResult<Relation> {
    if left == right {
        return Ok(Relation::LeftHolds);
    }
    let line = |node| match node {
        NodeId::Layer(id) => records::ask_layer_line(id),
        NodeId::Commit(id) => records::ask_commit_line(id),
    };
    let tx = &tx.remembering();
    tx.ahead(|| vec![line(right), line(left)])?;
    let (r, l) = (Line::read(tx, right)?, Line::read(tx, left)?);
    if l.stack() == r.stack() {
        if contains(tx, &r, &l)? {
            return Ok(Relation::LeftHolds);
        }
        if contains(tx, &l, &r)? {
            return Ok(Relation::RightHolds);
        }
    }
    Ok(Relation::Diverged(merge_base(tx, left, right)?))
}

/// Each run's deepest explored segment of `start`'s local Commits not
/// absorbed below `below`.
fn segments(
    tx: &Transaction<'_>,
    start: &Line,
    below: i64,
) -> HistoryResult<HashMap<CommitId, Segment>> {
    let mut out = HashMap::new();
    if let Line::Commit(line) = start {
        records::explore(tx, line, &[below], |segment| {
            out.insert(segment.run, segment);
            Ok(false)
        })?;
    }
    Ok(out)
}

/// The newest common ancestor of two nodes.
///
/// Let `F` be the older of the two sides' newest Layers and `S` the side
/// whose newest Layer it is. Their common ancestry is `F`'s ancestry plus the
/// local Commits of `S` not absorbed by `F` that the other side contains;
/// within one run those form a range, so only its top can be maximal. The
/// candidates are those tops and `F`; the maximal ones are kept, and among
/// several (criss-cross) the best [`Line::rank`] wins.
///
/// Which candidates are maximal takes one walk over all the tops' local
/// Commits ([`records::held_by_another`]), not a walk per pair (#243). A top
/// is absorbed only above `F` and every top's newest Layer is at most `F`,
/// so neither `F` nor any top holds a top through a Layer: tops hold each
/// other only as local Commits. `F` is held when a top's newest Layer is
/// `F`; a top that another holds has no newer Layer than that one, so the
/// maximal tops decide it.
pub(crate) fn merge_base(
    tx: &Transaction<'_>,
    left: NodeId,
    right: NodeId,
) -> HistoryResult<Option<NodeId>> {
    if left == right {
        return Ok(Some(left));
    }
    let (l, r) = (Line::read(tx, left)?, Line::read(tx, right)?);
    if l.stack() != r.stack() {
        return Ok(None);
    }
    let stack = l.stack();
    let (small, other) = if l.newest() <= r.newest() {
        (&l, &r)
    } else {
        (&r, &l)
    };
    let floor = small.newest();
    let theirs = segments(tx, other, other.newest() + 1)?;
    let mut tops = Vec::new();
    for segment in segments(tx, small, floor + 1)?.values() {
        let held = records::absorbed_below(tx, segment.run, other.newest() + 1)?
            .max(theirs.get(&segment.run).map_or(0, |s| s.hi));
        let top = segment.hi.min(held);
        if top > segment.lo {
            tops.push((segment.run, top));
        }
    }
    let held = records::held_by_another(tx, &tops, floor + 1)?;
    let mut best: Option<(NodeId, _)> = None;
    let mut consider = |node: NodeId, line: &Line| {
        let rank = line.rank(node);
        if best.as_ref().is_none_or(|(_, best)| rank > *best) {
            best = Some((node, rank));
        }
    };
    let mut layer_held = false;
    for (&(run, top), held) in tops.iter().zip(held) {
        if held {
            continue;
        }
        if let Some(commit) = records::commit_at(tx, run, top)? {
            let line = Line::Commit(records::commit_line(tx, commit)?);
            layer_held |= line.newest() >= floor;
            consider(NodeId::Commit(commit), &line);
        }
    }
    if !layer_held {
        let layer = NodeId::Layer(records::layer_at(tx, stack, floor)?);
        consider(layer, &Line::Layer(stack, floor));
    }
    Ok(best.map(|(node, _)| node))
}
