//! The unified file sweep: in-place deleted open files across Commits, bounded
//! hidden-row and layer removal steps, and release after an awaited layer.
use crate::orphans::{maintain, put};
use crate::support::fixture::{
    claims, committed, kernel_close_open_file, kernel_open_file, noise, part, pattern, rows, Temp,
};
use layerfs_overlay::*;
use std::sync::Arc;

fn view(db: &Overlay, open: OpenFile) -> Vec<u8> {
    let mount = db.retained_kernel_mount().unwrap().unwrap();
    let mut data = Vec::new();
    loop {
        let (_, plan) = db
            .read_kernel_visit(
                mount,
                open.serial(),
                Some(open.owner_id()),
                data.len() as u64,
                READ_WINDOW as u32,
            )
            .unwrap();
        let Some(plan) = plan else { return data };
        let size = plan.size as usize;
        let start = plan.offset as usize;
        for (slot, byte) in plan.data.iter().enumerate() {
            let inherited = plan
                .inherited
                .get(slot / 8)
                .is_some_and(|b| b & (1 << (slot % 8)) != 0);
            if !inherited {
                if start + slot == data.len() {
                    data.push(*byte);
                }
            } else if start + slot == data.len() {
                data.push(0);
            }
        }
        if data.len() >= size || plan.data.is_empty() {
            data.truncate(size);
            return data;
        }
    }
}

#[test]
fn deleted_open_file_changes_across_commits_and_sweeps_to_baseline() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([201; 32]).unwrap();
    let baseline = {
        let (pages, free) = db.pages().unwrap();
        pages - free
    };
    let mut source = db.acquire_base_source(1).unwrap();
    let mut file = crate::support::fixture::File::new(&db, source, 7, Vec::new());
    file.write(0, &pattern(20_000, 1));
    let open = kernel_open_file(&db, 1, &file.inode(file.expect.len() as u64), true);
    let mut inode = file.inode(file.expect.len() as u64);
    inode.nlink = 0;
    let publication = db
        .apply(
            source,
            &Changes {
                inodes: vec![inode],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(publication).unwrap();
    let mut expect = file.expect.clone();
    let mut settled = None;
    for round in 0..12_u64 {
        let offset = 100 + (round % 3) * 4096;
        let data = pattern(300, round as u8 + 2);
        let end = (offset as usize + data.len()).max(expect.len());
        expect.resize(end, 0);
        expect[offset as usize..offset as usize + data.len()].copy_from_slice(&data);
        let current = db.source_inode(source, 7).unwrap().unwrap();
        let publication = db
            .apply(
                source,
                &Changes {
                    open: Some(open),
                    inodes: vec![Inode {
                        size: expect.len() as u64,
                        ..current
                    }],
                    write: Some(PayloadWrite {
                        serial: 7,
                        offset,
                        data: Arc::from(data),
                    }),
                    ..Changes::default()
                },
            )
            .unwrap();
        db.reply_attempted(publication).unwrap();
        if round % 3 == 0 {
            expect.truncate(8192);
            let current = db.source_inode(source, 7).unwrap().unwrap();
            let publication = db
                .apply(
                    source,
                    &Changes {
                        open: Some(open),
                        inodes: vec![Inode {
                            size: 8192,
                            ..current
                        }],
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(publication).unwrap();
        }
        if round % 4 == 1 {
            let mut current = db.source_inode(source, 7).unwrap().unwrap();
            current.mode = 0o600;
            let publication = db
                .apply(
                    source,
                    &Changes {
                        open: Some(open),
                        inodes: vec![current],
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(publication).unwrap();
        }
        let seen = db.inode(7).unwrap().unwrap();
        assert_eq!((seen.nlink, seen.size), (0, expect.len() as u64));
        assert!(view(&db, open) == expect, "round {round}");
        db.release_base_source(source).unwrap();
        let capture = db.capture().unwrap();
        if round % 2 == 0 {
            db.install(capture, [round as u8 + 30; 32]).unwrap();
        } else {
            db.resolve_failed_capture(capture).unwrap();
        }
        maintain(&db);
        assert!(view(&db, open) == expect, "after Commit {round}");
        let active = {
            let (pages, free) = db.pages().unwrap();
            pages - free
        };
        if round == 1 {
            settled = Some(active);
        }
        if let Some(first) = settled {
            assert!(
                active <= first,
                "round {round}: active pages {active} > {first}"
            );
        }
        source = db.acquire_base_source(round + 2).unwrap();
    }
    assert_eq!(db.resources().unwrap().open.orphan_files, 1);
    db.release_base_source(source).unwrap();
    kernel_close_open_file(&db, open).unwrap();
    maintain(&db);
    let end = db.resources().unwrap();
    assert_eq!(end.open.orphan_files, 0);
    assert_eq!(end.counts.maintenance_targets, 0);
    assert_eq!(end.counts.payload_cells, 0);
    assert_eq!(end.counts.reference_rows, 0);
    assert_eq!(end.counts.shrink_rows, 0);
    let (pages, free) = db.pages().unwrap();
    assert_eq!(pages - free, baseline, "active pages return to baseline");
    let mount = db.retained_kernel_mount().unwrap().unwrap();
    db.close().unwrap();
    db.revoke_kernel_mount(mount).unwrap();
    maintain(&db);
    let state = db.state().unwrap();
    let resources = db.resources().unwrap();
    assert!(state.closed);
    assert!(state.captured.is_none());
    assert_eq!(state.base_readers, 0);
    assert_eq!(
        (resources.counts.owner_rows, resources.counts.reply_tickets),
        (0, 0)
    );
    assert_eq!(
        db.kernel_mount_state(mount).unwrap(),
        KernelMountState::Revoked
    );
    db.close_database().unwrap();
}

#[test]
fn shrink_keeps_rewritten_cells_and_pieces_on_the_same_layer() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([205; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let content = noise(1 << 20, 7);
    let mut file = committed(&db, source, &content);
    let write_pair = |file: &mut crate::support::fixture::File<'_>, index: u64, salt: u8| {
        let at = index * 8192;
        let from = at + u64::from(salt) * 4096;
        file.write_claimed(
            at,
            part(&content, from, 4096),
            claims(None, &[(at, 4096, from)]),
        );
        file.write(at + 4096, &pattern(4096, salt));
    };
    for index in 0..80 {
        write_pair(&mut file, index, 1);
    }
    file.resize(0);
    // New rows split both descending scans into disjoint runs. Older rows
    // at the intervening offsets must remain hidden after extending again.
    for index in [2, 64] {
        write_pair(&mut file, index, 3);
    }
    file.check();
    let (pieces, cells) = rows(&db, ());
    assert!(pieces > 64 && cells > 14);
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..128 {
        let Some(step) = db.maintain(cursor).unwrap() else {
            break;
        };
        assert!(step.work.rows <= 64);
        assert!(step.work.data_bytes <= 65_536);
        cursor = step.cursor;
    }
    assert_eq!(db.resources().unwrap().counts.maintenance_targets, 0);
    assert_eq!(rows(&db, ()), (2, 2));
    file.check();
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn unified_sweep_keeps_hidden_and_layer_steps_bounded() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([202; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut many = crate::support::fixture::File::new(&db, source, 8, Vec::new());
    for cell in 0..64_u64 {
        many.write(cell * 4096, &pattern(4096, cell as u8));
    }
    many.resize(0);
    assert!(db.resources().unwrap().counts.maintenance_targets > 0);

    let content = noise(1 << 20, 3);
    let mut pieces = committed(&db, source, &content);
    for index in 0..80_u64 {
        let at = 2 * index * 4096;
        pieces.write_claimed(
            at,
            part(&content, at + 4096, 4096),
            claims(None, &[(at, 4096, at + 4096)]),
        );
    }
    pieces.resize(10 * 4096);
    assert_eq!(rows(&db, ()).0, 80);

    let mut cursor = MaintenanceCursor::default();
    let mut steps = 0;
    for _ in 0..2000 {
        let Some(step) = db.maintain(cursor).unwrap() else {
            break;
        };
        assert!(step.work.rows <= 64, "{} rows in one step", step.work.rows);
        assert!(step.work.data_bytes <= 65_536);
        steps += 1;
        cursor = step.cursor;
    }
    assert!(steps >= 3, "{steps} sweep steps");
    let counts = db.resources().unwrap().counts;
    assert_eq!(counts.payload_cells, 0);
    assert_eq!(counts.reference_rows, 5);
    assert_eq!(counts.maintenance_targets, 0);
    pieces.check();

    let mut removed_pieces = pieces.inode(10 * 4096);
    removed_pieces.nlink = 0;
    put(&db, source, removed_pieces, None).unwrap();
    let mut removed_many = many.inode(0);
    removed_many.nlink = 0;
    put(&db, source, removed_many, None).unwrap();
    maintain(&db);
    let end = db.resources().unwrap();
    assert_eq!(end.counts.payload_cells, 0);
    assert_eq!(end.counts.reference_rows, 0);
    assert_eq!(end.counts.shrink_rows, 0);
    assert_eq!(end.counts.maintenance_targets, 0);
    assert_eq!(end.open.orphan_files, 0);
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}
