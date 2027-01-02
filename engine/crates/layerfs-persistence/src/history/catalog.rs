//! shared backend history catalog contract delegation.
use super::{
    counters::allocation,
    graph::{branch, commit, layerstack, merge},
    index::hints,
    lineage::ancestry,
    provider::HistoryProvider,
};
use layerfs_history::catalog::listing::{BranchWindow, CommitList, ListPosition};
use layerfs_history::*;

impl HistoryProvider {
    /// Publish a project's genesis and its first Branch in one transaction.
    /// A failed fork must leave neither the stack name nor the genesis visible.
    pub fn initialize_project(
        &self,
        request: &StackInitialization,
        branch: BranchId,
        name: HistoryName,
    ) -> HistoryResult<(LayerStackRecord, BranchSnapshot)> {
        self.write(|tx| {
            let stack = layerstack::initialize_layerstack(tx, request)?;
            let first = branch::fork(
                tx,
                &ForkRequest {
                    stack: stack.id,
                    branch,
                    name,
                    source: ForkSource::Layer(stack.head_layer),
                },
                None,
            )?
            .break_value()
            .ok_or(HistoryError::Integrity("genesis fork"))?;
            Ok((stack, first))
        })
    }
}

impl HistoryCatalog for HistoryProvider {
    fn query_authenticator(&self, payload: &[u8]) -> HistoryResult<[u8; 32]> {
        layerfs_history::catalog::query::authenticate_query(
            &self.cursor_key,
            self.catalog_id,
            self.incarnation,
            payload,
        )
    }
    fn statistics(&self) -> HistoryResult<StoreStatistics> {
        HistoryProvider::statistics(self)
    }
    fn record_init(&self, totals: &InitStatistics) -> HistoryResult<()> {
        HistoryProvider::record_init(self, totals)
    }
    fn record_bindings(&self, rows: &[BindingHint]) -> HistoryResult<()> {
        self.write_admit(|tx| hints::record(tx, rows))
    }
    fn record_overflow_bindings(&self, rows: &[BindingHint]) -> HistoryResult<()> {
        if let crate::backend::Engine::Postgres(session) = &self.engine {
            if let Some(blocks) = hints::overflow_blocks(rows) {
                if crate::backend::postgresql::history::binding_append::eligible(session)? {
                    return crate::backend::postgresql::history::binding_append::run(
                        session, blocks,
                    )
                    .map_err(Into::into);
                }
            }
        }
        self.record_bindings(rows)
    }
    fn bindings_of(&self, child: u64) -> HistoryResult<Vec<BindingHint>> {
        self.read(|tx| hints::of(tx, child))
    }
    fn bindings_of_many(
        &self,
        children: &[u64],
    ) -> HistoryResult<std::collections::BTreeMap<u64, Vec<BindingHint>>> {
        if children.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        let mut read = hints::Many::of(children);
        while read.left() {
            self.read_statement(|tx| hints::of_many(tx, &mut read))?;
        }
        Ok(read.found())
    }
    fn node_roots(
        &self,
        nodes: &[NodeId],
    ) -> HistoryResult<std::collections::BTreeMap<NodeId, layerfs_content::ObjectId>> {
        let mut commits: Vec<CommitId> = Vec::new();
        let mut layers: Vec<LayerId> = Vec::new();
        for &node in nodes {
            match node {
                NodeId::Commit(id) => commits.push(id),
                NodeId::Layer(id) => layers.push(id),
            }
        }
        commits.sort_unstable();
        commits.dedup();
        layers.sort_unstable();
        layers.dedup();
        let mut out = std::collections::BTreeMap::new();
        if let crate::backend::Engine::Postgres(session) = &self.engine {
            use crate::backend::postgresql::session::transaction::READ_FLIGHT_BYTES;
            // Each ID can return one fixed-size ID/root row. Allow room
            // for row framing, encoded input and fixed flight overhead.
            const NODE_REPLY_BYTES: u64 = 128;
            const MAX_FLIGHT_NODES: u64 = READ_FLIGHT_BYTES / 256 - 16;
            let count = commits.len().saturating_add(layers.len()) as u64;
            if session.paired_immutable_reads
                && !commits.is_empty()
                && !layers.is_empty()
                && count <= MAX_FLIGHT_NODES
            {
                let commit_bytes: Vec<Vec<u8>> =
                    commits.iter().map(|id| id.as_slice().to_vec()).collect();
                let layer_bytes: Vec<Vec<u8>> =
                    layers.iter().map(|id| id.as_slice().to_vec()).collect();
                let commit_bound = commit_bytes.iter().map(|b| b.len() as u64).sum();
                let layer_bound = layer_bytes.iter().map(|b| b.len() as u64).sum();
                let (commit_rows, layer_rows) =
                    session.read_immutable(|tx| -> HistoryResult<_> {
                        use crate::backend::postgresql::history::statements;
                        use crate::backend::postgresql::session::transaction::TypedQuery;
                        let c_sql = statements::arrays("commit_roots_by_ids")
                            .ok_or(crate::backend::error::BackendError::Integrity)?
                            .replace("{s}", tx.schema);
                        let l_sql = statements::arrays("layer_roots_by_ids")
                            .ok_or(crate::backend::error::BackendError::Integrity)?
                            .replace("{s}", tx.schema);
                        let queries = [
                            TypedQuery {
                                sql: &c_sql,
                                params: &[&commit_bytes],
                                bytes: commit_bound,
                                reply_bytes: commits.len() as u64 * NODE_REPLY_BYTES,
                            },
                            TypedQuery {
                                sql: &l_sql,
                                params: &[&layer_bytes],
                                bytes: layer_bound,
                                reply_bytes: layers.len() as u64 * NODE_REPLY_BYTES,
                            },
                        ];
                        let mut replies = tx.typed_flight(&queries)?.into_iter();
                        let c_rows = replies
                            .next()
                            .ok_or(crate::backend::error::BackendError::Integrity)??;
                        let l_rows = replies
                            .next()
                            .ok_or(crate::backend::error::BackendError::Integrity)??;
                        Ok((c_rows, l_rows))
                    })?;
                for row in commit_rows {
                    let id_bytes: Vec<u8> = row
                        .try_get(0)
                        .map_err(|_| layerfs_history::HistoryError::Integrity("Commit id"))?;
                    let root_bytes: Vec<u8> = row
                        .try_get(1)
                        .map_err(|_| layerfs_history::HistoryError::Integrity("Commit root"))?;
                    let id = CommitId::from_slice(&id_bytes)?;
                    let root = layerfs_content::ObjectId::from_bytes(&root_bytes)
                        .map_err(|_| layerfs_history::HistoryError::Integrity("Commit root"))?;
                    out.insert(NodeId::Commit(id), root);
                }
                for row in layer_rows {
                    let id_bytes: Vec<u8> = row
                        .try_get(0)
                        .map_err(|_| layerfs_history::HistoryError::Integrity("Layer id"))?;
                    let root_bytes: Vec<u8> = row
                        .try_get(1)
                        .map_err(|_| layerfs_history::HistoryError::Integrity("Layer root"))?;
                    let id = LayerId::from_slice(&id_bytes)?;
                    let root = layerfs_content::ObjectId::from_bytes(&root_bytes)
                        .map_err(|_| layerfs_history::HistoryError::Integrity("Layer root"))?;
                    out.insert(NodeId::Layer(id), root);
                }
                return Ok(out);
            }
        }
        if !commits.is_empty() {
            out.extend(self.read_statement(|tx| commit_roots(tx, &commits))?);
        }
        if !layers.is_empty() {
            out.extend(self.read_statement(|tx| layer_roots(tx, &layers))?);
        }
        Ok(out)
    }
    fn record_file_digests(&self, rows: &[layerfs_history::FileDigest]) -> HistoryResult<()> {
        // A window of only small files records nothing: no write transaction,
        // so no lane row and no round trips (#768).
        if rows.iter().all(|row| row.length < self.digest_floor) {
            return Ok(());
        }
        self.write_admit(|tx| super::index::digests::record(tx, rows, self.digest_floor))
    }
    fn file_roots(&self, contents: &[([u8; 32], u64)]) -> HistoryResult<Vec<Option<[u8; 32]>>> {
        super::index::digests::roots(self, contents)
    }
    fn catalog_id(&self) -> CatalogId {
        self.catalog_id
    }

    fn incarnation(&self) -> u64 {
        self.incarnation
    }

    fn layer_stack(&self, id: LayerStackId) -> HistoryResult<Option<LayerStackRecord>> {
        self.read_statement_once(|tx| layerstack::layer_stack(tx, id))
    }

    fn layer_stacks(&self, page: &Page) -> HistoryResult<PageResult<LayerStackRecord>> {
        self.read(|tx| {
            layerstack::layer_stacks(
                tx,
                self.catalog_id,
                self.incarnation,
                &self.cursor_key,
                page,
            )
        })
    }

    // One statement (#96): a Sandbox's reach check finds its project.
    fn layer_stack_named(&self, name: &HistoryName) -> HistoryResult<Option<LayerStackRecord>> {
        self.read_statement(|tx| layerstack::layer_stack_named(tx, name))
    }

    // The collision statement reads the retired/deleted holder on purpose.
    fn layer_stack_name_taken(
        &self,
        name: &HistoryName,
    ) -> HistoryResult<Option<layerfs_history::error::NameTakenState>> {
        self.read(|tx| layerstack::name_taken(tx, name))
    }

    fn branch(&self, id: BranchId) -> HistoryResult<Option<BranchRecord>> {
        self.read_statement_once(|tx| branch::branch(tx, id))
    }

    // One statement, no visibility filter: rendering keeps a retired Branch.
    fn branch_any(&self, id: BranchId) -> HistoryResult<Option<BranchRecord>> {
        self.read_statement(|tx| branch::branch_any(tx, id))
    }

    fn branch_named(
        &self,
        stack: LayerStackId,
        name: &HistoryName,
    ) -> HistoryResult<Option<BranchRecord>> {
        // One statement (#818 R1): one fenced autocommit read on PostgreSQL.
        self.read_statement(|tx| branch::branch_named(tx, stack, name))
    }

    fn branch_snapshot(&self, id: BranchId) -> HistoryResult<Option<BranchSnapshot>> {
        self.read_statement(|tx| branch::branch_snapshot(tx, id))
    }

    fn branch_snapshot_with_stack_name(
        &self,
        id: BranchId,
    ) -> HistoryResult<Option<(BranchSnapshot, HistoryName)>> {
        self.read_mount_statement(|tx| branch::branch_snapshot_with_stack_name(tx, id))
    }

    fn branch_snapshot_named(
        &self,
        stack: &HistoryName,
        branch: &HistoryName,
    ) -> HistoryResult<NamedSnapshot> {
        self.read_mount_statement(|tx| branch::branch_snapshot_named(tx, stack, branch))
    }

    fn read_context(
        &self,
        project: &HistoryName,
        target: &ContextTarget,
    ) -> HistoryResult<ReadContext> {
        match &self.engine {
            // One fenced statement (#818 R5).
            crate::backend::Engine::Postgres(_) => {
                self.read_statement(|tx| branch::read_context(tx, project, target))
            }
            // Today's statements in today's order: the default's body.
            crate::backend::Engine::Sqlite(_) => {
                layerfs_history::catalog::read_context_serial(self, project, target)
            }
        }
    }

    fn branches(
        &self,
        stack: LayerStackId,
        page: &Page,
    ) -> HistoryResult<PageResult<BranchRecord>> {
        self.read(|tx| {
            branch::branches(
                tx,
                self.catalog_id,
                self.incarnation,
                &self.cursor_key,
                stack,
                page,
            )
        })
    }

    fn branches_from(
        &self,
        stack: LayerStackId,
        from: &str,
        inclusive: bool,
        limit: u16,
    ) -> HistoryResult<Vec<BranchRecord>> {
        match &self.engine {
            // Single fenced autocommit snapshot (layerfs-project#290 R2).
            crate::backend::Engine::Postgres(_) => self.read_statement_once(|tx| {
                branch::branches_from_checked(tx, stack, from, inclusive, limit)
            }),
            crate::backend::Engine::Sqlite(_) => {
                self.read(|tx| branch::branches_from(tx, stack, from, inclusive, limit))
            }
        }
    }

    fn nodes_between(
        &self,
        stack: LayerStackId,
        low: &[u8; 33],
        high: &[u8; 33],
    ) -> HistoryResult<(Option<NodeId>, u64)> {
        use super::index::identity_range::nodes_between;
        self.read_statement_once(|tx| nodes_between(tx, stack, low, high))
    }

    // One statement each (#95): a Commit's `logical.known` reads one row.
    fn commit(&self, id: CommitId) -> HistoryResult<Option<CommitRecord>> {
        self.read_statement(|tx| commit::commit(tx, id))
    }

    // A lost publication reply's one lookup (#776 R1): rare, so a read
    // transaction rather than a schema-qualified one-statement read.
    fn commit_by_attempt(&self, attempt: CommitAttempt) -> HistoryResult<Option<CommitRecord>> {
        self.read(|tx| commit::commit_by_attempt(tx, attempt))
    }

    fn layer(&self, id: LayerId) -> HistoryResult<Option<LayerRecord>> {
        self.read_statement(|tx| layerstack::layer(tx, id))
    }

    fn commit_history(
        &self,
        request: &CommitHistoryRequest,
    ) -> HistoryResult<PageResult<CommitRecord>> {
        self.read(|tx| {
            commit::commit_history(
                tx,
                self.catalog_id,
                self.incarnation,
                &self.cursor_key,
                request,
            )
        })
    }

    fn overwritten(
        &self,
        layer: LayerId,
        position: u64,
        limit: u16,
    ) -> HistoryResult<Vec<LayerId>> {
        if limit == 0 || limit > layerfs_history::records::MAXIMUM_PAGE_RECORDS {
            return Err(layerfs_history::HistoryError::InvalidInput("page limit"));
        }
        self.read(|tx| {
            super::lineage::records::overwritten(tx, layer, position, usize::from(limit))
        })
    }

    fn published_layer(
        &self,
        branch: BranchId,
        commit: CommitId,
    ) -> HistoryResult<Option<LayerId>> {
        self.read_statement(|tx| layerstack::published_source(tx, branch, commit))
    }

    fn merge_base(&self, left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>> {
        self.read(|tx| ancestry::merge_base(tx, left, right))
    }

    fn is_ancestor(&self, ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool> {
        self.read(|tx| ancestry::is_ancestor(tx, ancestor, descendant))
    }

    fn relation(
        &self,
        left: NodeId,
        right: NodeId,
    ) -> HistoryResult<layerfs_history::records::Relation> {
        self.read(|tx| ancestry::relation(tx, left, right))
    }

    fn initialize_layerstack(
        &self,
        request: &StackInitialization,
    ) -> HistoryResult<LayerStackRecord> {
        self.write(|tx| layerstack::initialize_layerstack(tx, request))
    }

    fn fork(&self, request: &ForkRequest) -> HistoryResult<BranchSnapshot> {
        let proof = match self.write(|tx| branch::fork(tx, request, None))? {
            std::ops::ControlFlow::Break(snapshot) => return Ok(snapshot),
            std::ops::ControlFlow::Continue(proof) => proof,
        };
        let ForkSource::Commit { commit, .. } = request.source else {
            return Err(HistoryError::Integrity("fork source"));
        };
        // The first transaction wrote no Branch. Check merge ancestry once
        // outside the writer lane, then insert only against the same source.
        if !self.is_ancestor(NodeId::Commit(commit), NodeId::Commit(proof.0))? {
            return Err(HistoryError::NotInHistory("Commit"));
        }
        self.write(|tx| {
            branch::fork(tx, request, Some(proof))?
                .break_value()
                .ok_or(HistoryError::Integrity("fork proof"))
        })
    }

    fn mark_stack_deleted(&self, stack: LayerStackId, deleted_ms: i64) -> HistoryResult<()> {
        self.write(|tx| layerstack::mark_stack_deleted(tx, stack, deleted_ms))
    }

    fn stack_deleted_ms(&self, stack: LayerStackId) -> HistoryResult<Option<i64>> {
        self.read(|tx| layerstack::stack_deleted_ms(tx, stack))
    }

    fn publish_lane(&self) -> HistoryResult<PublishLane> {
        match &self.engine {
            crate::backend::Engine::Sqlite(session) => Ok(PublishLane::new(Box::new(
                self.sqlite_write_session(session)?.hold_lane()?,
            ))),
            crate::backend::Engine::Postgres(session) => {
                Ok(PublishLane::new(Box::new(session.hold_lane()?)))
            }
        }
    }

    fn publish_lane_unmoved(
        &self,
        branch: BranchId,
        head: Option<CommitId>,
        base: LayerId,
    ) -> HistoryResult<(PublishLane, bool)> {
        match &self.engine {
            // On PostgreSQL the check rides in the lane's BEGIN batch (#768).
            crate::backend::Engine::Postgres(session) => {
                let probe = (
                    branch.as_slice(),
                    head.as_ref().map(|id| id.as_slice()),
                    base.as_slice(),
                );
                let (hold, unmoved) = session.hold_lane_unmoved(Some(probe))?;
                Ok((PublishLane::new(Box::new(hold)), unmoved))
            }
            crate::backend::Engine::Sqlite(_) => Ok((self.publish_lane()?, false)),
        }
    }

    fn pass_publication_lane(&self) -> HistoryResult<()> {
        match &self.engine {
            // A SQLite publication runs in this process: once its COMMIT has
            // answered, even with an error, nothing applies it later.
            crate::backend::Engine::Sqlite(_) => Ok(()),
            crate::backend::Engine::Postgres(session) => Ok(session.pass_lane()?),
        }
    }

    fn gc_release_lost(&self, op_id: &[u8; 16]) -> HistoryResult<()> {
        match &self.engine {
            crate::backend::Engine::Sqlite(_) => Err(HistoryError::Unsupported("lost replies")),
            crate::backend::Engine::Postgres(session) => Ok(session.release_lost(op_id)?),
        }
    }

    fn held(&self, holder: [u8; 16]) -> HistoryResult<Box<dyn HistoryCatalog>> {
        Ok(Box::new(self.held_by(Some(holder))))
    }

    fn commit_branch(&self, request: &CommitRequest) -> HistoryResult<CommitOutcome> {
        self.write(|tx| commit::commit_branch(tx, request))
    }

    fn add_layer(&self, request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome> {
        self.write(|tx| layerstack::add_layer(tx, request, None))
    }

    fn add_layer_with_root(
        &self,
        request: &AddLayerRequest,
        root: layerfs_content::ObjectId,
    ) -> HistoryResult<AddLayerOutcome> {
        self.write(|tx| layerstack::add_layer(tx, request, Some(root)))
    }

    fn merge_branch(&self, request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot> {
        self.write(|tx| merge::merge_branch(tx, request, merge::Into::New))
    }

    fn merge_into_branch(&self, request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot> {
        self.write(|tx| merge::merge_branch(tx, request, merge::Into::Existing))
    }

    fn mark_branch_removed(&self, branch: BranchId, removed_ms: i64) -> HistoryResult<()> {
        self.write(|tx| {
            let record = branch::branch(tx, branch)?.ok_or(HistoryError::Missing(
                layerfs_history::error::Missing::Branch,
            ))?;
            super::graph::removal::mark_branch_removed(tx, &record, removed_ms)
        })
    }

    fn reserve_inodes(&self, request: &ReserveRequest) -> HistoryResult<Reservation> {
        // #818 W4: on PostgreSQL, outside a held lane, one message whose
        // checks run on the server; a count of zero keeps the transaction
        // and its refusal order.
        if let crate::backend::Engine::Postgres(session) = &self.engine {
            use crate::backend::postgresql::history::{binding_append, reserve};
            if request.count > 0 && binding_append::eligible(session)? {
                return reserve::run(session, self.catalog_id, request);
            }
        }
        self.write(|tx| allocation::reserve_inodes(tx, self.catalog_id, request))
    }

    fn path_removals(&self, stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>> {
        // One statement (#818 R1), as `node_path_removals` below.
        self.read_statement(|tx| super::index::paths::markers(tx, stack))
    }

    fn node_history_serial(&self, node: NodeId) -> HistoryResult<Option<u64>> {
        self.read_statement(|tx| super::counters::position::node_serial(tx, node))
    }

    // One fenced statement; SQLite's caller reads the Layers one by one.
    fn publications(
        &self,
        head: LayerId,
        count: usize,
    ) -> HistoryResult<Vec<HistoryResult<Publication>>> {
        match &self.engine {
            crate::backend::Engine::Postgres(_) => {
                self.read_statement_once(|tx| layerstack::publications(tx, head, count))
            }
            crate::backend::Engine::Sqlite(_) => Ok(Vec::new()),
        }
    }

    fn list_position(&self, list: CommitList<'_>) -> HistoryResult<ListPosition> {
        use super::lineage::records;
        if list.at.is_none() && list.after.is_none() {
            return list.serial(self);
        }
        let postgres = matches!(self.engine, crate::backend::Engine::Postgres(_));
        // A pinned continuation names both ends of the first-parent test.
        // Learn their lines with the records, then the head and fork lines
        // together once the Branch is known. Decode only as locate asks.
        let pins = match (list.branch, list.at, list.after) {
            (Some(_), Some(NodeId::Commit(a)), Some(NodeId::Commit(b))) if postgres => Some([a, b]),
            _ => None,
        };
        self.read(|tx| {
            let tx = &tx.remembering();
            tx.learn(|| {
                let branch = list
                    .branch
                    .map(|name| branch::ask_branch_named(list.stack.id, name));
                let nodes = list
                    .at
                    .into_iter()
                    .chain(list.after)
                    .map(|node| match node {
                        NodeId::Commit(id) => commit::ask_commit(id),
                        NodeId::Layer(id) => layerstack::ask_layer(id),
                    });
                let lines = pins.into_iter().flatten().map(records::ask_commit_line);
                branch.into_iter().chain(nodes).chain(lines)
            })?;
            list.locate(
                |name| {
                    let branch = branch::branch_named(tx, list.stack.id, name)?;
                    if let (Some(_), Some(row)) = (pins, &branch) {
                        tx.learn(|| {
                            let fork = match row.forked_from {
                                Some(NodeId::Commit(id)) => Some(id),
                                _ => None,
                            };
                            row.head_commit
                                .into_iter()
                                .chain(fork)
                                .map(records::ask_commit_line)
                        })?;
                    }
                    Ok(branch)
                },
                |id| match id {
                    NodeId::Commit(id) => Ok(commit::commit(tx, id)?
                        .map(Box::new)
                        .map(NodeRecord::Commit)),
                    NodeId::Layer(id) => Ok(layerstack::layer(tx, id)?.map(NodeRecord::Layer)),
                },
                |ancestor, descendant| {
                    tx.learn(|| {
                        [ancestor, descendant].into_iter().map(|node| match node {
                            NodeId::Commit(id) => records::ask_commit_line(id),
                            NodeId::Layer(id) => records::ask_layer_line(id),
                        })
                    })?;
                    ancestry::is_ancestor(tx, ancestor, descendant)
                },
                |head, target| {
                    if !postgres {
                        return commit::ancestry_contains(tx, Some(head), target);
                    }
                    if pins.is_some() {
                        let a = records::commit_line(tx, head)?;
                        let b = records::commit_line(tx, target)?;
                        if a.run == b.run {
                            return Ok(a.depth >= b.depth);
                        }
                    }
                    records::chain_contains(tx, head, target)
                },
            )
        })
    }

    fn on_first_parent_chain(&self, head: CommitId, target: CommitId) -> HistoryResult<bool> {
        match &self.engine {
            crate::backend::Engine::Postgres(_) => self.read_statement_once(|tx| {
                super::lineage::records::chain_contains(tx, head, target)
            }),
            crate::backend::Engine::Sqlite(_) => {
                self.read(|tx| commit::ancestry_contains(tx, Some(head), target))
            }
        }
    }

    fn branch_window(
        &self,
        head: CommitId,
        count: usize,
        fork: NodeId,
    ) -> HistoryResult<BranchWindow> {
        match &self.engine {
            crate::backend::Engine::Postgres(_) => self.read_statement(|tx| {
                super::lineage::records::chain_window(tx, head, count, Some(fork))
            }),
            crate::backend::Engine::Sqlite(_) => {
                let rows = self.first_parent_window(head, count)?;
                self.read(|tx| ancestry::branch_window(tx, head, fork, rows))
            }
        }
    }

    fn first_parent_window(
        &self,
        head: CommitId,
        count: usize,
    ) -> HistoryResult<Vec<HistoryResult<ChainRow>>> {
        match &self.engine {
            // One fenced statement (#818 H4).
            crate::backend::Engine::Postgres(_) => self
                .read_statement(|tx| super::lineage::records::chain_window(tx, head, count, None))
                .map(|window| window.rows),
            // Today's statements in today's order: the default's body.
            crate::backend::Engine::Sqlite(_) => {
                layerfs_history::catalog::first_parent_window_serial(self, head, count)
            }
        }
    }

    fn node_path_removals(
        &self,
        stack: LayerStackId,
        node: NodeId,
    ) -> HistoryResult<Option<(u64, Vec<PathRemovalRecord>)>> {
        self.read_statement(|tx| super::index::paths::node_markers(tx, stack, node))
    }

    fn gc_register(&self, intent: &GcIntent) -> HistoryResult<()> {
        super::super::gc::admission::intents::register(self, intent)
    }

    fn gc_register_mount(
        &self,
        intent: &GcIntent,
        stack: LayerStackId,
        node: NodeId,
    ) -> HistoryResult<layerfs_history::MountMarkers> {
        super::super::gc::admission::intents::register_mount(self, intent, Some((stack, node)))
    }

    fn gc_release(&self, op_id: &[u8; 16]) -> HistoryResult<()> {
        super::super::gc::admission::intents::release(self, op_id)
    }

    fn gc_release_done(&self, op_id: &[u8; 16], evidence: &str) -> HistoryResult<bool> {
        super::super::gc::admission::intents::release_done(self, op_id, evidence)
    }

    fn gc_mark_uncertain(&self, op_id: &[u8; 16]) -> HistoryResult<bool> {
        super::super::gc::admission::intents::mark_uncertain(self, op_id)
    }

    fn gc_liveness(&self, intents: &[GcIntent]) -> HistoryResult<Vec<layerfs_history::Liveness>> {
        super::super::gc::admission::intents::liveness(self, intents)
    }

    fn gc_remove_branch(
        &self,
        branch: BranchId,
        removed_ms: i64,
        intent: &GcIntent,
    ) -> HistoryResult<()> {
        super::super::gc::admission::intents::remove_branch(self, branch, removed_ms, intent)
    }

    fn gc_delete_stack(
        &self,
        stack: LayerStackId,
        deleted_ms: i64,
        intent: &GcIntent,
    ) -> HistoryResult<GcDeletion> {
        super::super::gc::admission::intents::delete_stack(self, stack, deleted_ms, intent)
    }

    fn gc_remove_path(
        &self,
        request: &PathRemovalRequest,
        checked: &[NodeId],
        intent: &GcIntent,
    ) -> HistoryResult<PathRemovalOutcome> {
        super::super::gc::admission::intents::remove_path(self, request, checked, intent)
    }

    fn gc_intents(&self, scope_kind: GcScopeKind, scope_id: &[u8]) -> HistoryResult<Vec<GcIntent>> {
        super::super::gc::admission::intents::intents(self, scope_kind, scope_id)
    }

    fn gc_done_intents(&self, page: u32, limit: u32) -> HistoryResult<GcAuditPage> {
        super::super::gc::admission::intents::done_intents(self, page, limit)
    }

    fn gc_done_intents_branch(
        &self,
        project: &str,
        branch: &str,
        after: Option<GcAuditAfter>,
        limit: u32,
    ) -> HistoryResult<GcBranchAuditPage> {
        super::super::gc::admission::intents::done_intents_branch(
            self, project, branch, after, limit,
        )
    }

    fn gc_reconcile_machine(&self, machine: &str, incarnation: &str) -> HistoryResult<GcReconcile> {
        super::super::gc::admission::intents::reconcile_machine(self, machine, incarnation)
    }
}

fn commit_roots(
    tx: &super::statement::transaction::Transaction<'_>,
    commits: &[CommitId],
) -> HistoryResult<Vec<(NodeId, layerfs_content::ObjectId)>> {
    use super::statement::rows::{cell, commit_column, required};
    use crate::backend::Column;
    let cols = vec![Column::Bytes(
        commits.iter().map(|id| id.as_slice().to_vec()).collect(),
    )];
    if let Some(result) = tx.arrays("commit_roots_by_ids", cols) {
        let mut rows = Vec::new();
        for row in result? {
            let id = required(commit_column(&row, 0)?, "Commit id")?;
            let root_bytes: Vec<u8> = cell(&row, 1)?;
            let root = layerfs_content::ObjectId::from_bytes(&root_bytes)
                .map_err(|_| layerfs_history::HistoryError::Integrity("Commit root"))?;
            rows.push((NodeId::Commit(id), root));
        }
        return Ok(rows);
    }
    let mut rows = Vec::new();
    for &id in commits {
        if let Some(rec) = commit::commit(tx, id)? {
            rows.push((NodeId::Commit(id), rec.root));
        }
    }
    Ok(rows)
}

fn layer_roots(
    tx: &super::statement::transaction::Transaction<'_>,
    layers: &[LayerId],
) -> HistoryResult<Vec<(NodeId, layerfs_content::ObjectId)>> {
    use super::statement::rows::{cell, layer_column, required};
    use crate::backend::Column;
    let cols = vec![Column::Bytes(
        layers.iter().map(|id| id.as_slice().to_vec()).collect(),
    )];
    if let Some(result) = tx.arrays("layer_roots_by_ids", cols) {
        let mut rows = Vec::new();
        for row in result? {
            let id = required(layer_column(&row, 0)?, "Layer id")?;
            let root_bytes: Vec<u8> = cell(&row, 1)?;
            let root = layerfs_content::ObjectId::from_bytes(&root_bytes)
                .map_err(|_| layerfs_history::HistoryError::Integrity("Layer root"))?;
            rows.push((NodeId::Layer(id), root));
        }
        return Ok(rows);
    }
    let mut rows = Vec::new();
    for &id in layers {
        if let Some(rec) = layerstack::layer(tx, id)? {
            rows.push((NodeId::Layer(id), rec.root));
        }
    }
    Ok(rows)
}
