//! Turn the locator inventory into one physical-order walk.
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
    after: (i64, i64, i64, i64, Vec<u8>, i64),
    open_pack: Option<(i64, usize)>,
    packs_total: u64,
    objects_total: u64,
    bytes_total: u64,
}

#[derive(Clone)]
pub(super) struct Candidate {
    pub id: ObjectId,
    pub pack: i64,
    pub group: i64,
    pub record: i64,
    pub role: i64,
    pub length: i64,
    pub duplicate: bool,
}

impl Inventory {
    pub fn new(view: &dyn View, options: Options<'_>) -> Result<Self, BackendError> {
        let mut scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
        let mut packs_total = 0u64;
        let mut objects_total = 0u64;
        let mut bytes_total = 0u64;
        scratch.observe(options, |scratch| {
            scratch
                .0
                .execute_batch(
                    "CREATE TABLE inventory(pack INTEGER NOT NULL,kind INTEGER NOT NULL,grp INTEGER NOT NULL,rec INTEGER NOT NULL,id BLOB NOT NULL,role INTEGER NOT NULL,length INTEGER NOT NULL,dup INTEGER NOT NULL,seq INTEGER NOT NULL,
                        PRIMARY KEY(pack,kind,grp,rec,id,seq)) WITHOUT ROWID;",
                )
                .map_err(sql)?;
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
                    .prepare_cached("INSERT INTO inventory VALUES (?1,0,-1,-1,x'',0,?2,0,0)")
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
            let mut prev: Option<(Vec<u8>, i64, i64, i64, i64)> = None;
            view.object_inventory(options, &mut |rows| {
                let tx = scratch.0.transaction().map_err(sql)?;
                let mut insert = tx
                    .prepare_cached("INSERT INTO inventory VALUES (?1,1,?2,?3,?4,?5,?6,?7,?8)")
                    .map_err(sql)?;
                let mut mark_prev = tx
                    .prepare_cached("UPDATE inventory SET dup=1 WHERE pack=?1 AND kind=1 AND grp=?2 AND rec=?3 AND id=?4 AND seq=?5")
                    .map_err(sql)?;
                for row in rows {
                    options.check()?;
                    let id: Vec<u8> = row.get(0)?;
                    let pack: i64 = row.get(1)?;
                    let grp: i64 = row.get::<i64>(2).unwrap_or(-1);
                    let rec: i64 = row.get::<i64>(3).unwrap_or(-1);
                    let role: i64 = row.get(4)?;
                    let len: i64 = row.get(5)?;
                    let is_dup = prev.as_ref().is_some_and(|p| p.0.as_slice() == id.as_slice());
                    if is_dup {
                        if let Some((pid, ppack, pgrp, prec, pseq)) = &prev {
                            mark_prev
                                .execute(params![ppack, pgrp, prec, pid, pseq])
                                .map_err(sql)?;
                        }
                    }
                    sequence = sequence.checked_add(1).ok_or(BackendError::Capacity)?;
                    prev = Some((id.clone(), pack, grp, rec, sequence));
                    objects_total = objects_total.saturating_add(1);
                    insert
                        .execute(params![pack, grp, rec, id, role, len, i64::from(is_dup), sequence])
                        .map_err(sql)?;
                }
                drop((insert, mark_prev));
                tx.commit().map_err(sql)
            })
        })?;
        Ok(Self {
            scratch,
            after: (i64::MIN, -1, i64::MIN, i64::MIN, Vec::new(), 0),
            open_pack: None,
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
        let mut query = self
            .scratch
            .0
            .prepare_cached(
                "SELECT pack,kind,grp,rec,id,role,length,dup,seq FROM inventory
                 WHERE (pack,kind,grp,rec,id,seq)>(?1,?2,?3,?4,?5,?6)
                 ORDER BY pack,kind,grp,rec,id,seq LIMIT ?7",
            )
            .map_err(sql)?;
        let mut rows = query
            .query(params![
                self.after.0,
                self.after.1,
                self.after.2,
                self.after.3,
                self.after.4,
                self.after.5,
                (OBJECTS + 1) as i64
            ])
            .map_err(sql)?;
        let mut window = Window::default();
        let mut objects = Vec::new();
        let mut bytes = 0usize;
        let mut taken = 0usize;
        let mut next_pack_id: Option<i64> = None;
        let started_pinned = self.open_pack;
        while let Some(row) = rows.next().map_err(sql)? {
            options.check()?;
            let pack: i64 = row.get(0).map_err(sql)?;
            let kind: i64 = row.get(1).map_err(sql)?;
            let grp: i64 = row.get(2).map_err(sql)?;
            let rec: i64 = row.get(3).map_err(sql)?;
            let id: Vec<u8> = row.get(4).map_err(sql)?;
            let role: i64 = row.get(5).map_err(sql)?;
            let length: i64 = row.get(6).map_err(sql)?;
            let dup: i64 = row.get(7).map_err(sql)?;
            let seq: i64 = row.get(8).map_err(sql)?;

            if started_pinned.is_some_and(|(open_pid, _)| pack != open_pid) || taken >= OBJECTS {
                next_pack_id = Some(pack);
                break;
            }
            if kind == 0 {
                let encoded = encoded_len(length);
                if taken > 0 && bytes.saturating_add(encoded) > PACK_BYTES {
                    next_pack_id = Some(pack);
                    break;
                }
                bytes = bytes.saturating_add(encoded);
                window.packs.push((pack, encoded));
            } else {
                let object = ObjectId::from_bytes(&id).map_err(|_| BackendError::Integrity)?;
                objects.push(Candidate {
                    id: object,
                    pack,
                    group: grp,
                    record: rec,
                    role,
                    length,
                    duplicate: dup != 0,
                });
            }
            taken += 1;
            self.after = (pack, kind, grp, rec, id, seq);
        }
        if window.packs.is_empty() && objects.is_empty() {
            return Ok(None);
        }
        if let Some((open_pid, open_len)) = started_pinned {
            let continues = next_pack_id == Some(open_pid);
            window.pinned_pack = Some(open_pid);
            window.bytes = open_len;
            window.keep_pinned = continues;
            self.open_pack = continues.then_some((open_pid, open_len));
        } else {
            window.bytes = bytes;
            if let Some(&(last_pid, last_len)) = window.packs.last() {
                if next_pack_id == Some(self.after.0) && last_pid == self.after.0 {
                    window.pinned_pack = Some(last_pid);
                    window.keep_pinned = true;
                    self.open_pack = Some((last_pid, last_len));
                }
            }
        }
        Ok(Some((window, objects)))
    }
}

fn encoded_len(length: i64) -> usize {
    usize::try_from(length)
        .ok()
        .filter(|length| (32..=layerfs_storage::policy::SINGLETON_PACK_LIMIT).contains(length))
        .unwrap_or(1)
}

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}
