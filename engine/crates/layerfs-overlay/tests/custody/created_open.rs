//! A create takes one kernel lookup, and one descriptor if its reply opens the
//! file. The lookup alone holds a file that lost its last name.
use crate::orphans::plain;
use crate::support::fixture::Temp;
use layerfs_overlay::*;

const FILE: u64 = 50;

/// Creates [`FILE`] in one kernel mutation with the custody of its reply.
fn create(db: &Overlay, mount: KernelMount, effect: KernelEffect) -> Option<OpenFile> {
    let applied = db
        .mutate_kernel_visit(mount, 1, 1, None, |_, _| {
            let changes = Changes {
                created: Some(FILE),
                inodes: vec![plain(FILE, 0, 1)],
                directory_entries: vec![DirectoryEntryChange {
                    parent: 1,
                    name: b"new".to_vec(),
                    binding: Binding::Bound {
                        serial: FILE,
                        inherited: false,
                    },
                }],
                ..Changes::default()
            };
            Ok(Some((changes, effect)))
        })
        .unwrap()
        .unwrap();
    db.reply_attempted(applied.publication).unwrap();
    applied.file
}
fn mounted(temp: &Temp) -> (Overlay, KernelMount) {
    let db = temp.db();
    db.open_workspace([187; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    (db, mount)
}
fn held(db: &Overlay) -> [u64; 3] {
    let open = db.resources().unwrap().open;
    [open.kernel_entries, open.file_handles, open.orphan_files]
}

#[test]
fn a_create_opens_its_file() {
    let temp = Temp::new();
    let (db, mount) = mounted(&temp);
    let before = held(&db);
    let effect = KernelEffect::Open {
        serial: FILE,
        parent: 1,
        writable: true,
    };
    let file = create(&db, mount, effect).expect("the reply opens the file");
    assert_eq!(held(&db), [before[0] + 1, 1, 0]);
    db.kernel_close_file(mount, file.serial(), file.owner_id())
        .unwrap();
    db.kernel_forget_owner(mount, FILE, 1, None).unwrap();
    assert_eq!(held(&db), before);
    db.close().unwrap();
}

/// What a kernel that opens without asking does: the file is created, loses
/// its name and is written and read under the lookup reference, until FORGET.
#[test]
fn a_file_without_a_name_is_read_and_written_under_its_lookup() {
    let temp = Temp::new();
    let (db, mount) = mounted(&temp);
    let before = held(&db);
    let effect = KernelEffect::Entry {
        serial: FILE,
        parent: 1,
        directory: false,
    };
    assert_eq!(create(&db, mount, effect), None);
    let change = |changes: Changes| {
        let serial = if changes.write.is_some() { FILE } else { 1 };
        let applied = db
            .mutate_kernel_visit(mount, 2, serial, None, |_, file| {
                assert_eq!(file, None);
                Ok(Some((changes, KernelEffect::None)))
            })
            .unwrap()
            .unwrap();
        db.reply_attempted(applied.publication).unwrap();
    };
    let write = |offset: u64, data: &[u8], size, nlink| {
        change(Changes {
            inodes: vec![plain(FILE, size, nlink)],
            write: Some(PayloadWrite {
                serial: FILE,
                offset,
                data: data.into(),
            }),
            ..Changes::default()
        });
    };
    let read = || {
        let (_, local) = db.read_kernel_visit(mount, FILE, None, 0, 64).unwrap();
        local.unwrap().data
    };
    write(0, b"named", 5, 1);
    change(Changes {
        detached: Some(FILE),
        inodes: vec![plain(FILE, 5, 0)],
        directory_entries: vec![DirectoryEntryChange {
            parent: 1,
            name: b"new".to_vec(),
            binding: Binding::Removed { inherited: false },
        }],
        ..Changes::default()
    });
    assert_eq!(held(&db), [before[0] + 1, 0, 1]);
    assert_eq!(read(), b"named");
    write(5, b" no more", 13, 0);
    assert_eq!(read(), b"named no more");
    db.kernel_forget_owner(mount, FILE, 1, None).unwrap();
    assert!(db.read_kernel_visit(mount, FILE, None, 0, 64).is_err());
    assert_eq!(held(&db), before);
    db.close().unwrap();
}
