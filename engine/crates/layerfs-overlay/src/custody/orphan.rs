//! Independent mutable orphan domain and its exact immutable inheritance root.
use crate::{
    db::integer,
    inode,
    layers::Layer,
    reclaim::{ORPHAN, SERIAL_RETIRE},
    sql, FileRead, Inode, LocalRead, Overlay, OverlayError, OverlayResult, StatementKind,
    WorkspaceState,
};
pub(crate) const DOMAIN: i64 = -1;
/// Hard per-Workspace cap on deferred inode payloads, including payloads
/// retained by a job's undo journal. Overflow uses the SQLite orphan domain.
pub const MAX_DEFERRED_ORPHANS: usize = 4_096;
#[derive(Clone)]
pub(crate) struct Orphan {
    pub root: [u8; 32],
    pub top: i64,
    pub floor: i64,
}
/// What a file has in the overlay beside its tombstone when its last name
/// goes. Nothing writes to a deferred orphan, so its release need not look.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Left {
    Nothing,
    /// Payload rows of the active generation, all within its size.
    Cells,
    /// Not established: the release reads what there is, a page at a time.
    Unknown,
}
impl Left {
    /// `layer` is the file's row as the unlinking job wrote it, and `written`
    /// whether that job also wrote payload to it.
    pub(crate) fn of(layer: &Layer, state: &WorkspaceState, written: bool) -> Self {
        // One generation is in view, and no shrink step is live in it: what a
        // step hides is deleted before the step ends. Without pieces, its
        // rows are cells below the size; a file that was cut to nothing may
        // keep its first.
        let alone = layer.gen == state.active.0 && state.active.0 == state.installed + 1;
        if !alone || written || layer.height != 0 || layer.referenced {
            Self::Unknown
        } else if layer.sequence < 0 || (layer.size == 0 && layer.epoch == 0) {
            // A row the unlinking job inserted, or no byte since the first.
            Self::Nothing
        } else {
            Self::Cells
        }
    }
}
impl Orphan {
    /// Whether the orphan still reads generation `gen` of its serial.
    pub(crate) fn holds(&self, gen: i64) -> bool {
        gen > self.floor && gen <= self.top
    }
}
impl Overlay {
    /// Current and committed-peak count of in-memory deferred orphans on this
    /// Workspace (bounded by [`MAX_DEFERRED_ORPHANS`]).
    pub fn deferred_orphan_counts(&self) -> (usize, usize) {
        let open = self.open.borrow();
        (open.orphans.deferred_count(), open.orphans.peak_deferred())
    }
    pub(crate) fn orphan(&self, serial: i64) -> OverlayResult<Option<Orphan>> {
        self.available()?;
        Ok(self.open.borrow().orphans.owners.rows.get(&serial).cloned())
    }
    pub(crate) fn orphan_holds(&self, serial: i64, gen: i64) -> OverlayResult<bool> {
        Ok(self.orphan(serial)?.is_some_and(|o| o.holds(gen)))
    }
    /// Materializes a deferred lookup-only orphan into its `fs_inode
    /// (generation = -1)` row inside an owning job before a descriptor, write,
    /// metadata mutation, or migration needs its SQL domain.
    pub(crate) fn materialize_orphan(&self, serial: i64) -> OverlayResult<()> {
        let inode = self.open.borrow().orphans.deferred_inode(serial).cloned();
        let Some(inode) = inode else {
            return Ok(());
        };
        self.insert_orphan_inode(serial, &inode, &self.state()?)?;
        self.open.borrow_mut().orphans.materialized(serial);
        Ok(())
    }
    fn insert_orphan_inode(
        &self,
        serial: i64,
        inode: &Inode,
        state: &WorkspaceState,
    ) -> OverlayResult<()> {
        self.touched
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .mark_inode(serial);
        self.execute(
            StatementKind::Inode,
            sql::INODE_INSERT,
            &[
                &serial,
                &DOMAIN,
                &(inode.kind as i64),
                &i64::from(inode.mode),
                &inode.mtime_seconds,
                &i64::from(inode.mtime_nanoseconds),
                &0_i64,
                &integer(inode.size)?,
                &integer(inode.size)?,
                &integer(inode.born)?,
                &0_i64,
                &0_i64,
                &0_i64,
                &0_i64,
                &(state.revision + 1),
            ],
            128,
        )?;
        Ok(())
    }
    pub(crate) fn mark_orphan_queued(&self, serial: i64) {
        self.open.borrow_mut().orphans.mark_queued(serial);
    }
    /// The orphan-domain row of one serial. A serial has such a row only
    /// while the journaled orphan map holds it: the row is written after the
    /// map entry (`detach_orphan`, `materialize_orphan`, `put_inode_domain`)
    /// and deleted before it (`reclaim_orphan`). Nothing is read for any other
    /// serial (#359 F-B2).
    pub(crate) fn orphan_inode(&self, serial: i64) -> OverlayResult<Option<Inode>> {
        if !self.orphan_seen.get() {
            return Ok(None);
        }
        self.available()?;
        let open = self.open.borrow();
        if !open.orphans.owners.rows.contains_key(&serial) {
            return Ok(None);
        }
        if let Some(inode) = open.orphans.deferred_inode(serial) {
            return Ok(Some(inode.clone()));
        }
        drop(open);
        self.query(StatementKind::Inode,"SELECT inode,kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,inherited_cutoff,born,entries,subdirs
            FROM fs_inode WHERE inode=?1 AND generation=-1",&[&serial],16,inode::decode).map(|mut rows|rows.pop())
    }
    /// After a transaction deleted orphan rows: the engine's exact count of
    /// them, held by the journaled orphan map. At
    /// zero this Workspace holds no orphan owner, and each orphan-domain inode
    /// row was deleted before its orphan row, so inode reads stop probing.
    pub(crate) fn orphans_deleted(&self) -> OverlayResult<()> {
        self.orphan_seen
            .set(!self.open.borrow().orphans.owners.rows.is_empty());
        Ok(())
    }
    /// Last unlink creates only ownership/metadata. Its at-most-two lower
    /// domains are retained, never copied or folded in the unlink transaction.
    /// When only kernel lookups hold the file and the per-Workspace deferred
    /// cap has headroom, materialization of the `generation = -1` row is
    /// deferred to first open, mutation, or migration.
    pub(crate) fn detach_orphan(
        &self,
        state: &WorkspaceState,
        inode: &Inode,
        left: Left,
    ) -> OverlayResult<()> {
        if inode.nlink != 0 {
            return Ok(());
        }
        let serial = integer(inode.serial)?;
        // While the engine holds no orphan this serial has none.
        if self.orphan_seen.get() && self.orphan(serial)?.is_some() {
            return Ok(());
        }
        // Every reference, and the ones that can read or write the file.
        let refs = self.open.borrow().references(serial);
        let (holders, users) = (refs.total(), refs.opens + refs.readers);
        if holders == 0 {
            // Nothing holds the file: its active layer retires directly.
            return self.enqueue(SERIAL_RETIRE, serial, state.active.0);
        }
        // The orphan holds its lower layers, whose retirement is queued by
        // the step that releases each of them.
        // From here an orphan-domain row (or deferred entry) may exist: inode
        // reads probe for it until the last orphan of this engine is deleted.
        self.orphan_seen.set(true);
        let deferred = {
            let mut open = self.open.borrow_mut();
            if open.orphans.owners.rows.contains_key(&serial) {
                return Err(OverlayError::Stale);
            }
            let deferred = users == 0 && open.orphans.defer(serial, inode.clone(), left);
            open.orphans.owners.put(
                serial,
                Orphan {
                    root: state.base_root,
                    top: state.active.0,
                    floor: state.installed,
                },
            );
            deferred
        };
        if deferred {
            return Ok(());
        }
        self.insert_orphan_inode(serial, inode, state)?;
        // Migration serves a descriptor or a reader. Under kernel lookups
        // alone (including cap overflow) nothing is queued: the last lookup's
        // release queues the orphan's item and an earlier open or read queues
        // it then.
        if users != 0 {
            self.enqueue(ORPHAN, serial, DOMAIN)?;
        }
        Ok(())
    }
    pub(crate) fn orphan_layer(&self, serial: i64) -> OverlayResult<Layer> {
        self.available()?;
        if let Some(inode) = self.open.borrow().orphans.deferred_inode(serial) {
            // The absent domain has no local payload, pieces, or shrink
            // steps. Its inode supplies EOF and the lower-layer cutoff.
            return Ok(Layer {
                gen: DOMAIN,
                kind: inode.kind,
                size: inode.size,
                cutoff: inode.inherited_cutoff,
                epoch: 0,
                height: 0,
                nlink: inode.nlink,
                referenced: false,
                sequence: 0,
            });
        }
        self.layers(serial, DOMAIN, DOMAIN - 1)?
            .pop()
            .ok_or(OverlayError::Stale)
    }
    pub(crate) fn release_orphan_layer(
        &self,
        serial: i64,
        gen: i64,
        next: i64,
    ) -> OverlayResult<()> {
        let mut state = self.open.borrow_mut();
        state.waits.remove((gen, serial));
        let mut orphan = state
            .orphans
            .owners
            .rows
            .get(&serial)
            .cloned()
            .ok_or(OverlayError::Stale)?;
        orphan.top = next;
        state.orphans.owners.put(serial, orphan);
        Ok(())
    }
    /// One current descriptor-read window. Its independent reader/source
    /// reference survives descriptor close and protects base demand outside SQL.
    pub fn read_file(
        &self,
        read: FileRead,
        offset: u64,
        length: u32,
    ) -> OverlayResult<Option<LocalRead>> {
        self.check_file_read(read)?;
        let serial = integer(read.serial)?;
        let Some(orphan) = self.orphan(serial)? else {
            return self.source_read(read.source, read.serial, offset, length);
        };
        self.orphan_read(serial, &orphan, offset, length, false)
    }
    pub(crate) fn orphan_read(
        &self,
        serial: i64,
        orphan: &Orphan,
        offset: u64,
        length: u32,
        lookup_only: bool,
    ) -> OverlayResult<Option<LocalRead>> {
        let upper = self.orphan_layer(serial)?;
        if lookup_only && upper.kind == crate::InodeKind::File {
            return Err(OverlayError::Missing);
        }
        let mut layers = vec![upper];
        layers.extend(self.layers(serial, orphan.top, orphan.floor)?);
        if layers.len() > 3 {
            return Err(OverlayError::Invalid("orphan composition invariant"));
        }
        let mut plan = self.compose_layers(serial, offset, length, layers)?;
        if let Some(ref mut plan) = plan {
            plan.base_root = Some(orphan.root)
        }
        Ok(plan)
    }
}
