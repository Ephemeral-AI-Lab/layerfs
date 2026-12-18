//! #1304: the PostgreSQL inode value block read (`values_sql`) reaches
//! `inode_value_block` only through `inode_value_block_pkey`. On a table
//! large enough that the `IN` semi-join text it replaced planned a
//! `Seq Scan` (its generic plan, and its custom plans from a few ranges
//! up), the generic plan and the custom plans for 1 and 64 ranges scan the
//! table through the index only. Its rows equal an oracle's for whole-table,
//! overlapping, in-block and between-block ranges with and without a held
//! list, and reads through a Store session hand back the published values.
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains;

use layerfs_content::{inode_leaf::INODE_VALUE_BYTES, ObjectId};
use layerfs_persistence::internals::{postgresql_reads, postgresql_values_sql, PostgresRead};
use layerfs_storage::{
    location::InodeValueRow,
    port::{PackPersistence, Publication},
};
use std::collections::BTreeSet;

/// Blocks published: block `k` holds the `RUN` ordinals from
/// `1 + GAP * k`, and no block holds the ordinals between runs.
const BLOCKS: u32 = 2_000;
const RUN: u32 = 3;
const GAP: u32 = 10;

/// One block as the read returns it: first and last ordinal, and the body.
type Block = (i64, i64, Option<Vec<u8>>);

/// One read of the oracle check: its name, the low and high ends of its
/// ranges, and the held first ordinals.
type Case = (&'static str, Vec<i64>, Vec<i64>, Vec<i64>);

fn first(block: u32) -> u32 {
    1 + GAP * block
}

fn value(ordinal: u32) -> InodeValueRow {
    let mut value = [0; INODE_VALUE_BYTES];
    value[9..41].copy_from_slice(ObjectId::for_bytes(&ordinal.to_le_bytes()).as_bytes());
    InodeValueRow { ordinal, value }
}

/// A disposable Store holding the blocks, with fresh planner statistics.
fn store(tag: &str) -> Option<chains::Store> {
    let url = chains::url()?;
    let store = chains::Store::new(&url, tag);
    store
        .handles
        .storage
        .publish(&Publication {
            inode_values: (0..BLOCKS)
                .flat_map(|block| (first(block)..first(block) + RUN).map(value))
                .collect(),
            ..Publication::default()
        })
        .unwrap();
    let mut admin = store.admin();
    admin.batch_execute("ANALYZE inode_value_block").unwrap();
    assert_eq!(stored(&mut admin).len(), BLOCKS as usize, "one block a run");
    Some(store)
}

fn stored(admin: &mut postgres::Client) -> Vec<Block> {
    rows(admin.query(
        "SELECT first_ordinal,last_ordinal,body FROM inode_value_block ORDER BY first_ordinal",
        &[],
    ))
}

fn rows(answer: Result<Vec<postgres::Row>, postgres::Error>) -> Vec<Block> {
    answer
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

/// `count` one-ordinal ranges spread over the table, each inside a block.
fn spread(count: u32) -> (Vec<i64>, Vec<i64>) {
    let lows: Vec<i64> = (0..count)
        .map(|at| i64::from(first(at * (BLOCKS / count)) + 1))
        .collect();
    (lows.clone(), lows)
}

/// An array spelled inline as the bound value would be.
fn array(values: &[i64]) -> String {
    let values: Vec<String> = values.iter().map(i64::to_string).collect();
    format!("'{{{}}}'::bigint[]", values.join(","))
}

/// The plan as text: `simple_query` returns `json` as text.
fn explain(admin: &mut postgres::Client, sql: &str) -> String {
    admin
        .simple_query(sql)
        .unwrap()
        .into_iter()
        .filter_map(|m| match m {
            postgres::SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
            _ => None,
        })
        .collect()
}

/// The plan nodes of an `EXPLAIN (FORMAT JSON)` text: node type, relation
/// and index, each from the node's own keys (before its `Plans`), as
/// `history_scaling.rs` reads them.
fn nodes(plan: &str) -> Vec<(String, Option<String>, Option<String>)> {
    let field = |segment: &str, name: &str| {
        let key = format!("\"{name}\": \"");
        segment.find(&key).map(|at| {
            let rest = &segment[at + key.len()..];
            rest[..rest.find('"').unwrap()].to_owned()
        })
    };
    plan.split("\"Node Type\": \"")
        .skip(1)
        .map(|segment| {
            let own = &segment[..segment.find("\"Plans\"").unwrap_or(segment.len())];
            (
                own[..own.find('"').unwrap()].to_owned(),
                field(own, "Relation Name"),
                field(own, "Index Name"),
            )
        })
        .collect()
}

/// Asserts `plan` reaches `inode_value_block` through its primary key and
/// never scans it sequentially.
fn assert_indexed(what: &str, plan: &str) {
    let nodes = nodes(plan);
    assert!(
        !nodes.iter().any(|(kind, relation, _)| kind == "Seq Scan"
            && relation.as_deref() == Some("inode_value_block")),
        "{what}: sequential scan of inode_value_block\n{plan}"
    );
    assert!(
        nodes
            .iter()
            .any(|(_, _, index)| index.as_deref() == Some("inode_value_block_pkey")),
        "{what}: inode_value_block is not reached through inode_value_block_pkey\n{plan}"
    );
}

#[test]
fn value_block_read_never_scans_the_table() {
    let Some(store) = store("value_block_plans") else {
        return;
    };
    let sql = postgresql_values_sql(&store.name);
    let mut admin = store.admin();
    let generic = explain(
        &mut admin,
        &format!("EXPLAIN (GENERIC_PLAN, FORMAT JSON) {sql}"),
    );
    assert_indexed("generic plan", &generic);
    for count in [1, 64] {
        let (lows, highs) = spread(count);
        let custom = sql
            .replace("$1::bigint[]", &array(&lows))
            .replace("$2::bigint[]", &array(&highs))
            .replace("$3::bigint[]", &array(&[i64::from(first(1))]));
        assert!(!custom.contains('$'), "every parameter bound: {custom}");
        let plan = explain(&mut admin, &format!("EXPLAIN (FORMAT JSON) {custom}"));
        assert_indexed(&format!("custom plan, {count} ranges"), &plan);
    }
}

/// The blocks the read returns: for each range, those from the last block
/// starting at or before its low end through its high end; each once, less
/// the held ones, in first-ordinal order.
fn oracle(blocks: &[Block], lows: &[i64], highs: &[i64], held: &[i64]) -> Vec<Block> {
    let mut firsts = BTreeSet::new();
    for (low, high) in lows.iter().zip(highs) {
        let start = blocks
            .iter()
            .map(|block| block.0)
            .filter(|first| first <= low)
            .max()
            .unwrap_or(0);
        firsts.extend(
            blocks
                .iter()
                .map(|block| block.0)
                .filter(|first| (start..=*high).contains(first)),
        );
    }
    blocks
        .iter()
        .filter(|block| firsts.contains(&block.0) && !held.contains(&block.0))
        .cloned()
        .collect()
}

#[test]
fn value_block_read_equals_an_oracle() {
    let Some(store) = store("value_block_oracle") else {
        return;
    };
    let sql = postgresql_values_sql(&store.name);
    let mut admin = store.admin();
    let blocks = stored(&mut admin);
    let at = |block: u32| i64::from(first(block));
    let end = at(BLOCKS);
    let (lows, highs) = spread(64);
    let cases: Vec<Case> = vec![
        ("whole table", vec![1], vec![end], vec![]),
        (
            "whole table, every third block held",
            vec![1],
            vec![end],
            (0..BLOCKS).step_by(3).map(at).collect(),
        ),
        (
            "overlapping ranges",
            vec![5, 2, 30, 31, 1_000],
            vec![45, 25, 32, 900, 1_500],
            vec![at(1), at(4), at(50), 7],
        ),
        (
            "ranges inside one block",
            vec![12, 13, 12],
            vec![12, 13, 13],
            vec![],
        ),
        (
            "ranges between blocks",
            vec![4, 18, 95],
            vec![9, 20, 99],
            vec![at(9)],
        ),
        (
            "before the first block and past the last",
            vec![0, end + 5],
            vec![0, end + 50],
            vec![],
        ),
        (
            "64 ranges, every fourth block held",
            lows.clone(),
            highs,
            lows.iter().step_by(4).map(|low| low - 1).collect(),
        ),
        ("no range", vec![], vec![], vec![at(2)]),
    ];
    for (what, lows, highs, held) in cases {
        let read = rows(admin.query(&sql, &[&lows, &highs, &held]));
        assert_eq!(read, oracle(&blocks, &lows, &highs, &held), "{what}");
        assert!(
            !read.is_empty() || what == "no range",
            "{what}: no block read"
        );
    }

    // The same blocks through a Store session: an autocommit read of
    // scattered ordinals, then one snapshot transaction whose reads hold
    // the blocks read ahead and leave them out of later statements.
    let asked: Vec<u32> = (0..BLOCKS)
        .step_by(16)
        .flat_map(|block| [first(block), first(block) + RUN - 1])
        .collect();
    let mut read = Vec::new();
    store
        .handles
        .storage
        .inode_values(&asked, &mut read)
        .unwrap();
    assert_eq!(read, asked.iter().copied().map(value).collect::<Vec<_>>());
    let steps = [
        PostgresRead::Values(vec![first(1) + 1], 5 * GAP),
        PostgresRead::Values(vec![first(0) + 1, first(4) + 4], 3 * GAP),
        PostgresRead::Values(vec![first(5), first(6) + 2, first(7) + 1], 0),
    ];
    let outcome = postgresql_reads(&store.handles, &steps).unwrap();
    let sent: Vec<u64> = outcome.iter().map(|step| step.statements).collect();
    assert_eq!(sent, [1, 1, 0], "held blocks answer the last read");
    let handed: Vec<Vec<InodeValueRow>> = outcome.into_iter().map(|step| step.values).collect();
    let runs = |blocks: &[u32]| -> Vec<InodeValueRow> {
        blocks
            .iter()
            .flat_map(|block| (first(*block)..first(*block) + RUN).map(value))
            .collect()
    };
    assert_eq!(handed, [runs(&[1]), runs(&[0]), runs(&[5, 6, 7])]);
}
