//! Turn the winning-locator inventory into one physical-order walk.
use crate::backend::{error::BackendError, seam::Param};
use crate::diagnostic::{
    pipeline::Window,
    reader::{OBJECTS, PACK_BYTES},
    scratch::Scratch,
    view::View,
    Options,
};
use layerfs_content::ObjectId;
use rusqlite::params;

pub(super) struct Inventory {
    scratch: Scratch,
    after: (i64, Vec<u8>, i64),
    packs_total: u64,
    objects_total: u64,
    bytes_total: u64,
}

pub(super) struct Candidate {
    pub id: ObjectId,
    pub role: i64,
    pub length: i64,
}

impl Inventory {
    pub fn new(view: &dyn View, options: Options<'_>) -> Result<Self, BackendError> {
        let mut scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
        let mut packs_total = 0u64;
        let mut objects_total = 0u64;
        let mut bytes_total = 0u64;
        scratch.observe(options, |scratch| {
            scratch.0.execute_batch(
                "CREATE TABLE inventory(pack INTEGER NOT NULL,id BLOB NOT NULL,role INTEGER NOT NULL,length INTEGER NOT NULL,sequence INTEGER NOT NULL,
                    PRIMARY KEY(pack,id,sequence)) WITHOUT ROWID;"
            ).map_err(sql)?;
            let mut after = 0;
            loop {
                options.check()?;
                let rows = view.query(
                    "SELECT pack_id,length FROM pack WHERE pack_id>?1 ORDER BY pack_id LIMIT 1024",
                    vec![Param::I64(after)],
                )?;
                if rows.is_empty() {
                    break;
                }
                let tx = scratch.0.transaction().map_err(sql)?;
                let mut insert = tx
                    .prepare_cached("INSERT INTO inventory VALUES (?1,x'',0,?2,0)")
                    .map_err(sql)?;
                for row in rows {
                    options.check()?;
                    after = row.get(0)?;
                    let len = row.get::<i64>(1)?;
                    packs_total = packs_total.saturating_add(1);
                    if len > 0 {
                        bytes_total = bytes_total.saturating_add(len as u64);
                    }
                    insert.execute(params![after, len]).map_err(sql)?;
                }
                drop(insert);
                tx.commit().map_err(sql)?;
            }
            let mut sequence = 0_i64;
            view.object_inventory(options, &mut |rows| {
                let tx = scratch.0.transaction().map_err(sql)?;
                let mut insert = tx
                    .prepare_cached("INSERT INTO inventory VALUES (?1,?2,?3,?4,?5)")
                    .map_err(sql)?;
                for row in rows {
                    options.check()?;
                    sequence = sequence.checked_add(1).ok_or(BackendError::Capacity)?;
                    objects_total = objects_total.saturating_add(1);
                    insert.execute(params![row.get::<i64>(1)?, row.get::<Vec<u8>>(0)?,
                        row.get::<i64>(2)?, row.get::<i64>(3)?, sequence]).map_err(sql)?;
                }
                drop(insert);
                tx.commit().map_err(sql)
            })
        })?;
        Ok(Self {
            scratch,
            after: (i64::MIN, Vec::new(), 0),
            packs_total,
            objects_total,
            bytes_total,
        })
    }

    pub fn totals(&self) -> (u64, u64, u64) {
        (self.objects_total, self.packs_total, self.bytes_total)
    }

    pub fn next(
        &mut self,
        options: Options<'_>,
    ) -> Result<Option<(Window, Vec<Candidate>)>, BackendError> {
        let mut query = self.scratch.0.prepare_cached(
            "SELECT pack,id,role,length,sequence FROM inventory WHERE (pack,id,sequence)>(?1,?2,?3) ORDER BY pack,id,sequence LIMIT ?4"
        ).map_err(sql)?;
        let mut rows = query
            .query(params![
                self.after.0,
                self.after.1,
                self.after.2,
                OBJECTS as i64
            ])
            .map_err(sql)?;
        let mut window = Window::default();
        let mut objects = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next().map_err(sql)? {
            options.check()?;
            let pack: i64 = row.get(0).map_err(sql)?;
            let id: Vec<u8> = row.get(1).map_err(sql)?;
            let length: i64 = row.get(3).map_err(sql)?;
            if id.is_empty() {
                let encoded = usize::try_from(length)
                    .ok()
                    .filter(|length| {
                        (32..=layerfs_storage::policy::SINGLETON_PACK_LIMIT).contains(length)
                    })
                    .unwrap_or(1);
                if bytes + encoded > PACK_BYTES && (!window.packs.is_empty() || !objects.is_empty())
                {
                    break;
                }
                bytes += encoded;
                window.packs.push((pack, encoded));
            } else {
                let object = ObjectId::from_bytes(&id).map_err(|_| BackendError::Integrity)?;
                objects.push(Candidate {
                    id: object,
                    role: row.get(2).map_err(sql)?,
                    length,
                });
                window.ids.push(object);
            }
            self.after = (pack, id, row.get(4).map_err(sql)?);
        }
        if window.packs.is_empty() && objects.is_empty() {
            Ok(None)
        } else {
            window.bytes = bytes;
            Ok(Some((window, objects)))
        }
    }
}

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}
