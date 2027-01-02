//! C5 in-memory Init authority; other operations are explicit refusals.
use layerfs_history::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
#[derive(Default)]
pub struct MemoryHistory {
    stacks: Arc<Mutex<BTreeMap<LayerStackId, LayerStackRecord>>>,
    layers: Arc<Mutex<BTreeMap<LayerId, LayerRecord>>>,
    highwater: Mutex<BTreeMap<layerfs_content::ObjectId, u64>>,
    /// The binding hints recorded, a batch at a time.
    pub bindings: Mutex<Vec<Vec<BindingHint>>>,
    /// The batch of binding hints that is refused `Busy`, from 0.
    pub refuse_batch: Option<usize>,
    /// The `gc_register` answer is lost when set (F43R4-2).
    pub fail_register: bool,
    /// The `gc_release` answer is lost when set (F43R4-2).
    pub fail_release: bool,
    /// The `gc_release` is refused `Busy`, definitely, when set (#1415).
    pub refuse_release: bool,
}
impl HistoryCatalog for MemoryHistory {
    fn catalog_id(&self) -> CatalogId {
        CatalogId::derive(b"project-memory").unwrap()
    }
    fn incarnation(&self) -> u64 {
        1
    }
    fn gc_register(&self, _intent: &GcIntent) -> HistoryResult<()> {
        if self.fail_register {
            Err(HistoryError::UnknownOutcome)
        } else {
            Ok(())
        }
    }
    fn gc_release(&self, _op_id: &[u8; 16]) -> HistoryResult<()> {
        if self.fail_release {
            Err(HistoryError::UnknownOutcome)
        } else if self.refuse_release {
            Err(HistoryError::Busy)
        } else {
            Ok(())
        }
    }
    // It keeps no label to read; what an Init creates is seen by both.
    fn held(&self, _holder: WriterLabel) -> HistoryResult<Box<dyn HistoryCatalog>> {
        Ok(Box::new(Self {
            stacks: self.stacks.clone(),
            layers: self.layers.clone(),
            ..Self::default()
        }))
    }
    fn record_bindings(&self, rows: &[BindingHint]) -> HistoryResult<()> {
        let mut bindings = self.bindings.lock().unwrap();
        if self.refuse_batch == Some(bindings.len()) {
            return Err(HistoryError::Busy);
        }
        bindings.push(rows.to_vec());
        Ok(())
    }
    fn initialize_layerstack(&self, r: &StackInitialization) -> HistoryResult<LayerStackRecord> {
        let mut stacks = self.stacks.lock().unwrap();
        if stacks.contains_key(&r.stack) || stacks.values().any(|s| s.name == r.name) {
            return Err(HistoryError::Integrity("LayerStack identity"));
        }
        let layer = LayerRecord {
            overwrote_count: 0,
            logical: 0,
            id: LayerId::derive(r.stack, None, r.genesis_root),
            stack: r.stack,
            parent: None,
            root: r.genesis_root,
            source_branch: None,
            source_commit: None,
        };
        let stack = LayerStackRecord {
            id: r.stack,
            name: r.name.clone(),
            scope: r.scope,
            profile: r.profile,
            head_layer: layer.id,
        };
        self.layers.lock().unwrap().insert(layer.id, layer);
        stacks.insert(stack.id, stack.clone());
        Ok(stack)
    }
    fn reserve_inodes(&self, r: &ReserveRequest) -> HistoryResult<Reservation> {
        let mut map = self.highwater.lock().unwrap();
        let high = map.entry(r.scope).or_default();
        let start = *high + 1;
        *high = high
            .checked_add(r.count)
            .filter(|n| *n < i64::MAX as u64)
            .ok_or(HistoryError::Capacity("inode serials"))?;
        Ok(Reservation {
            scope: r.scope,
            start,
            count: r.count,
        })
    }
    fn layer_stack(&self, id: LayerStackId) -> HistoryResult<Option<LayerStackRecord>> {
        Ok(self.stacks.lock().unwrap().get(&id).cloned())
    }
    fn layer(&self, id: LayerId) -> HistoryResult<Option<LayerRecord>> {
        Ok(self.layers.lock().unwrap().get(&id).cloned())
    }
    fn layer_stacks(&self, _page: &Page) -> HistoryResult<PageResult<LayerStackRecord>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn branch(&self, _id: BranchId) -> HistoryResult<Option<BranchRecord>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn branch_named(
        &self,
        _stack: LayerStackId,
        _name: &HistoryName,
    ) -> HistoryResult<Option<BranchRecord>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn branch_snapshot(&self, _id: BranchId) -> HistoryResult<Option<BranchSnapshot>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn branches(
        &self,
        _stack: LayerStackId,
        _page: &Page,
    ) -> HistoryResult<PageResult<BranchRecord>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn commit(&self, _id: CommitId) -> HistoryResult<Option<CommitRecord>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn commit_history(
        &self,
        _request: &CommitHistoryRequest,
    ) -> HistoryResult<PageResult<CommitRecord>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn fork(&self, _request: &ForkRequest) -> HistoryResult<BranchSnapshot> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn merge_base(&self, _left: NodeId, _right: NodeId) -> HistoryResult<Option<NodeId>> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn is_ancestor(&self, _ancestor: NodeId, _descendant: NodeId) -> HistoryResult<bool> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn commit_branch(&self, _request: &CommitRequest) -> HistoryResult<CommitOutcome> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn merge_branch(&self, _request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
    fn add_layer(&self, _request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome> {
        Err(HistoryError::Unsupported("memory Init fixture operation"))
    }
}
