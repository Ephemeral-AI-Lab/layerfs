//! One history call's rows (#818 H1): each Commit and Layer row a call
//! walks is read once and carried to the steps after it, and each Branch
//! name is read once per call.
//!
//! A walk reads a node, then its parent, then the parent as the next node:
//! the last [`RECENT`] rows are kept, so a node read as a parent is not read
//! again as the next node, nor for its `ref` or `comparedTo`. Saved rows
//! never change, so a held row is the row a read would return. Branch names
//! are kept for the call, at most [`NAMES`] of them: a name met once the
//! memo is full is read each time it is needed (a fresh read, not a retry),
//! so the memo never grows with the Store's history.
//!
//! A walk along first parents ([`Rows::walk`], [`Rows::walked`]) reads its
//! Commits in windows where the Store batches reads (PostgreSQL): 16, 32,
//! 64, then 128 Commits a statement, each with its `history_serial`, never
//! more than the walk's remaining budget (#818 H4). A window's row is the
//! row a read would return; a row that failed to read is that Commit's
//! refusal, met only when the walk reaches it. On SQLite no window is read
//! and the walk reads each row as before.
use super::{super::lookup as args, saved};
use crate::filesystem::tree::visibility::Visibility;
use crate::store::Store;
use layerfs_content::ObjectId;
use layerfs_history::{BranchId, ChainRow, CommitId, HistoryResult, NodeId, NodeRecord};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Rows kept: a node, its parent, its second parent and base Layer, and a
/// few more for a Layer's source Commit.
const RECENT: usize = 8;

/// Branch names kept per call.
const NAMES: usize = 1_024;

/// The window sizes, one after another, then the last for every window
/// after (#818 H4, D5).
const WINDOWS: [usize; 4] = [16, 32, 64, 128];

/// One revision step: the node's root, its parent along persisted first
/// parents (a Layer's source Commit before its parent Layer), and its
/// record as the history calls show it.
pub type Revision = (ObjectId, Option<NodeId>, SdkValue);

/// A Commit has both a time and an optional message. A publication has
/// neither, even when its source Commit has both.
pub(crate) struct RevisionInfo {
    pub(crate) message: Option<String>,
    pub(crate) time: i64,
}

impl RevisionInfo {
    /// Extract only the facts shared by a file history item and a blame
    /// owner. Each call keeps its own checks of related records.
    pub(crate) fn of(record: &NodeRecord) -> Option<Self> {
        match record {
            NodeRecord::Commit(r) => Some(Self {
                message: r.meta.message.clone(),
                time: r.meta.time_ms,
            }),
            NodeRecord::Layer(_) => None,
        }
    }
}

/// The links checked for saved details, in the order they are read.
/// A publication's source is distinct from its parent on main.
#[derive(Default)]
pub(crate) struct Links {
    parent: Option<NodeId>,
    second: Option<NodeId>,
    base: Option<NodeId>,
    source: Option<NodeId>,
    source_branch: Option<BranchId>,
}

impl Links {
    pub(crate) fn of(record: &NodeRecord) -> Self {
        match record {
            NodeRecord::Commit(r) => Self {
                parent: r.parent.map(NodeId::Commit),
                second: r.second_parent,
                base: Some(NodeId::Layer(r.base_layer)),
                ..Self::default()
            },
            NodeRecord::Layer(r) => Self {
                parent: r.parent.map(NodeId::Layer),
                source: r.source_commit.map(NodeId::Commit),
                source_branch: r.source_branch,
                ..Self::default()
            },
        }
    }

    fn previous(&self, provenance: bool) -> Option<NodeId> {
        if provenance {
            self.source.or(self.parent).or(self.base)
        } else {
            self.parent.or(self.base)
        }
    }
}

/// The rows and Branch names one call has read.
pub struct Rows<'a> {
    store: &'a Arc<Store>,
    /// Each held row with its `history_serial` when a window read it.
    recent: VecDeque<(NodeId, NodeRecord, Option<u64>)>,
    names: HashMap<BranchId, Option<String>>,
    /// The rest of the open window, in walk order, each by the Commit the
    /// walk reads there.
    ahead: VecDeque<(CommitId, HistoryResult<ChainRow>)>,
    /// Windows read so far, and the Commits the walk may still read; no
    /// window is read while `budget` is 0.
    windows: usize,
    budget: usize,
}

impl<'a> Rows<'a> {
    pub fn new(store: &'a Arc<Store>) -> Self {
        Self {
            store,
            recent: VecDeque::with_capacity(RECENT),
            names: HashMap::new(),
            ahead: VecDeque::new(),
            windows: 0,
            budget: 0,
        }
    }

    /// The Store the rows are read from.
    pub fn store(&self) -> &'a Arc<Store> {
        self.store
    }

    /// Starts a first-parent walk that reads at most `budget` more rows:
    /// [`Self::walked`] then reads Commits in windows, where the Store
    /// batches reads.
    pub fn walk(&mut self, budget: usize) {
        if self.store.batched_reads() {
            self.budget = budget;
        }
    }

    /// Keeps a row the call read elsewhere (the resolve's), with its
    /// recorded Branch name when that was read too (#818 R5).
    pub fn hold(&mut self, node: NodeId, record: NodeRecord, recorded: Option<Option<String>>) {
        if let (NodeRecord::Commit(commit), Some(name)) = (&record, recorded) {
            if let Some(branch) = commit.meta.branch {
                self.remember(branch, name);
            }
        }
        self.keep(node, record, None);
    }

    fn keep(&mut self, node: NodeId, record: NodeRecord, serial: Option<u64>) {
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back((node, record, serial));
    }

    fn held(&self, node: NodeId) -> Option<usize> {
        self.recent.iter().position(|(held, _, _)| *held == node)
    }

    /// The node's row, refused as [`args::node_record`] refuses.
    pub fn record(&mut self, node: NodeId) -> Result<&NodeRecord> {
        let at = match self.held(node) {
            Some(at) => at,
            None => {
                let record = args::node_record(self.store, node)?;
                self.keep(node, record, None);
                self.recent.len() - 1
            }
        };
        Ok(&self.recent[at].1)
    }

    /// The row of the node a walk reaches next, from the open window when
    /// it holds it, else from a new window ([`Self::walk`]), else read
    /// alone as [`Self::record`] reads it.
    pub fn walked(&mut self, node: NodeId) -> Result<&NodeRecord> {
        if let (None, NodeId::Commit(id)) = (self.held(node), node) {
            if self.ahead.front().is_none_or(|(next, _)| *next != id) {
                self.ahead.clear();
                self.open(id)?;
            }
            if let Some((_, row)) = self.ahead.pop_front() {
                let row = row.map_err(args::history)?;
                self.keep(
                    node,
                    NodeRecord::Commit(Box::new(row.record)),
                    Some(row.serial),
                );
            }
        }
        self.record(node)
    }

    /// The Commits the open window holds after the walk's current node, in
    /// walk order, up to `count`, with their roots: those a walk reads next
    /// if it goes on (#818 H5). It stops at a row that failed to read.
    pub fn upcoming(&self, count: usize) -> Vec<(NodeId, ObjectId)> {
        self.ahead
            .iter()
            .map_while(|(id, row)| {
                row.as_ref()
                    .ok()
                    .map(|row| (NodeId::Commit(*id), row.record.root))
            })
            .take(count)
            .collect()
    }

    /// Reads the window from `head`, sized by the windows read before and
    /// clipped to the walk's budget; none when the budget is spent.
    fn open(&mut self, head: CommitId) -> Result<()> {
        let size = WINDOWS[self.windows.min(WINDOWS.len() - 1)].min(self.budget);
        if size == 0 {
            return Ok(());
        }
        let rows = self
            .store
            .published(|history| history.first_parent_window(head, size))
            .map_err(args::published)?;
        self.windows += 1;
        self.budget -= rows.len().min(self.budget);
        let mut next = Some(head);
        for row in rows {
            let Some(id) = next else { break };
            next = row.as_ref().ok().and_then(|row| row.record.parent);
            self.ahead.push_back((id, row));
        }
        Ok(())
    }

    /// The node's `history_serial` as [`Visibility::node_serial`] reads it,
    /// from the window that read the row when one did.
    pub fn serial(&self, node: NodeId) -> Result<u64> {
        match self.held(node).and_then(|at| self.recent[at].2) {
            Some(serial) => Ok(serial),
            None => Visibility::node_serial(self.store, node),
        }
    }

    /// A Branch's name, without the visibility filter, once per call while
    /// the memo has room.
    pub fn name(&mut self, branch: BranchId) -> Result<Option<String>> {
        if let Some(name) = self.names.get(&branch) {
            return Ok(name.clone());
        }
        let name = saved::branch_name(self.store, branch)?;
        self.remember(branch, name.clone());
        Ok(name)
    }

    /// Keeps a Branch's name while the memo has room.
    fn remember(&mut self, branch: BranchId, name: Option<String>) {
        if self.names.len() < NAMES {
            self.names.insert(branch, name);
        }
    }

    /// Provenance checks the originating Branch before looking at the
    /// path. Branch traversal only follows the parent or base.
    pub(crate) fn previous(&mut self, node: NodeId, provenance: bool) -> Result<Option<NodeId>> {
        let record = self.record(node)?;
        let previous = Links::of(record).previous(provenance);
        if provenance {
            let branch = saved::origin(record);
            self.check_name(branch)?;
        }
        Ok(previous)
    }

    /// A name already in the memo needs no copy when only checking a link.
    fn check_name(&mut self, branch: Option<BranchId>) -> Result<()> {
        if let Some(id) = branch.filter(|id| !self.names.contains_key(id)) {
            self.name(id)?;
        }
        Ok(())
    }

    /// The node's root, provenance parent and full SDK value.
    pub fn revision(&mut self, node: NodeId) -> Result<Revision> {
        let branch = saved::origin(self.record(node)?);
        let branch = branch.map(|id| self.name(id)).transpose()?.flatten();
        // A name lookup leaves the record in the row cache.
        let record = self.record(node)?;
        let value = match record {
            NodeRecord::Commit(r) => args::commit_value(r, branch.as_deref()),
            NodeRecord::Layer(r) => args::layer_value(r, None),
        };
        Ok((record.root(), Links::of(record).previous(true), value))
    }

    /// A full immutable reference with its recorded originating Branch
    /// (`saved::reference`).
    pub fn reference(&mut self, node: NodeId) -> Result<SdkValue> {
        let anchor = saved::Anchor::new(node, self.record(node)?);
        anchor.value(|id| self.name(id))
    }

    /// Read a publication's source before its links, as saved details do.
    fn source_time(&mut self, source: Option<NodeId>) -> Result<Option<i64>> {
        source
            .map(|id| match self.record(id)? {
                NodeRecord::Commit(commit) => Ok(commit.meta.time_ms),
                NodeRecord::Layer(_) => Err(args::failed("Commit row kind")),
            })
            .transpose()
    }

    /// A history match observes the same related rows and Branch refusals
    /// as full details, but returns just the Commit's message and time.
    pub(crate) fn revision_info(&mut self, node: NodeId) -> Result<Option<RevisionInfo>> {
        let record = self.record(node)?;
        let info = RevisionInfo::of(record);
        let branch = saved::origin(record);
        let links = Links::of(record);
        self.check_links(links)?;
        self.check_name(branch)?;
        Ok(info)
    }

    /// Validate the related rows in saved-detail order. The caller checks
    /// the current node's Branch last, or resolves it for the reply.
    pub(crate) fn check_links(&mut self, links: Links) -> Result<()> {
        self.source_time(links.source)?;
        self.check_name(links.source_branch)?;
        let related = [links.parent, links.second, links.base, links.source];
        for id in related.into_iter().flatten() {
            let branch = saved::origin(self.record(id)?);
            self.check_name(branch)?;
        }
        Ok(())
    }

    fn optional(&mut self, node: Option<NodeId>) -> Result<SdkValue> {
        node.map(|node| self.reference(node))
            .transpose()
            .map(|v| v.unwrap_or_default())
    }

    /// Saved details (`saved::record`): publication parent/source and their
    /// times remain distinct.
    pub fn details(&mut self, node: NodeId) -> Result<SdkValue> {
        let record = self.record(node)?;
        let links = Links::of(record);
        let mut fields = match record {
            NodeRecord::Commit(r) => {
                let SdkValue::Map(mut fields) = args::commit_value(r, None) else {
                    unreachable!()
                };
                fields.extend([
                    ("parentRef".into(), self.optional(links.parent)?),
                    ("secondParentRef".into(), self.optional(links.second)?),
                    ("baseLayer".into(), self.optional(links.base)?),
                    ("sourceCommitRef".into(), SdkValue::Null),
                    ("sourceTime".into(), SdkValue::Null),
                    ("timeStatus".into(), SdkValue::text("recorded")),
                ]);
                fields
            }
            NodeRecord::Layer(r) => {
                let r = r.clone();
                let source = self.source_time(links.source)?;
                let source_branch = r.source_branch.map(|id| self.name(id)).transpose()?;
                let value = args::layer_value(&r, source_branch.flatten().as_deref());
                let SdkValue::Map(mut fields) = value else {
                    unreachable!()
                };
                fields.extend([
                    ("parentRef".into(), self.optional(links.parent)?),
                    ("secondParentRef".into(), SdkValue::Null),
                    ("baseLayer".into(), SdkValue::Null),
                    ("sourceCommitRef".into(), self.optional(links.source)?),
                    (
                        "sourceTime".into(),
                        source.map_or(SdkValue::Null, SdkValue::Int),
                    ),
                    ("time".into(), SdkValue::Null),
                    ("timeStatus".into(), SdkValue::text("unavailable")),
                    (
                        "via".into(),
                        SdkValue::text(if r.source_commit.is_some() {
                            "Publish"
                        } else {
                            "Init"
                        }),
                    ),
                    ("message".into(), SdkValue::Null),
                ]);
                fields
            }
        };
        fields.push(("ref".into(), self.reference(node)?));
        Ok(SdkValue::Map(fields))
    }
}
