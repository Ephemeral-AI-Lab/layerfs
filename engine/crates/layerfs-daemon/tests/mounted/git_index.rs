//! Real kernel mount: an imported git index records, number by number, what
//! the mount shows for its files, so git reads none of them again. A change
//! of a shown number has to change what Init writes too. Normal profile.
#![cfg(target_os = "linux")]
use crate::{installed, mounted::Harness};
use layerfs_project::CommandUser;
use layerfs_store_service::store::open::open_store_observed;
use std::{
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

const PATHS: [&str; 3] = ["first", "folder/second", "folder/inner/third"];
const BODY: &[u8] = b"tracked\n";
/// git's name of [`BODY`] (`git hash-object`).
const NAME: [u8; 20] = [
    0x93, 0xa9, 0xe0, 0x6d, 0x23, 0xff, 0xb2, 0x75, 0x41, 0x04, 0x89, 0x40, 0x05, 0x2c, 0x7a, 0x07,
    0x6c, 0x7a, 0x19, 0x5a,
];

/// An index of [`PATHS`], version 2 and without a checksum, that records 77
/// for everything the source showed but a file's mode and length.
fn index() -> Vec<u8> {
    let mut bytes = [
        b"DIRC".as_slice(),
        &2u32.to_be_bytes(),
        &(PATHS.len() as u32).to_be_bytes(),
    ]
    .concat();
    for path in PATHS {
        let mut stat = [77u32; 10];
        (stat[6], stat[9]) = (0o100_644, BODY.len() as u32);
        let start = bytes.len();
        bytes.extend(stat.iter().flat_map(|word| word.to_be_bytes()));
        bytes.extend(NAME);
        bytes.extend([0, path.len() as u8]);
        bytes.extend(path.as_bytes());
        bytes.resize(start + entry_bytes(path), 0);
    }
    bytes.extend([0; 20]);
    bytes
}
fn entry_bytes(path: &str) -> usize {
    (62 + path.len() + 8) / 8 * 8
}

#[test]
fn an_imported_git_index_records_what_the_mount_shows() {
    let fixture = installed::Fixture::built("git-index", |source| {
        fs::create_dir_all(source.join("folder/inner")).unwrap();
        fs::create_dir(source.join(".git")).unwrap();
        fs::write(source.join(".git/index"), index()).unwrap();
        for (n, path) in PATHS.into_iter().enumerate() {
            fs::write(source.join(path), BODY).unwrap();
            let time = UNIX_EPOCH + Duration::new(1_700_000_000 + n as u64, 123_456_789);
            let file = File::open(source.join(path)).unwrap();
            file.set_modified(time).unwrap();
        }
        PATHS.len() + 4
    });
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        8 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    // Init writes the default identity (501:20) into the index; mount it as
    // that owner so every stat word can be compared with what the mount shows.
    let owner = CommandUser::default();
    let harness = Harness::with_command(
        opened.store.clone(),
        &fixture.directory,
        fixture.branch,
        (owner.uid, owner.gid),
    );
    let ready = harness.mount(1);
    let root = Path::new(&ready.directory);
    let imported = fs::read(root.join(".git/index")).unwrap();
    let mut at = 12;
    for path in PATHS {
        let word = |field: usize| {
            let bytes = &imported[at + field..at + field + 4];
            u32::from_be_bytes(bytes.try_into().unwrap())
        };
        let shown = fs::symlink_metadata(root.join(path)).unwrap();
        assert_eq!(
            [
                word(0),
                word(4),
                word(8),
                word(12),
                word(20),
                word(24),
                word(28),
                word(32),
                word(36),
            ],
            [
                shown.ctime() as u32,
                shown.ctime_nsec() as u32,
                shown.mtime() as u32,
                shown.mtime_nsec() as u32,
                shown.ino() as u32,
                shown.mode(),
                shown.uid(),
                shown.gid(),
                shown.len() as u32,
            ],
            "{path}: change time, modification time, inode number, mode, owner, group, length"
        );
        at += entry_bytes(path);
    }

    harness.unmount(&ready);
    harness.stop();
    drop(opened);
    fixture.cleanup();
}
