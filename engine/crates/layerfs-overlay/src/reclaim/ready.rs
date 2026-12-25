//! Backed ready work with bounded indexed turns and no lifetime-sized roster.
use crate::{Overlay, OverlayError, OverlayResult, ReclaimStep, StatementKind};

pub(crate) const FOLD: i64 = 1;
pub(crate) const WAKE_ORPHAN: i64 = 8;
pub(crate) const WAKE_GENERATION: i64 = 9;
pub(crate) const ORPHAN: i64 = 2;
pub(crate) const SERIAL_RETIRE: i64 = 7;
pub(crate) const RETIRE: i64 = 3;
pub(crate) const STALE: i64 = 4;
pub(crate) const STEPS: i64 = 5;
pub(crate) const OPERATION_RECORD: i64 = 6;
/// Stale reference pieces of one layer after a shrink.
pub(crate) const STALE_PIECES: i64 = 12;
/// The next ready item after the one served last, or the first of all when
/// none follows it. The second part runs only when the first gave no row.
const READY: &str = "SELECT * FROM (SELECT kind,resource,target,phase,cursor,aux,name
    FROM cleanup_task INDEXED BY cleanup_task_ready
    WHERE ready=1 AND (kind,resource,target)>(?1,?2,?3) ORDER BY kind,resource,target LIMIT 1)
    UNION ALL SELECT * FROM (SELECT kind,resource,target,phase,cursor,aux,name
    FROM cleanup_task INDEXED BY cleanup_task_ready
    WHERE ready=1 ORDER BY kind,resource,target LIMIT 1) LIMIT 1";
/// Whether the items that can wait for generation ?1 are ready: its fold, its
/// retirement and those of single files' layers. The first `ITEMS_SEEN`.
const GENERATION_ITEMS: &str = "SELECT ready FROM cleanup_task
    INDEXED BY cleanup_task_generation WHERE target=?1 AND kind IN(1,3,7) LIMIT 8";
const ITEMS_SEEN: usize = 8;
/// What a step of an orphan or of a layer's retirement may still drop:
/// stored payload, and rows of any kind. The statements select one whole
/// page; a caller that has spent part of it drops fewer.
#[derive(Clone, Copy)]
pub(crate) struct Page {
    pub bytes: usize,
    pub rows: usize,
}
/// The page of one maintenance step.
pub(crate) const PAGE: Page = Page {
    bytes: 65_536,
    rows: 64,
};
/// The payload rows a page holds at most.
pub(crate) const CELLS: usize = 14;
/// What a payload row takes of a page at least: its share if `CELLS` rows
/// fill it. A cell with its mask is no wider.
const SHARE: usize = PAGE.bytes / CELLS;
const _: () = assert!(crate::CELL_BYTES + crate::MASK_BYTES <= SHARE);
// A page holds two of the widest rows: every step of a fresh page progresses.
const _: () = assert!(2 * crate::RUN_BYTES <= PAGE.bytes);
impl Page {
    /// The leading rows this page can still drop, and what they take of its
    /// bytes. `stored` is each selected row's stored bytes, in order. None
    /// fits only a page that is partly spent.
    pub(crate) fn fit(self, stored: impl Iterator<Item = u64>) -> (usize, usize) {
        let (mut rows, mut held) = (0, 0);
        for bytes in stored {
            let row = (bytes as usize).max(SHARE);
            if rows == self.rows || held + row > self.bytes {
                break;
            }
            rows += 1;
            held += row;
        }
        (rows, held)
    }
    /// Whether no payload row or no row at all fits it any more.
    pub(crate) fn spent(self) -> bool {
        self.bytes < SHARE || self.rows == 0
    }
    /// Takes the payload of a file that has at most `cells` cells. False when
    /// the page cannot hold as much.
    pub(crate) fn take(&mut self, cells: usize) -> bool {
        let holds = cells <= self.rows && cells * SHARE <= self.bytes;
        if holds {
            self.rows -= cells;
            self.bytes -= cells * SHARE;
        }
        holds
    }
    /// How many payload rows a statement that selects one page reads when its
    /// first row stores `first` bytes: those that fit if the others are as
    /// wide, and one more, which shows whether they are the last. A row
    /// beside its bytes may store a mask, which a statement does not count,
    /// so it may read more.
    pub(crate) fn asked(first: u64) -> usize {
        (PAGE.bytes / (first as usize).max(1) + 1).min(CELLS)
    }
}

/// Fixed scheduler cursor, independent of the number of maintenance targets.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MaintenanceCursor(pub(crate) [i64; 3]);
/// One actually serviced maintenance item and its next scheduling cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaintenanceStep {
    pub cursor: MaintenanceCursor,
    pub work: ReclaimStep,
}
pub(crate) struct Item {
    pub kind: i64,
    pub resource: i64,
    pub target: i64,
    pub phase: i64,
    pub cursor: i64,
    pub aux: i64,
    pub name: Vec<u8>,
}
impl Item {
    /// One cleanup row in this Workspace database.
    fn decode(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            kind: r.get(0)?,
            resource: r.get(1)?,
            target: r.get(2)?,
            phase: r.get(3)?,
            cursor: r.get(4)?,
            aux: r.get(5)?,
            name: r.get(6)?,
        })
    }
    /// Where a cleanup that goes from the end down goes on: below `aux`, or
    /// at the end if no step has passed a row yet.
    pub fn below(&self) -> i64 {
        match self.aux {
            -1 => i64::MAX,
            offset => offset,
        }
    }
    pub fn key(&self) -> MaintenanceCursor {
        MaintenanceCursor([self.kind, self.resource, self.target])
    }
}
impl Overlay {
    /// Bounded read-only observation of pending namespace maintenance. Held
    /// items are pending, not silently reclaimed. This never drives cleanup.
    pub fn maintenance_idle(&self) -> OverlayResult<bool> {
        self.state()?;
        if self.releases_waiting() {
            return Ok(false);
        }
        Ok(self
            .query(
                StatementKind::Reclaim,
                "SELECT 1 FROM cleanup_task LIMIT 1",
                &[],
                8,
                |_| Ok(()),
            )?
            .is_empty())
    }
    pub(crate) fn enqueue(&self, kind: i64, resource: i64, target: i64) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "INSERT INTO cleanup_task(kind,resource,target) VALUES(?1,?2,?3)
            ON CONFLICT(kind,resource,target) DO NOTHING",
            &[&kind, &resource, &target],
            32,
        )?;
        self.maintenance_ready.set(true);
        Ok(())
    }
    pub(crate) fn advance_item(
        &self,
        item: &Item,
        phase: i64,
        cursor: i64,
        aux: i64,
        name: &[u8],
    ) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "UPDATE cleanup_task SET phase=?4,cursor=?5,aux=?6,name=?7
            WHERE kind=?1 AND resource=?2 AND target=?3",
            &[
                &item.kind,
                &item.resource,
                &item.target,
                &phase,
                &cursor,
                &aux,
                &name,
            ],
            56 + name.len() as u64,
        )?;
        Ok(())
    }
    pub(crate) fn finish_item(&self, item: &Item) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "DELETE FROM cleanup_task
            WHERE kind=?1 AND resource=?2 AND target=?3",
            &[&item.kind, &item.resource, &item.target],
            32,
        )?;
        Ok(())
    }
    pub(crate) fn hold_item(&self, item: &Item) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "UPDATE cleanup_task SET ready=0
            WHERE kind=?1 AND resource=?2 AND target=?3",
            &[&item.kind, &item.resource, &item.target],
            32,
        )?;
        Ok(())
    }
    pub(crate) fn generation_held(&self, generation: i64) -> OverlayResult<bool> {
        self.available()?;
        Ok(self
            .open
            .borrow()
            .captured_generations
            .rows
            .contains_key(&generation))
    }
    /// One weighted live-state maintenance turn. It never waits, processes a
    /// whole payload, retries a failure or scans a held population. The daemon
    /// continues this work during foreground service and idle periods.
    pub fn maintain(&self, after: MaintenanceCursor) -> OverlayResult<Option<MaintenanceStep>> {
        self.available()?;
        if !self.maintenance_ready.get() && !self.releases_waiting() {
            return Ok(None);
        }
        self.atomic_cleanup(|| {
            // A step is already one bounded page: a release inside it queues.
            self.release_step.set(false);
            if self.releases_waiting() {
                let rows = self.release_forgotten()?;
                return Ok(Some(MaintenanceStep {
                    cursor: after,
                    work: ReclaimStep {
                        rows,
                        data_bytes: 0,
                        done: true,
                    },
                }));
            }
            let item = self
                .query(
                    StatementKind::Reclaim,
                    READY,
                    &[&after.0[0], &after.0[1], &after.0[2]],
                    32,
                    Item::decode,
                )?
                .pop();
            let Some(item) = item else {
                self.maintenance_ready.set(false);
                self.forget_touched()?;
                return Ok(None);
            };
            let (rows, bytes, done) =
                if matches!(item.kind, FOLD | RETIRE) && self.generation_held(item.target)? {
                    self.hold_item(&item)?;
                    (0, 0, false)
                } else {
                    match item.kind {
                        FOLD => self.fold_namespace(&item)?,
                        RETIRE => self.retire_generation(&item)?,
                        ORPHAN => self.maintain_orphan(&item, PAGE)?,
                        WAKE_ORPHAN => self.wake_orphan_step(&item)?,
                        WAKE_GENERATION => self.wake_generation_step(&item)?,
                        SERIAL_RETIRE => self.retire_serial(&item, PAGE)?,
                        STALE | STEPS | OPERATION_RECORD => self.clean_live_item(&item)?,
                        STALE_PIECES => self.clean_pieces(&item)?,
                        _ => return Err(OverlayError::Invalid("maintenance kind")),
                    }
                };
            Ok(Some(MaintenanceStep {
                cursor: item.key(),
                work: ReclaimStep {
                    rows,
                    data_bytes: bytes,
                    done,
                },
            }))
        })
    }
    /// Makes ready what waited for `gen`, once nothing awaits it: the job that
    /// settles its capture and the last reader's release both call this, and
    /// the later of the two wakes.
    pub(crate) fn wake_generation(&self, gen: i64) -> OverlayResult<()> {
        if gen != 0 && !self.generation_awaited(gen)? {
            // Only enqueue here: one last-owner release must not update the
            // arbitrarily many serial-retirement targets for this generation.
            // Mostly there is one item, the retirement a Commit queued, and it
            // is ready. Items beyond those looked at count as parked.
            let ready = self.query(StatementKind::Reclaim, GENERATION_ITEMS, &[&gen], 16, |r| {
                r.get::<_, bool>(0)
            })?;
            if ready.len() == ITEMS_SEEN || ready.contains(&false) {
                self.execute(
                    StatementKind::Reclaim,
                    "INSERT INTO cleanup_task(kind,resource,target) VALUES(9,0,?1)
                     ON CONFLICT(kind,resource,target) DO UPDATE SET cursor=0,aux=-1,ready=1",
                    &[&gen],
                    16,
                )?;
                self.maintenance_ready.set(true);
            }
            self.wake_orphan_sources(gen)?;
        }
        Ok(())
    }
}
