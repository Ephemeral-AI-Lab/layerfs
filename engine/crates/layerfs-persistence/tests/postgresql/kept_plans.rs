//! One plan per connection. The reads by key a session sends outside a
//! transaction show the planner no array (`session::prepare::hidden`), so
//! the server keeps the plan for any values from the sixth execution on, for
//! 1 and for 64 ids; on tables large enough to be scanned otherwise, that
//! plan reaches them through their keys only, and its rows are those of the
//! plans made for the values. A plan the server keeps since the tables had a
//! few dozen rows does so too, and is still right once they have grown; so
//! does one of the history's reads of many rows by key, whose values the
//! planner sees. The statements of a publish, a fused Commit and a mount are
//! planned for any values from the first time, the rows of a publish on a
//! Store with no row yet, and read no table that grows with the Store but by
//! its keys.
//! Needs `LAYERFS_TEST_POSTGRES_URL` (PostgreSQL 16 or newer); NOT_RUN
//! without it.
use crate::chains;
use crate::support::pg::fixture::FixtureDb;

use layerfs_persistence::internals::postgresql_kept_texts;

/// Rows of each table that grows, [`filled`].
const ROWS: usize = 5_000;

/// What a pack of chunks has before its one group of 8 bytes, as SQL: its magic
/// and version 25, one group, 48 bytes; and in the directory the group's place,
/// byte 40, and its length, stored and decoded.
const CHUNK_PACK: &str = "decode('4c465041434b0000\
    19000000010000003000000000000000\
    28000000080000000800000001000000','hex')";

/// The tables every Store's size is in.
const GROWING: [&str; 10] = [
    "pack",
    "object_location",
    "inode_value_block",
    "binding_hint_block",
    "branch",
    "commit",
    "commit_lineage",
    "layer",
    "layer_lineage",
    "gc_intent",
];

/// The identity of the `n`th project, Branch, Commit or Layer as SQL: the byte
/// of its kind before a digest of `n`.
fn project(n: &str) -> String {
    format!("('\\x31'::bytea||substring(sha256(int8send({n})) FROM 1 FOR 16))")
}
fn branch(n: &str) -> String {
    format!("('\\x11'::bytea||substring(sha256(int8send({n})) FROM 1 FOR 16))")
}
fn commit(n: &str) -> String {
    format!("('\\x12'::bytea||sha256(int8send({n})))")
}
fn layer(n: &str) -> String {
    format!("('\\x32'::bytea||sha256(int8send({n})))")
}

/// A Store with `count` rows in each of them, analyzed.
fn filled(url: &str, tag: &str, count: usize) -> chains::Store {
    let store = chains::Store::new(url, tag);
    let mut admin = store.admin();
    fill(&mut admin, 1, count);
    // Not a plain `ANALYZE`: that takes the tables of the tests beside it too.
    let analyze = format!("ANALYZE {}", GROWING.join(","));
    admin.batch_execute(&analyze).unwrap();
    store
}

/// The rows `from` to `to` of each: object `n` is alone in pack `n`, a pack of
/// chunks with one group of 8 bytes; value block `n` holds the ordinals from
/// `10 * n` to `10 * n + 2`, hint block `n` is alone in group `n`, and Layer
/// `n` of the one project publishes Commit `n` of Branch `n` over Layer
/// `n - 1`.
fn fill(admin: &mut postgres::Client, from: usize, to: usize) {
    let (stack, own) = (project("1"), layer("n"));
    let (first, below) = (layer("1"), layer("n-1"));
    let (source, saved) = (branch("n"), commit("n"));
    // No project row, as the references are not checked here.
    admin
        .batch_execute(&format!(
            "SET session_replication_role=replica; \
             INSERT INTO binding_hint_block(grp,seq,body) \
             SELECT n,n,sha256(int8send(n)) FROM generate_series({from},{to}) n; \
             INSERT INTO branch(branch_id,layer_stack_id,name,base_layer_id) \
             SELECT {source},{stack},'b'||n,{first} FROM generate_series({from},{to}) n; \
             INSERT INTO \"commit\"(commit_id,layer_stack_id,root_id,base_layer_id,branch_id,via,created_ms,lww) \
             SELECT {saved},{stack},sha256(''),{first},{source},1,0,'' FROM generate_series({from},{to}) n; \
             INSERT INTO commit_lineage(commit_id,run,depth,newest) \
             SELECT {saved},{saved},1,0 FROM generate_series({from},{to}) n; \
             INSERT INTO layer(layer_id,layer_stack_id,root_id,overwrote,parent_layer_id,source_branch_id,source_commit_id) \
             SELECT {own},{stack},sha256(''),'',CASE WHEN n>1 THEN {below} END,\
             CASE WHEN n>1 THEN {source} END,CASE WHEN n>1 THEN {saved} END \
             FROM generate_series({from},{to}) n; \
             INSERT INTO layer_lineage(layer_id,layer_stack_id,height,overwrote_count) \
             SELECT {own},{stack},n-1,0 FROM generate_series({from},{to}) n; \
             INSERT INTO pack(pack_id,domain,digest,length,directory,body) \
             SELECT n,1,sha256(b),48,substring(b FROM 1 FOR 40),b \
             FROM (SELECT n,{CHUNK_PACK}||int8send(n) AS b FROM generate_series({from},{to}) n) made; \
             INSERT INTO object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) \
             SELECT sha256(int8send(n)),1,8,n,0,0,'' FROM generate_series({from},{to}) n; \
             INSERT INTO inode_value_block(first_ordinal,last_ordinal,body) \
             SELECT 10*n,10*n+2,sha256(int8send(n)) FROM generate_series({from},{to}) n; \
             RESET session_replication_role",
        ))
        .unwrap();
}

/// The rows of `sql` as text, `NULL` as `-`.
fn rows(admin: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    let messages = admin.simple_query(sql).unwrap();
    let row = |message| match message {
        postgres::SimpleQueryMessage::Row(row) => {
            let column = |at| row.get(at).unwrap_or("-").to_owned();
            Some((0..row.len()).map(column).collect())
        }
        _ => None,
    };
    messages.into_iter().filter_map(row).collect()
}

/// The plan of `sql`, with the planner's estimates.
fn plan(admin: &mut postgres::Client, options: &str, sql: &str) -> String {
    let answer = rows(admin, &format!("EXPLAIN ({options}FORMAT JSON) {sql}"));
    answer.concat().concat()
}

/// The nodes of `plan` that reach a growing table through anything but a
/// probe of its key.
fn unkeyed(plan: &str) -> Vec<String> {
    let mut found = Vec::new();
    for node in plan.split("\"Node Type\": \"").skip(1) {
        let own = &node[..node.find("\"Plans\"").unwrap_or(node.len())];
        let kind = &own[..own.find('"').unwrap()];
        let on = |table: &&&str| own.contains(&format!("\"Relation Name\": \"{table}\""));
        if let Some(table) = GROWING.iter().find(on) {
            let probes = ["\"Index Cond\"", "\"Recheck Cond\""];
            let keyed = probes.iter().any(|by| own.contains(by));
            if !keyed && kind != "ModifyTable" {
                found.push(format!("{kind} on {table}"));
            }
        }
    }
    found
}

/// The values of a read named `what` for the objects, packs, blocks or groups
/// `ns`, or up to the last of them, as SQL literals, and the rows it answers.
fn values(what: &str, ns: &[usize]) -> (String, usize) {
    let list = |each: &dyn Fn(usize) -> String| {
        let each: Vec<String> = ns.iter().map(|n| each(*n)).collect();
        each.join(",")
    };
    let ids = format!(
        "ARRAY[{}]::bytea[]",
        list(&|n| format!("sha256(int8send({n}))"))
    );
    let packs = format!("ARRAY[{}]::bigint[]", list(&|n| n.to_string()));
    let ints = |each: &dyn Fn(usize) -> String| format!("ARRAY[{}]::int4[]", list(each));
    let ones = ints(&|_| "1".to_owned());
    let positions: Vec<String> = (1..=ns.len()).map(|at| at.to_string()).collect();
    let lengths = ints(&|_| "8".to_owned());
    let last = ns[ns.len() - 1].to_string();
    match what {
        "locate" | "locate twice" => (ids, ns.len()),
        "chains" => (ids, 2 * ns.len()),
        // Its packs are packs of chunks, so no whole body comes with them.
        "chains and packs" | "chains and base packs" => {
            (format!("{ids},ARRAY[]::bigint[],1000000"), 2 * ns.len())
        }
        // An object's row, its pack's and the group it lies in.
        "chains and groups" => (
            format!("{ids},ARRAY[]::bigint[],1000000,1000000,ARRAY[]::bigint[]"),
            3 * ns.len(),
        ),
        "packs" => (packs, ns.len()),
        "whole packs" => (format!("{packs},1000000,1000000"), ns.len()),
        "heads ahead" => (format!("{packs},64,1000000"), ns.len()),
        "prefixes" => (format!("{packs},24"), ns.len()),
        "hint blocks" => (format!("{packs},ARRAY[0,0,1000]::bigint[]"), ns.len()),
        "newest hint blocks" => {
            let below = list(&|_| i64::MAX.to_string());
            let values = format!("{packs},ARRAY[{below}]::bigint[],ARRAY[1000,8]::bigint[]");
            (values, ns.len())
        }
        "publications" => (format!("{},{}", layer(&last), ns.len()), ns.len()),
        "Commits by prefix" => {
            let id = commit(&last);
            (format!("{},{id},{id}", project("1")), 1)
        }
        "Layers by prefix" => {
            let id = layer(&last);
            (format!("{},{id},{id}", project("1")), 1)
        }
        "ranges" | "ranges each" => (
            format!(
                "{packs},{ones},{lengths},ARRAY[{}]::int4[],{ones},{ones},{lengths}",
                positions.join(",")
            ),
            ns.len(),
        ),
        "values" => {
            let ordinals = format!("ARRAY[{}]::bigint[]", list(&|n| format!("{}", 10 * n + 1)));
            (format!("{ordinals},{ordinals},ARRAY[]::bigint[]"), ns.len())
        }
        _ => panic!("no values for {what}"),
    }
}

#[test]
fn a_read_by_key_keeps_one_plan_for_any_values() {
    let Some(url) = chains::url() else {
        return;
    };
    let store = filled(&url, "kept_plans", ROWS);
    let texts = postgresql_kept_texts(&store.handles);
    let mut admin = store.admin();
    for (what, sql) in &texts.reads {
        let any = plan(&mut admin, "GENERIC_PLAN, ", sql);
        assert_eq!(unkeyed(&any), [""; 0], "{what}: {any}");
        for count in [1, 64] {
            let ns: Vec<usize> = (0..count).map(|at| 7 + at * (ROWS / count - 1)).collect();
            let (values, expected) = values(what, &ns);
            admin
                .batch_execute(&format!("PREPARE read AS {sql}"))
                .unwrap();
            let mut answers: Vec<_> = (0..8)
                .map(|_| {
                    let mut answer = rows(&mut admin, &format!("EXECUTE read({values})"));
                    answer.sort();
                    answer
                })
                .collect();
            let plans =
                "SELECT custom_plans,generic_plans FROM pg_prepared_statements WHERE name='read'";
            assert_eq!(rows(&mut admin, plans), [["5", "3"]], "{what}, {count} ids");
            assert_eq!(answers[0].len(), expected, "{what}, {count} ids: rows");
            answers.dedup();
            assert_eq!(answers.len(), 1, "{what}, {count} ids: the plans' rows");
            admin.batch_execute("DEALLOCATE read").unwrap();
        }
    }
}

#[test]
fn a_plan_kept_from_a_small_store_suits_it_once_it_has_grown() {
    let Some(url) = chains::url() else {
        return;
    };
    // The server drops every plan of a session when a schema is made or
    // dropped in its database, as the tests beside this one do.
    let own = FixtureDb::empty(&url, "grown_plans");
    let store = filled(&own.url, "grown_plans", 51);
    let mut admin = store.admin();
    // The server analyzes a table by itself from 51 changed rows on, and
    // plans anew then. Here it never does, so what it keeps stays the plan
    // of 51 rows.
    for table in GROWING {
        let stop = format!("ALTER TABLE {table} SET (autovacuum_enabled=off)");
        admin.batch_execute(&stop).unwrap();
    }
    // Whether the server keeps the plan for any values of a read whose values
    // it sees depends on them; here it keeps every one, from the first on.
    let keep = "SET plan_cache_mode=force_generic_plan";
    admin.batch_execute(keep).unwrap();
    let mut texts = postgresql_kept_texts(&store.handles);
    texts.reads.append(&mut texts.history);
    let mut kept = Vec::new();
    for (at, (what, sql)) in texts.reads.iter().enumerate() {
        let prepare = format!("PREPARE read{at} AS {sql}");
        admin.batch_execute(&prepare).unwrap();
        let (values, expected) = values(what, &[7]);
        let run = format!("EXECUTE read{at}({values})");
        assert_eq!(rows(&mut admin, &run).len(), expected, "{what}: rows");
        kept.push(plan(&mut admin, "", &run));
    }
    // Not by `admin`: `fill` sets what makes a session drop its plans.
    fill(&mut store.admin(), 52, ROWS);
    let ns: Vec<usize> = (0..64).map(|at| 7 + at * (ROWS / 64 - 1)).collect();
    let mut scanned = Vec::new();
    for (at, (what, _)) in texts.reads.iter().enumerate() {
        let (values, expected) = values(what, &ns);
        let run = format!("EXECUTE read{at}({values})");
        assert_eq!(rows(&mut admin, &run).len(), expected, "{what}: rows");
        // The plan of the small store is what is judged. That the session still
        // has it is not: work in other databases can make it plan anew.
        for node in unkeyed(&kept[at]) {
            scanned.push(format!("{what}: {node}"));
        }
    }
    assert_eq!(scanned, [""; 0]);
}

#[test]
fn a_publish_scans_no_table_that_grows() {
    let Some(url) = chains::url() else {
        return;
    };
    let mut scanned = Vec::new();
    // While a table has no row, one key of it is as good as another; the
    // rows statement leaves the planner no choice.
    for (count, sent) in [(0, "rows"), (51, "")] {
        let store = filled(&url, "publish_plan", count);
        let texts = postgresql_kept_texts(&store.handles);
        let mut admin = store.admin();
        admin.batch_execute(&texts.publish_begin).unwrap();
        let mode = rows(&mut admin, "SHOW plan_cache_mode");
        assert_eq!(mode, [["force_generic_plan"]]);
        for (what, sql) in texts
            .publish
            .iter()
            .filter(|(what, _)| what.ends_with(sent))
        {
            for node in unkeyed(&plan(&mut admin, "GENERIC_PLAN, ", sql)) {
                scanned.push(format!("{what} from {count} rows: {node}"));
            }
        }
    }
    assert_eq!(scanned, [""; 0]);
}
