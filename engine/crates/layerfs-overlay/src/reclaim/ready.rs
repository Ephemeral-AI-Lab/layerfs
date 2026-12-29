//! Backed ready work with bounded indexed turns and no lifetime-sized roster.
use crate::{Overlay, OverlayError, OverlayResult, ReclaimStep, StatementKind};

pub(crate) const FOLD: i64 = 1;
pub(crate) const RETIRE: i64 = 2;
pub(crate) const OPERATION_RECORD: i64 = 3;
pub(crate) const SWEEP: i64 = 4;
pub(crate) const WAKE_GENERATION: i64 = 5;
/// The next ready item after the one served last, or the first of all when
/// none follows it. The second part runs only when the first gave no row.
const READY: &str = "SELECT * FROM (SELECT kind,resource,target,phase,cursor,aux,bound,name
    FROM cleanup_task INDEXED BY cleanup_task_ready
    WHERE ready=1 AND (kind,resource,target)>(?1,?2,?3) ORDER BY kind,resource,target LIMIT 1)
    UNION ALL SELECT * FROM (SELECT kind,resource,target,phase,cursor,aux,bound,name
    FROM cleanup_task INDEXED BY cleanup_task_ready
    WHERE ready=1 ORDER BY kind,resource,target LIMIT 1) LIMIT 1";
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
    pub bound: i64,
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
            bound: r.get(6)?,
            name: r.get(7)?,
        })
    }
    pub fn key(&self) -> MaintenanceCursor {
        MaintenanceCursor([self.kind, self.resource, self.target])
    }
}
impl Overlay {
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
                        OPERATION_RECORD => self.clean_operation_record(&item)?,
                        SWEEP => self.maintain_sweep(&item, PAGE)?,
                        WAKE_GENERATION => self.wake_generation_step(&item)?,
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
            let waiting = self.query(
                StatementKind::Reclaim,
                "SELECT 1 FROM cleanup_task INDEXED BY cleanup_task_generation
                WHERE ready=0 AND target=?1 LIMIT 1",
                &[&gen],
                8,
                |r| r.get::<_, i64>(0),
            )?;
            if !waiting.is_empty() {
                self.execute(
                    StatementKind::Reclaim,
                    "INSERT INTO cleanup_task(kind,resource,target,ready,phase,cursor,aux,bound,name)
                    VALUES(?1,0,?2,1,0,0,-1,0,X'')
                    ON CONFLICT(kind,resource,target) DO UPDATE SET ready=1,cursor=0,aux=-1",
                    &[&WAKE_GENERATION, &gen],
                    16,
                )?;
                self.maintenance_ready.set(true);
            }
        }
        Ok(())
    }
}
