//! A create whose reply opens the file: one descriptor and one kernel lookup,
//! whether or not its custody was prepared before the publication.
use crate::orphans::plain;
use crate::support::fixture::Temp;
use layerfs_overlay::*;

const FILE: u64 = 50;

/// Creates and opens [`FILE`] in one kernel mutation; the open custody it
/// leaves, then what is left after the file is closed and forgotten.
fn create_open(prepare: bool) -> [OpenStateCounts; 2] {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([187; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let request = 1_u64;
    let effect = KernelEffect::Open {
        serial: FILE,
        parent: 1,
        writable: true,
    };
    let applied = db
        .mutate_kernel_visit(mount, request, 1, None, |_, _| {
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
            if prepare {
                let request = request.to_be_bytes();
                db.prepare_kernel_mutation(mount, request, &changes, effect, false, None)?;
            }
            Ok(Some((changes, effect)))
        })
        .unwrap()
        .unwrap();
    db.reply_attempted(applied.publication).unwrap();
    let held = db.resources().unwrap().open;
    let file = applied.file.expect("the reply opens the file");
    db.kernel_close_file(mount, file.serial(), file.owner_id())
        .unwrap();
    db.kernel_forget_owner(mount, FILE, 1, None).unwrap();
    let left = db.resources().unwrap().open;
    db.close().unwrap();
    [held, left]
}

#[test]
fn a_create_opens_its_file_without_prepared_custody() {
    let prepared = create_open(true);
    assert_ne!(prepared[0], prepared[1], "the open file is not counted");
    assert_eq!(create_open(false), prepared);
}
