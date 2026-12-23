//! Sequential read-ahead plan and background prefetch handoff.
use super::*;

/// Next sequential read-ahead step: synchronous before reading, or background.
pub(crate) enum ReadAheadPlan {
    Sync(
        crate::base::streams::StreamId,
        Range<u64>,
        crate::base::cache::SyncGuard,
    ),
    Async(crate::base::streams::StreamId, Range<u64>),
}

impl CanonicalClient {
    pub(crate) fn read_ahead_failed(&self, stream: crate::base::streams::StreamId, planned: u64) {
        if let Ok(mut state) = self.state() {
            state.streams.mark_failed(stream, planned);
        }
    }
    pub(crate) fn schedule_read_ahead(
        &self,
        stream: crate::base::streams::StreamId,
        file_state: FileState,
        range: Range<u64>,
    ) {
        let Ok(mut state) = self.state() else { return };
        if !state.streams.can_schedule(stream, range.start) {
            return;
        }
        let from = range.start.saturating_sub(READ_AHEAD);
        let through = range.end;
        if self
            .cache
            .prefetcher
            .try_schedule(crate::base::cache::PrefetchJob {
                source: self.source.clone(),
                cache: Arc::downgrade(&self.cache),
                stream,
                state: file_state,
                range,
            })
        {
            state.streams.fetched(stream, from, through);
        }
    }
    pub(crate) fn wait_read_ahead(&self, root: ObjectId, start: u64, end: u64) {
        if !self.resident {
            self.cache.prefetcher.wait_if_covering(root, start, end);
        }
    }
    /// Places the chunks of `range` of chunked content `state` that the
    /// cache lacks in the cache, demanded in one upstream batch, and returns
    /// where that stopped: `range.end`, or the first page or chunk past the
    /// cuts. The mapping pages on the way are demanded a level at a time, at
    /// most [`AHEAD_PAGES`] per level, and at most [`AHEAD_IDS`] chunks the
    /// cache lacks are fetched, each named once. Nothing is written anywhere
    /// and no fetched byte is held past the call except in the cache. A
    /// failure fails the read that asked for it.
    pub(crate) fn read_ahead(&self, state: FileState, range: Range<u64>) -> ContentResult<u64> {
        let mut level = vec![Page {
            id: state.mapping_root,
            root: true,
            base: 0,
            bytes: state.logical_len,
            extents: state.extent_count,
            level: state.tree_level,
        }];
        let mut end = range.end;
        let mut reached = Vec::new();
        while !level.is_empty() {
            let mut pages = Vec::with_capacity(level.len().min(AHEAD_PAGES));
            for page in level {
                let page_end = page
                    .base
                    .checked_add(page.bytes)
                    .ok_or(ContentError::LengthOverflow)?;
                if page_end <= range.start || page.base >= end {
                    continue;
                }
                if pages.len() == AHEAD_PAGES {
                    end = page.base;
                    break;
                }
                pages.push(page);
            }
            let ids: Vec<ObjectId> = pages.iter().map(|page| page.id).collect();
            let values = self.read_canonical_shared_batch(&ids)?;
            level = Vec::new();
            for (page, value) in pages.iter().zip(values) {
                let node = decode_node_with_context(&value, page.root)?;
                if node.level() != page.level
                    || node.logical_len() != page.bytes
                    || node.extent_count() != page.extents
                {
                    return Err(ContentError::InvalidRecord("mapping page summary"));
                }
                match node {
                    ExtentNode::Leaf { extents, .. } => {
                        let mut at = page.base;
                        for extent in extents {
                            let next = at
                                .checked_add(u64::from(extent.logical_length()))
                                .ok_or(ContentError::LengthOverflow)?;
                            if at < end && next > range.start {
                                reached.push((at, extent.payload_object_id()));
                            }
                            at = next;
                        }
                    }
                    ExtentNode::Branch { children, .. } => {
                        let child_level = page
                            .level
                            .checked_sub(1)
                            .ok_or(ContentError::MappingDepthExceeded)?;
                        let (mut bytes, mut extents) = (0_u64, 0_u64);
                        for child in children {
                            level.push(Page {
                                id: child.child_object_id,
                                root: false,
                                base: page
                                    .base
                                    .checked_add(bytes)
                                    .ok_or(ContentError::LengthOverflow)?,
                                bytes: child
                                    .cumulative_logical_end
                                    .checked_sub(bytes)
                                    .ok_or(ContentError::InvalidRecord("mapping branch order"))?,
                                extents: child
                                    .cumulative_extent_end
                                    .checked_sub(extents)
                                    .ok_or(ContentError::InvalidRecord("mapping branch order"))?,
                                level: child_level,
                            });
                            bytes = child.cumulative_logical_end;
                            extents = child.cumulative_extent_end;
                        }
                    }
                }
            }
        }
        let mut chunks = Vec::new();
        {
            let (cached, mut seen) = (self.state()?, std::collections::BTreeSet::new());
            for (at, id) in reached {
                if cached.cache.within(id, usize::MAX) || !seen.insert(id) {
                    continue;
                }
                if chunks.len() == AHEAD_IDS {
                    end = at;
                    break;
                }
                chunks.push(id);
            }
        }
        self.fetch_ahead(&chunks)?;
        Ok(end)
    }
    /// After a successful [`Self::read_ahead`] planned up to `planned` for
    /// the read of `root` that ended at `read`: its stream has fetched only
    /// up to `stop`, so the read that passes `stop` reads ahead again. A
    /// failed read-ahead leaves the stream as [`Self::read_through`]
    /// recorded it: nothing is retried.
    pub(crate) fn read_ahead_stopped(
        &self,
        stream: crate::base::streams::StreamId,
        planned: u64,
        read: u64,
        stop: u64,
    ) {
        if let Ok(mut state) = self.state() {
            state.streams.stopped(stream, planned, read, stop);
        }
    }
}
