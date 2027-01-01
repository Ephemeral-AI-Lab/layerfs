//! Path-aware GC pruning and dry-run planning for `project drop-path` (#297).
//!
//! Replaces full-tree per-Commit marker scanning with a flat-arena prefix trie
//! (`PathMarkerTrie`) plus frontier-bucket short-circuiting and subtree
//! memoization:
//! - Commits newer than `max_frontier()` skip marker matching in O(1).
//! - Unmatched directory branches are never descended.
//! - Shared immutable directory roots across Commits in the same active
//!   frontier bucket are traversed once.
//! - Hardlinked files (`namespace_ref_count > 1`) are kept conservatively so
//!   shared content referenced by another path is never released.
//!
//! Note: `#297` removes `project hide-path` and adds `project drop-path` on the
//! public CLI/SDK/Node/MCP surface; per `contribute-to-layerfs` rule 2 that
//! breaking surface change waits for owner `Implementation approval`. This
//! module provides the engine core, dry-run planner, and verification hooks.

use layerfs_content::filesystem::limits::MAXIMUM_TREE_LEVEL;
use layerfs_content::filesystem::tree::directory::{decode_directory_page, DirectoryPage};
use layerfs_content::filesystem::tree::inode::{decode_inode_page, InodePage};
use layerfs_content::filesystem::InodeScope;
use layerfs_content::object::decode_references;
use layerfs_content::object::InodeKind;
use layerfs_content::{ConstructionPolicy, ObjectId, ObjectRole};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::records::PathRemovalRecord;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// Maximum total `u64` inode serials retained in [`DropCollector`]'s memo
/// (131,072 entries = 1 MiB of serials, preventing unbounded Vec growth).
pub const MAX_MEMO_U64_ENTRIES: usize = 131_072;

/// Result of querying a path component against a [`PathMarkerTrie`] node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrieMatch {
    /// Neither this entry nor any descendant is dropped at `serial`.
    NotAffected,
    /// This directory is on a prefix of at least one dropped path at `serial`.
    Traverse(usize),
    /// This entry (and its entire subtree, if a directory) is dropped at `serial`.
    Dropped,
}

/// One node in the arena-allocated [`PathMarkerTrie`].
#[derive(Clone, Debug, Default)]
struct TrieNode {
    /// Active for commits/layers with `serial <= dropped_until` (0 = none).
    dropped_until: u64,
    /// Maximum `frontier_serial` anywhere at or below this node.
    max_subtree_frontier: u64,
    /// Original marker path recorded at this terminal node (if `dropped_until > 0`).
    marker_path: Option<Vec<u8>>,
    /// Child path components sorted by bytes via `BTreeMap`.
    children: BTreeMap<Vec<u8>, usize>,
}

/// Arena-allocated component prefix trie over one project's `path_removed` markers.
#[derive(Clone, Debug)]
pub struct PathMarkerTrie {
    nodes: Vec<TrieNode>,
    marker_count: usize,
    distinct_frontiers: Vec<u64>,
}

impl PathMarkerTrie {
    /// Builds a trie from normalized relative or leading-slash path markers
    /// (e.g. `b"cargo/debug/deps"` or `b"/cargo/debug/deps"`).
    pub fn from_markers(markers: &[PathRemovalRecord]) -> Self {
        let mut trie = Self {
            nodes: vec![TrieNode::default()],
            marker_count: 0,
            distinct_frontiers: Vec::new(),
        };
        let mut frontiers = BTreeSet::new();
        for marker in markers {
            if marker.frontier_serial == 0 {
                continue;
            }
            let parts = split_components(&marker.path);
            if parts.is_empty() {
                continue;
            }
            trie.insert(&parts, marker.frontier_serial, &marker.path);
            frontiers.insert(marker.frontier_serial);
            trie.marker_count += 1;
        }
        trie.distinct_frontiers = frontiers.into_iter().collect();
        trie
    }

    fn insert(&mut self, parts: &[&[u8]], frontier: u64, raw_path: &[u8]) {
        let mut cur = 0usize;
        if frontier > self.nodes[cur].max_subtree_frontier {
            self.nodes[cur].max_subtree_frontier = frontier;
        }
        for part in parts {
            let next = if let Some(&existing) = self.nodes[cur].children.get(*part) {
                existing
            } else {
                let id = self.nodes.len();
                self.nodes.push(TrieNode::default());
                self.nodes[cur].children.insert((*part).to_vec(), id);
                id
            };
            cur = next;
            if frontier > self.nodes[cur].max_subtree_frontier {
                self.nodes[cur].max_subtree_frontier = frontier;
            }
        }
        if frontier > self.nodes[cur].dropped_until || self.nodes[cur].marker_path.is_none() {
            self.nodes[cur].marker_path = Some(raw_path.to_vec());
        }
        if frontier > self.nodes[cur].dropped_until {
            self.nodes[cur].dropped_until = frontier;
        }
    }

    /// Number of valid markers stored in the trie.
    #[inline]
    pub fn marker_count(&self) -> usize {
        self.marker_count
    }

    /// Highest `frontier_serial` across all markers (0 when empty).
    #[inline]
    pub fn max_frontier(&self) -> u64 {
        self.nodes[0].max_subtree_frontier
    }

    /// O(1) check whether any marker can affect a Commit/Layer at `serial`.
    #[inline]
    pub fn may_affect(&self, serial: u64) -> bool {
        self.marker_count > 0 && serial <= self.nodes[0].max_subtree_frontier
    }

    /// Maps `serial` to a canonical frontier bucket id so Commits seeing the
    /// exact same subset of active markers share memoized traversal results.
    ///
    /// Returns `None` when no marker applies to `serial`.
    #[inline]
    pub fn frontier_bucket(&self, serial: u64) -> Option<u64> {
        if !self.may_affect(serial) {
            return None;
        }
        // Smallest distinct frontier >= serial uniquely identifies the active set.
        let idx = self.distinct_frontiers.partition_point(|&f| f < serial);
        self.distinct_frontiers.get(idx).copied()
    }

    /// Advances from trie node `node` along path component `name` at `serial`.
    #[inline]
    pub fn step(&self, node: usize, name: &[u8], serial: u64) -> TrieMatch {
        let Some(&child) = self.nodes[node].children.get(name) else {
            return TrieMatch::NotAffected;
        };
        let entry = &self.nodes[child];
        if entry.max_subtree_frontier < serial {
            return TrieMatch::NotAffected;
        }
        if entry.dropped_until >= serial {
            return TrieMatch::Dropped;
        }
        TrieMatch::Traverse(child)
    }

    /// Tests whether an absolute path is hidden/dropped at `serial` in O(depth).
    pub fn is_dropped(&self, path: &[u8], serial: u64) -> bool {
        if !self.may_affect(serial) {
            return false;
        }
        let mut node = 0usize;
        for part in split_components(path) {
            match self.step(node, part, serial) {
                TrieMatch::NotAffected => return false,
                TrieMatch::Dropped => return true,
                TrieMatch::Traverse(next) => node = next,
            }
        }
        false
    }
}

/// Splits an absolute path into non-empty components without allocating.
pub fn split_components(path: &[u8]) -> Vec<&[u8]> {
    path.split(|&b| b == b'/')
        .filter(|part| !part.is_empty())
        .collect()
}

/// Read-only object accessor used by drop-path traversal and dry-run planning.
pub trait TreeReader {
    /// Returns the authenticated canonical bytes and role for `id`, if present.
    fn canonical(&mut self, id: ObjectId) -> HistoryResult<Option<(ObjectRole, Vec<u8>)>>;
    /// Returns the canonical or stored byte size charged to `id` if present.
    fn object_bytes(&mut self, id: ObjectId) -> HistoryResult<u64>;
}

/// Counters proving traversal pruning efficiency (for tests and benchmarks).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DropWalkCounters {
    /// Commits/Layers skipped in O(1) via `max_frontier()`.
    pub commits_fast_skipped: u64,
    /// Commits/Layers answered from the `(dir_root, inode_root, frontier_bucket)` memo.
    pub commits_memo_hit: u64,
    /// Directory pages decoded during trie-guided traversal.
    pub dir_pages_decoded: u64,
    /// Inode lookups performed for trie-matched entries.
    pub inode_lookups: u64,
    /// Dropped inodes skipped conservatively due to `namespace_ref_count > 1`.
    pub hardlinks_preserved: u64,
}

/// Summary returned by `project drop-path --dry-run`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DropPathPlan {
    /// Normalized marker paths that matched at least one Commit/Layer.
    pub affected_paths: Vec<Vec<u8>>,
    /// Number of retained Commits/Layers holding at least one matched path.
    pub affected_commits: u64,
    /// Distinct inode serials scheduled for release across affected Commits.
    pub dropped_inodes: BTreeSet<u64>,
    /// Bytes reachable ONLY through dropped paths (freeable on next compaction).
    pub reclaimable_bytes: u64,
    /// Bytes referenced by both dropped and retained paths (must survive).
    pub shared_bytes: u64,
    /// Traversal counters.
    pub counters: DropWalkCounters,
}

type MemoKey = (ObjectId, ObjectId, u64);

/// Memoized trie-guided drop-inode collector for one project.
///
/// The memo is keyed by `(dir_root, inode_root, frontier_bucket)` so a shared
/// `dir_root` paired with a newer `inode_root` (e.g. a hardlink added in another
/// directory, bumping `namespace_ref_count` to 2) can never return stale dropped
/// serials. Total cached entries are bounded by [`MAX_MEMO_U64_ENTRIES`] with
/// FIFO eviction.
pub struct DropCollector<'a> {
    trie: &'a PathMarkerTrie,
    memo: BTreeMap<MemoKey, Arc<[u64]>>,
    memo_order: VecDeque<MemoKey>,
    memo_u64s: usize,
    matched_paths: BTreeSet<Vec<u8>>,
    /// Counters accumulated across all Commits/Layers visited.
    pub counters: DropWalkCounters,
}

impl<'a> DropCollector<'a> {
    /// Creates a collector backed by `trie`.
    pub fn new(trie: &'a PathMarkerTrie) -> Self {
        Self {
            trie,
            memo: BTreeMap::new(),
            memo_order: VecDeque::new(),
            memo_u64s: 0,
            matched_paths: BTreeSet::new(),
            counters: DropWalkCounters::default(),
        }
    }

    /// Marker paths that matched at least one dropped inode during traversal.
    pub fn matched_paths(&self) -> Vec<Vec<u8>> {
        self.matched_paths.iter().cloned().collect()
    }

    /// Total `u64` inode serials currently resident in the bounded memo.
    pub fn memo_u64_entries(&self) -> usize {
        self.memo_u64s
    }

    fn insert_memo(&mut self, key: MemoKey, value: Arc<[u64]>) {
        let cost = value.len().max(1);
        if cost > MAX_MEMO_U64_ENTRIES {
            return;
        }
        if let Some(prev) = self.memo.remove(&key) {
            self.memo_u64s = self.memo_u64s.saturating_sub(prev.len().max(1));
            self.memo_order.retain(|k| k != &key);
        }
        while self.memo_u64s.saturating_add(cost) > MAX_MEMO_U64_ENTRIES {
            let Some(oldest) = self.memo_order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.memo.remove(&oldest) {
                self.memo_u64s = self.memo_u64s.saturating_sub(evicted.len().max(1));
            }
        }
        self.memo_u64s = self.memo_u64s.saturating_add(cost);
        self.memo_order.push_back(key);
        self.memo.insert(key, value);
    }

    /// Collects all inode serials dropped under `trie` for one Commit/Layer
    /// whose root directory is `dir_root` and inode table root is `inode_root`.
    ///
    /// Returns an empty slice when no marker applies (`serial > max_frontier`).
    pub fn dropped_inodes_arc(
        &mut self,
        reader: &mut dyn TreeReader,
        dir_root: ObjectId,
        inode_root: ObjectId,
        serial: u64,
    ) -> HistoryResult<Arc<[u64]>> {
        let Some(bucket) = self.trie.frontier_bucket(serial) else {
            self.counters.commits_fast_skipped += 1;
            return Ok(Arc::from([]));
        };
        let key = (dir_root, inode_root, bucket);
        if let Some(cached) = self.memo.get(&key) {
            self.counters.commits_memo_hit += 1;
            return Ok(Arc::clone(cached));
        }
        let mut out = BTreeSet::new();
        self.walk_trie_dir(reader, dir_root, inode_root, 0, bucket, 0, &mut out)?;
        let slice: Arc<[u64]> = out.into_iter().collect::<Vec<_>>().into();
        self.insert_memo(key, Arc::clone(&slice));
        Ok(slice)
    }

    /// Convenience wrapper returning an owned `Vec<u64>`.
    pub fn dropped_inodes(
        &mut self,
        reader: &mut dyn TreeReader,
        dir_root: ObjectId,
        inode_root: ObjectId,
        serial: u64,
    ) -> HistoryResult<Vec<u64>> {
        Ok(self
            .dropped_inodes_arc(reader, dir_root, inode_root, serial)?
            .to_vec())
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_trie_dir(
        &mut self,
        reader: &mut dyn TreeReader,
        dir_root: ObjectId,
        inode_root: ObjectId,
        trie_node: usize,
        serial: u64,
        depth: u8,
        out: &mut BTreeSet<u64>,
    ) -> HistoryResult<()> {
        if depth > MAXIMUM_TREE_LEVEL {
            return Err(HistoryError::Integrity("drop-path directory depth"));
        }
        let Some((role, bytes)) = reader.canonical(dir_root)? else {
            return Ok(());
        };
        if !matches!(
            role,
            ObjectRole::DirectoryLeaf | ObjectRole::DirectoryBranch
        ) {
            return Err(HistoryError::Integrity("drop-path directory role"));
        }
        self.counters.dir_pages_decoded += 1;
        let page = decode_directory_page(&bytes)
            .map_err(|_| HistoryError::Integrity("drop-path directory decode"))?;
        match page {
            DirectoryPage::Leaf { entries } => {
                let trie_children = &self.trie.nodes[trie_node].children;
                if trie_children.len() * 4 < entries.len() {
                    // Few active markers vs wide leaf: binary-search each key in O(k log E).
                    for (key, &child_trie) in trie_children {
                        let entry = &self.trie.nodes[child_trie];
                        if entry.max_subtree_frontier < serial {
                            continue;
                        }
                        let Ok(idx) =
                            entries.binary_search_by(|(n, _)| n.as_bytes().cmp(key.as_slice()))
                        else {
                            continue;
                        };
                        let child_ino = entries[idx].1;
                        if entry.dropped_until >= serial {
                            let before = out.len();
                            self.collect_dropped_inode(
                                reader,
                                inode_root,
                                child_ino,
                                depth.saturating_add(1),
                                out,
                            )?;
                            if out.len() > before {
                                if let Some(path) = entry.marker_path.as_ref() {
                                    self.matched_paths.insert(path.clone());
                                }
                            }
                        } else if let Some((InodeKind::Directory, sub_dir, _)) =
                            self.lookup_inode(reader, inode_root, child_ino)?
                        {
                            self.walk_trie_dir(
                                reader,
                                sub_dir,
                                inode_root,
                                child_trie,
                                serial,
                                depth.saturating_add(1),
                                out,
                            )?;
                        }
                    }
                } else {
                    for (name, child_ino) in entries {
                        match self.trie.step(trie_node, name.as_bytes(), serial) {
                            TrieMatch::NotAffected => {}
                            TrieMatch::Dropped => {
                                let child_trie = self.trie.nodes[trie_node]
                                    .children
                                    .get(name.as_bytes())
                                    .copied();
                                let before = out.len();
                                self.collect_dropped_inode(
                                    reader,
                                    inode_root,
                                    child_ino,
                                    depth.saturating_add(1),
                                    out,
                                )?;
                                if out.len() > before {
                                    if let Some(path) = child_trie
                                        .and_then(|id| self.trie.nodes[id].marker_path.as_ref())
                                    {
                                        self.matched_paths.insert(path.clone());
                                    }
                                }
                            }
                            TrieMatch::Traverse(next_node) => {
                                if let Some((InodeKind::Directory, sub_dir, _)) =
                                    self.lookup_inode(reader, inode_root, child_ino)?
                                {
                                    self.walk_trie_dir(
                                        reader,
                                        sub_dir,
                                        inode_root,
                                        next_node,
                                        serial,
                                        depth.saturating_add(1),
                                        out,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
            DirectoryPage::Branch { children, .. } => {
                // Binary-search only the child pages that can hold an active
                // trie edge (O(k log B) instead of decoding all B sibling pages).
                let mut visited = BTreeSet::new();
                for (key, &child_trie) in &self.trie.nodes[trie_node].children {
                    if self.trie.nodes[child_trie].max_subtree_frontier < serial {
                        continue;
                    }
                    // LayerFS B-tree branches store upper-bound (max) separators.
                    let pos = children.partition_point(|(k, _)| k.as_bytes() < key.as_slice());
                    if pos >= children.len() {
                        continue;
                    }
                    let child_page = children[pos].1;
                    if visited.insert(child_page) {
                        self.walk_trie_dir(
                            reader,
                            child_page,
                            inode_root,
                            trie_node,
                            serial,
                            depth.saturating_add(1),
                            out,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Adds `ino` (and every descendant inode if `ino` is a directory) to `out`.
    /// Hardlinked files (`namespace_ref_count > 1`) are conservatively skipped.
    fn collect_dropped_inode(
        &mut self,
        reader: &mut dyn TreeReader,
        inode_root: ObjectId,
        ino: u64,
        depth: u8,
        out: &mut BTreeSet<u64>,
    ) -> HistoryResult<()> {
        if depth > MAXIMUM_TREE_LEVEL {
            return Err(HistoryError::Integrity("drop-path directory depth"));
        }
        let Some((kind, content_root, ref_count)) = self.lookup_inode(reader, inode_root, ino)?
        else {
            return Ok(());
        };
        if kind != InodeKind::Directory && ref_count > 1 {
            self.counters.hardlinks_preserved += 1;
            return Ok(());
        }
        if !out.insert(ino) {
            return Ok(());
        }
        if kind == InodeKind::Directory {
            self.collect_entire_dir(reader, content_root, inode_root, depth, out)?;
        }
        Ok(())
    }

    /// Batched Inode B-tree lookup for sorted `inodes` (one read per visited page
    /// instead of one root-to-leaf descent per inode).
    fn lookup_inodes_sorted(
        &mut self,
        reader: &mut dyn TreeReader,
        page_id: ObjectId,
        sorted_inos: &[u64],
        depth: u8,
        out: &mut Vec<(u64, InodeKind, ObjectId, Option<ObjectId>, u64)>,
    ) -> HistoryResult<()> {
        if sorted_inos.is_empty() {
            return Ok(());
        }
        if depth > MAXIMUM_TREE_LEVEL {
            return Err(HistoryError::Integrity("drop-path inode depth"));
        }
        let Some((role, bytes)) = reader.canonical(page_id)? else {
            return Ok(());
        };
        if !matches!(role, ObjectRole::InodeLeaf | ObjectRole::InodeBranch) {
            return Err(HistoryError::Integrity("drop-path inode role"));
        }
        match decode_inode_page(&bytes)
            .map_err(|_| HistoryError::Integrity("drop-path inode decode"))?
        {
            InodePage::Leaf { entries } => {
                self.counters.inode_lookups += sorted_inos.len() as u64;
                for &target in sorted_inos {
                    if let Ok(idx) = entries.binary_search_by_key(&target, |(k, _)| *k) {
                        let v = entries[idx].1;
                        out.push((
                            target,
                            v.kind,
                            v.content_root,
                            v.metadata_root.root(),
                            v.namespace_ref_count,
                        ));
                    }
                }
            }
            InodePage::Branch { children, .. } => {
                let mut start = 0usize;
                for (sep, child_id) in children {
                    let end = start + sorted_inos[start..].partition_point(|&k| k <= sep);
                    if end > start {
                        self.lookup_inodes_sorted(
                            reader,
                            child_id,
                            &sorted_inos[start..end],
                            depth.saturating_add(1),
                            out,
                        )?;
                        start = end;
                        if start == sorted_inos.len() {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn collect_entire_dir(
        &mut self,
        reader: &mut dyn TreeReader,
        dir_page: ObjectId,
        inode_root: ObjectId,
        depth: u8,
        out: &mut BTreeSet<u64>,
    ) -> HistoryResult<()> {
        if depth > MAXIMUM_TREE_LEVEL {
            return Err(HistoryError::Integrity("drop-path subtree depth"));
        }
        let Some((role, bytes)) = reader.canonical(dir_page)? else {
            return Ok(());
        };
        if !matches!(
            role,
            ObjectRole::DirectoryLeaf | ObjectRole::DirectoryBranch
        ) {
            return Err(HistoryError::Integrity("drop-path subtree role"));
        }
        self.counters.dir_pages_decoded += 1;
        match decode_directory_page(&bytes)
            .map_err(|_| HistoryError::Integrity("drop-path subtree decode"))?
        {
            DirectoryPage::Leaf { entries } => {
                let mut child_inos: Vec<u64> = entries.into_iter().map(|(_, ino)| ino).collect();
                child_inos.sort_unstable();
                child_inos.dedup();
                let mut resolved = Vec::with_capacity(child_inos.len());
                self.lookup_inodes_sorted(reader, inode_root, &child_inos, 0, &mut resolved)?;
                for (ino, kind, content_root, _, ref_count) in resolved {
                    if kind != InodeKind::Directory && ref_count > 1 {
                        self.counters.hardlinks_preserved += 1;
                        continue;
                    }
                    if out.insert(ino) && kind == InodeKind::Directory {
                        self.collect_entire_dir(
                            reader,
                            content_root,
                            inode_root,
                            depth.saturating_add(1),
                            out,
                        )?;
                    }
                }
            }
            DirectoryPage::Branch { children, .. } => {
                for (_, child_page) in children {
                    self.collect_entire_dir(
                        reader,
                        child_page,
                        inode_root,
                        depth.saturating_add(1),
                        out,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn lookup_inode(
        &mut self,
        reader: &mut dyn TreeReader,
        mut page_id: ObjectId,
        target_ino: u64,
    ) -> HistoryResult<Option<(InodeKind, ObjectId, u64)>> {
        self.counters.inode_lookups += 1;
        let mut depth = 0u8;
        loop {
            if depth > MAXIMUM_TREE_LEVEL {
                return Err(HistoryError::Integrity("drop-path inode depth"));
            }
            depth = depth.saturating_add(1);
            let Some((role, bytes)) = reader.canonical(page_id)? else {
                return Ok(None);
            };
            if !matches!(role, ObjectRole::InodeLeaf | ObjectRole::InodeBranch) {
                return Err(HistoryError::Integrity("drop-path inode role"));
            }
            match decode_inode_page(&bytes)
                .map_err(|_| HistoryError::Integrity("drop-path inode decode"))?
            {
                InodePage::Leaf { entries } => {
                    return Ok(entries
                        .binary_search_by_key(&target_ino, |(k, _)| *k)
                        .ok()
                        .map(|idx| {
                            let v = entries[idx].1;
                            (v.kind, v.content_root, v.namespace_ref_count)
                        }));
                }
                InodePage::Branch { children, .. } => {
                    // LayerFS inode branches store upper-bound (max) separators.
                    let pos = children.partition_point(|(k, _)| *k < target_ino);
                    if pos >= children.len() {
                        return Ok(None);
                    }
                    page_id = children[pos].1;
                }
            }
        }
    }
}

/// Computes the exact intersection of dropped inodes per `InodeLeaf` across
/// commits: if any commit retains an inode unfiltered, it leaves the skip set.
pub fn intersect_skip_inodes(
    current: &mut BTreeMap<ObjectId, BTreeSet<u64>>,
    unfiltered: &mut BTreeSet<ObjectId>,
    inode_leaf: ObjectId,
    dropped_for_commit: &[u64],
) {
    if unfiltered.contains(&inode_leaf) {
        return;
    }
    if dropped_for_commit.is_empty() {
        current.remove(&inode_leaf);
        unfiltered.insert(inode_leaf);
        return;
    }
    let commit_set: BTreeSet<u64> = dropped_for_commit.iter().copied().collect();
    match current.get_mut(&inode_leaf) {
        Some(existing) => {
            existing.retain(|ino| commit_set.contains(ino));
            if existing.is_empty() {
                current.remove(&inode_leaf);
                unfiltered.insert(inode_leaf);
            }
        }
        None => {
            current.insert(inode_leaf, commit_set);
        }
    }
}

/// Returns `true` when `store verify` / `project verify` may treat `missing_child`
/// referenced from `parent_inode_leaf` as expected dropped content rather than
/// corruption.
pub fn is_expected_dropped_child(
    skip_map: &BTreeMap<ObjectId, BTreeSet<u64>>,
    parent_inode_leaf: ObjectId,
    inode_serial: u64,
) -> bool {
    skip_map
        .get(&parent_inode_leaf)
        .is_some_and(|set| set.contains(&inode_serial))
}

/// Computes a read-only dry-run plan for `project drop-path --dry-run` (#297).
///
/// `commits` lists `(history_serial, dir_root, inode_root)` for retained Commits
/// and Layers of the project. `retained_elsewhere` lists object ids kept live by
/// other paths, Branches, or projects (caller may compute from the unfiltered
/// closure of non-dropped roots).
fn collect_object_closure(
    reader: &mut dyn TreeReader,
    root: ObjectId,
    visited: &mut BTreeSet<ObjectId>,
) -> HistoryResult<()> {
    let policy = ConstructionPolicy::frozen_default();
    let scope = InodeScope::from_object(root);
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some((role, bytes)) = reader.canonical(id)? else {
            continue;
        };
        if matches!(
            role,
            ObjectRole::FileState
                | ObjectRole::ExtentBranch
                | ObjectRole::ExtentLeaf
                | ObjectRole::AttributeBranch
                | ObjectRole::AttributeLeaf
        ) {
            let refs = decode_references(role, &bytes, policy, scope)
                .map_err(|_| HistoryError::Integrity("drop-path object closure decode"))?;
            for child in refs {
                if !visited.contains(&child) {
                    stack.push(child);
                }
            }
        }
    }
    Ok(())
}

/// Computes a read-only dry-run plan for `project drop-path --dry-run` (#297).
///
/// `commits` lists `(history_serial, dir_root, inode_root)` for retained Commits
/// and Layers of the project. `retained_elsewhere` lists object ids kept live by
/// other paths, Branches, or projects (caller may compute from the unfiltered
/// closure of non-dropped roots).
pub fn plan_drop_path(
    reader: &mut dyn TreeReader,
    markers: &[PathRemovalRecord],
    commits: &[(u64, ObjectId, ObjectId)],
    retained_elsewhere: &BTreeSet<ObjectId>,
) -> HistoryResult<DropPathPlan> {
    let trie = PathMarkerTrie::from_markers(markers);
    let mut collector = DropCollector::new(&trie);
    let mut plan = DropPathPlan::default();
    // Deduplicate `(inode_root, dropped_set)` lookups so memo hits across commits
    // sharing the same roots do not re-descend the inode B-tree.
    let mut by_inode_root: BTreeMap<ObjectId, BTreeSet<u64>> = BTreeMap::new();
    for &(serial, dir_root, inode_root) in commits {
        let dropped = collector.dropped_inodes_arc(reader, dir_root, inode_root, serial)?;
        if dropped.is_empty() {
            continue;
        }
        plan.affected_commits += 1;
        let slot = by_inode_root.entry(inode_root).or_default();
        for &ino in dropped.iter() {
            plan.dropped_inodes.insert(ino);
            slot.insert(ino);
        }
    }
    plan.affected_paths = collector.matched_paths();
    let mut candidate_objects = BTreeSet::new();
    for (inode_root, ino_set) in by_inode_root {
        let sorted_inos: Vec<u64> = ino_set.into_iter().collect();
        let mut resolved = Vec::with_capacity(sorted_inos.len());
        collector.lookup_inodes_sorted(reader, inode_root, &sorted_inos, 0, &mut resolved)?;
        for (_, kind, content_root, meta_root, ref_count) in resolved {
            if kind != InodeKind::Directory && ref_count > 1 {
                continue;
            }
            if kind != InodeKind::Directory {
                collect_object_closure(reader, content_root, &mut candidate_objects)?;
            } else {
                candidate_objects.insert(content_root);
            }
            if let Some(mroot) = meta_root {
                collect_object_closure(reader, mroot, &mut candidate_objects)?;
            }
        }
    }
    for obj in candidate_objects {
        let bytes = reader.object_bytes(obj)?;
        if retained_elsewhere.contains(&obj) {
            plan.shared_bytes = plan.shared_bytes.saturating_add(bytes);
        } else {
            plan.reclaimable_bytes = plan.reclaimable_bytes.saturating_add(bytes);
        }
    }
    plan.counters = collector.counters;
    Ok(plan)
}
