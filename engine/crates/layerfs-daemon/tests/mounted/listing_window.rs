//! Real kernel mount: a listing asks the daemon about as often as its entries
//! fill replies of one page, and one request reads about as many names as its
//! reply holds. Both for names of any length, also when it changes from one
//! directory or one name to the next. The kernel's listing is the oracle.
#![cfg(target_os = "linux")]
use crate::mutating;
use layerfs_fuse::request::Opcode;
use layerfs_overlay::StatementKind;
use mutating::{harness, opcodes, quiet, unmounted};
use std::{fs, path::Path};

const NAMES: usize = 600;
/// The bytes of one reply, and of an entry beside its name.
const REPLY: usize = 4096;
const ENTRY: usize = 24;
/// The most names one request reads when all are of the shortest kind.
const WINDOW: u64 = 137;

/// `NAMES` names in order, each of `length` bytes, or of 5 to 101 for zero.
fn names(length: usize) -> Vec<String> {
    let name = |n: usize| {
        let length = if length == 0 {
            5 + n * 7919 % 97
        } else {
            length
        };
        format!("{n:05}{}", "x".repeat(length - 5))
    };
    (0..NAMES).map(name).collect()
}

#[test]
fn a_listing_reads_about_the_names_its_replies_hold() {
    let (fixture, h) = harness("listing-window");
    let ready = h.mount(1);
    let root = Path::new(&ready.directory);
    let lengths = [60, 5, 14, 200, 5, 0];
    for (n, length) in lengths.into_iter().enumerate() {
        let directory = root.join(format!("d{n}"));
        fs::create_dir(&directory).unwrap();
        for name in names(length) {
            fs::File::create(directory.join(name)).unwrap();
        }
    }
    let operation = h.service.operation(ready.token).unwrap();
    let read = || {
        quiet(&h, ready.token);
        let sql = operation.overlay().diagnostics().unwrap().sql_foreground;
        sql.statements[StatementKind::DirectoryEntry as usize].rows_returned
    };
    let mut replies = 0;
    for (n, length) in lengths.into_iter().enumerate() {
        let before = read();
        // Two further opens must see the same complete list within the
        // request and SQL budgets of the first pass.
        for _ in 0..3 {
            let listed = fs::read_dir(root.join(format!("d{n}"))).unwrap();
            let listed: Vec<String> = listed
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(listed, names(length), "names of {length} bytes");
        }
        let read = read() - before;
        let entries = names(length).into_iter().chain([".".into(), "..".into()]);
        let bytes: usize = entries
            .map(|name| (ENTRY + name.len()).next_multiple_of(8))
            .sum();
        replies += bytes.div_ceil(REPLY) as u64;
        println!("LISTING length={length} names={NAMES} bytes={bytes} rows_read={read}");
        assert!(
            read <= NAMES as u64 * 5 / 4 + WINDOW,
            "{read} rows read for {NAMES} names of {length} bytes"
        );
    }
    drop(operation);
    let counts = opcodes(&unmounted(&h, &ready));
    let requests = counts[Opcode::Readdir as usize] + counts[Opcode::Readdirplus as usize];
    // One more request finds the end of each listing, and one more reply may
    // stay short where the length of the names changes.
    assert!(
        requests <= replies + 3 * lengths.len() as u64,
        "{requests} requests for {replies} full replies"
    );
    h.stop();
    fixture.cleanup();
}
