//! Binding hints in append-only blocks (#91): each write appends blocks of
//! at most 4,000 bytes per group of 64 serials, a reader merges a group's
//! blocks and drops repeats, and a hint no table row could hold is refused
//! before anything is written.
use crate::support;
use layerfs_history::{records::BindingHint, HistoryCatalog, RecentBindings};
use support::*;

fn hint(child: u64, parent: u64, name: &str) -> BindingHint {
    BindingHint {
        child,
        parent,
        name: name.as_bytes().to_vec(),
    }
}

fn blocks(path: &std::path::Path) -> Vec<(i64, i64, usize)> {
    let sql = rusqlite::Connection::open(path).unwrap();
    let mut statement = sql
        .prepare("SELECT grp,seq,length(body) FROM binding_hint_block ORDER BY grp,seq")
        .unwrap();
    statement
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as usize))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn hints_are_merged_across_blocks_without_repeats() {
    let t = Temp::new("hint-blocks");
    let path = t.join("db");
    let catalog = create(&path);
    // Group 0 holds serials 1..=63; serial 64 starts group 1.
    let mut first = vec![
        hint(7, 1, "b.txt"),
        hint(7, 1, "a.txt"),
        hint(7, 3, "a.txt"),
        hint(63, 1, "last"),
        hint(64, 1, "next-group"),
        hint(7, 1, "a.txt"),
    ];
    // Long names that share no prefix pass one block: the write appends
    // several of one group.
    for index in 0..40u64 {
        first.push(hint(8 + index, 2, &format!("{index}-{}", "x".repeat(200))));
    }
    catalog.record_bindings(&first).unwrap();
    let written = blocks(&path);
    assert!(written.iter().all(|b| b.2 <= 4_000), "{written:?}");
    assert!(
        written.iter().filter(|b| b.0 == 0).count() >= 2,
        "{written:?}"
    );
    assert_eq!(written.iter().filter(|b| b.0 == 1).count(), 1);
    // A second write repeats one hint and adds one: a new block, no change
    // to the stored ones, and the reader shows each binding once.
    catalog
        .record_bindings(&[hint(7, 1, "a.txt"), hint(7, 2, "c.txt")])
        .unwrap();
    let after = blocks(&path);
    assert_eq!(after.len(), written.len() + 1);
    assert!(written.iter().all(|block| after.contains(block)));
    assert_eq!(
        catalog.bindings_of(7).unwrap(),
        vec![
            hint(7, 1, "a.txt"),
            hint(7, 1, "b.txt"),
            hint(7, 2, "c.txt"),
            hint(7, 3, "a.txt"),
        ]
    );
    assert_eq!(catalog.bindings_of(63).unwrap(), vec![hint(63, 1, "last")]);
    assert_eq!(
        catalog.bindings_of(64).unwrap(),
        vec![hint(64, 1, "next-group")]
    );
    assert_eq!(catalog.bindings_of(47).unwrap().len(), 1);
    assert!(catalog.bindings_of(65).unwrap().is_empty());
    assert!(catalog.bindings_of(1 << 40).unwrap().is_empty());
}

/// 1,024 groups with nine blocks each: more than the 8,192 blocks that one
/// statement reads, so the rest follows in a second one.
#[test]
fn the_hints_of_many_inodes_are_read_in_parts() {
    let t = Temp::new("hint-blocks-parts");
    let catalog = create(&t.join("db"));
    let child = |group: u64| group * 64 + 5;
    for parent in 1..=9 {
        let hints: Vec<_> = (1..=1024)
            .map(|group| hint(child(group), parent, "name"))
            .collect();
        catalog.record_bindings(&hints).unwrap();
    }
    // Two serials of one group, and a serial and a group with none.
    catalog.record_bindings(&[hint(70, 3, "other")]).unwrap();
    let mut asked: Vec<u64> = (1..=1024).map(child).collect();
    asked.extend([70, 71, child(5000)]);
    let found = catalog.bindings_of_many(&asked).unwrap();
    assert_eq!(found.len(), asked.len());
    for (serial, hints) in found {
        assert_eq!(hints, catalog.bindings_of(serial).unwrap(), "{serial}");
        let count = match serial {
            70 => 1,
            71 => 0,
            serial if serial == child(5000) => 0,
            _ => 9,
        };
        assert_eq!(hints.len(), count, "{serial}");
    }
}

/// 300 projects of one Store name the same inode serials. A part of a read of
/// recent bindings holds the names of the newest of them, a bounded number of
/// both; the parts after it go on from there, and give every name once.
#[test]
fn recent_bindings_come_in_bounded_parts_the_newest_first() {
    let t = Temp::new("hint-blocks-recent");
    let catalog = create(&t.join("db"));
    let name = |project: u64, child: u64| format!("{child}-of-{project}");
    for project in 1..=300 {
        let hints: Vec<_> = (1..=60)
            .map(|child| hint(child, project, &name(project, child)))
            .collect();
        catalog.record_bindings(&hints).unwrap();
    }
    let all: Vec<_> = (1..=300)
        .map(|project| hint(7, project, &name(project, 7)))
        .collect();
    assert_eq!(catalog.bindings_of(7).unwrap(), all);
    // Serials of one group, and one of a group with no block.
    for asked in [vec![7, 5000], (1..=60).collect::<Vec<_>>()] {
        let (mut read, mut given, mut parts) = (RecentBindings::default(), Vec::new(), Vec::new());
        while !read.ended() {
            let found = catalog.recent_bindings(&asked, &mut read).unwrap();
            assert!(found.keys().copied().eq(asked.iter().copied()));
            assert!(found.get(&5000).is_none_or(Vec::is_empty));
            let part = &found[&7];
            assert!(found
                .values()
                .all(|hints| hints.is_empty() || hints.len() == part.len()));
            // The projects this part tells of come right before the last ones.
            let before = all.len() - given.len();
            assert_eq!(*part, all[before - part.len()..before]);
            given.extend(part.iter().cloned());
            parts.push(part.len());
        }
        assert_eq!(given.len(), all.len(), "{parts:?}");
        // The first part takes about 8 KiB of a group. One that asks for a
        // single name goes on with more, one that asks for sixty does not.
        assert!((4..20).contains(&parts[0]), "{parts:?}");
        assert_eq!(parts.len() <= 4, asked.len() == 2, "{parts:?}");
        assert!(
            parts.iter().all(|part| part * asked.len() <= 4_000),
            "{parts:?}"
        );
    }
}

/// Files saved one by one leave a small block each, and the first part holds
/// them all. A block that cannot be decoded counts as one that is not there.
#[test]
fn the_first_recent_part_holds_many_small_blocks_and_skips_a_damaged_one() {
    let t = Temp::new("hint-blocks-small");
    let path = t.join("db");
    let catalog = create(&path);
    for child in 1..=60 {
        catalog
            .record_bindings(&[hint(child, 100, "file.txt")])
            .unwrap();
    }
    let asked: Vec<u64> = (1..=60).collect();
    let recent = || {
        let mut read = RecentBindings::default();
        let found = catalog.recent_bindings(&asked, &mut read).unwrap();
        assert!(read.ended());
        found
    };
    assert_eq!(recent(), catalog.bindings_of_many(&asked).unwrap());
    let sql = rusqlite::Connection::open(&path).unwrap();
    let changed = sql
        .execute(
            "UPDATE binding_hint_block SET body = zeroblob(length(body)) WHERE seq = 9",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let found = recent();
    assert!(found[&9].is_empty());
    assert_eq!(found.values().filter(|hints| hints.len() == 1).count(), 59);
    assert!(catalog.bindings_of_many(&asked).is_err());
}

#[test]
fn a_hint_no_row_could_hold_is_refused_and_nothing_is_written() {
    let t = Temp::new("hint-blocks-refused");
    let path = t.join("db");
    let catalog = create(&path);
    for bad in [
        hint(0, 1, "a"),
        hint(1, 0, "a"),
        hint(1, 1, ""),
        BindingHint {
            child: 1,
            parent: 1,
            name: vec![b'n'; 256],
        },
    ] {
        assert!(catalog.record_bindings(&[hint(2, 1, "fine"), bad]).is_err());
    }
    assert!(blocks(&path).is_empty());
    assert!(catalog.bindings_of(2).unwrap().is_empty());
}

#[test]
fn a_changed_block_fails_the_read_of_its_group() {
    let t = Temp::new("hint-blocks-corrupt");
    let path = t.join("db");
    let catalog = create(&path);
    catalog.record_bindings(&[hint(5, 1, "name")]).unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    let mut body: Vec<u8> = sql
        .query_row("SELECT body FROM binding_hint_block", [], |r| r.get(0))
        .unwrap();
    body[3] ^= 0x10;
    sql.execute("UPDATE binding_hint_block SET body=?1", [body])
        .unwrap();
    assert!(catalog.bindings_of(5).is_err());
    assert!(catalog.bindings_of(64).unwrap().is_empty());
}

/// Bit by bit, as the polynomial defines it.
#[test]
fn the_sum_of_a_block_is_its_crc32c() {
    let sum = |bytes: &[u8]| {
        !bytes.iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0x82F6_3B78 * (crc & 1))
            })
        })
    };
    let block_sum = layerfs_persistence::internals::block_sum;
    assert_eq!(block_sum(b"123456789"), 0xE306_9283);
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let bytes: Vec<u8> = (0..4_100)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as u8
        })
        .collect();
    for length in (0..80).chain(3_980..=4_000) {
        for start in 0..9 {
            let part = &bytes[start..start + length];
            assert_eq!(block_sum(part), sum(part), "{length} bytes from {start}");
        }
    }
}

/// The blocks of four fixed hints, byte for byte (see
/// `tools/test_store_blocks.py`).
#[test]
fn the_block_format_is_the_documented_one() {
    let t = Temp::new("hint-blocks-golden");
    let path = t.join("db");
    let catalog = create(&path);
    catalog
        .record_bindings(&[
            hint(7, 1, "a.txt"),
            hint(7, 1, "b.txt"),
            hint(9, 2, "a.txt"),
            hint(70, 1, "x"),
        ])
        .unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    let mut statement = sql
        .prepare("SELECT grp,seq,body FROM binding_hint_block ORDER BY grp")
        .unwrap();
    let rows: Vec<(i64, i64, Vec<u8>)> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let unhex = |hex: &str| -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    };
    assert_eq!(
        rows,
        vec![
            (
                0,
                1,
                unhex("010307020005612e74787400000005622e74787402020005612e7478742d1e97ab")
            ),
            (1, 1, unhex("0101060200017860fbeefb")),
        ]
    );
}
