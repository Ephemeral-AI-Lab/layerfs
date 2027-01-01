//! #272 construction arm: Commits that edit a 16 MiB text file written by
//! `file.write`, so chunked by content (CDC) as real Commits build it. Three
//! edit shapes: SDK `file.edit` calls (each one fused, one-message Commit),
//! `edit.line_mid` replacing one line in the middle and `edit.every_1000th`
//! (`replaceAll`) changing every thousandth line; and `mounted.write_mid`,
//! a kernel write of 4 KiB at 8 MiB through a bound Workspace and its
//! Commit, as a mounted editor's partial write is. An SDK edit reads the
//! whole file before it builds the Commit; the mounted write reads none of
//! it, so construction reads the base's retained ranges itself. Ignored: run by hand,
//! one cold sample per case (a new Store open per case); the two `file.edit`
//! cases run under both 64 KiB (`small64k`) and 16 MiB (`sdk16m`) on identical
//! forked Branches, and `mounted.write_mid` opens with `Store::open_sdk`:
//!
//! ```text
//! cargo test -p layerfs-store-service --test read_round_trips construction_edit -- --ignored --nocapture
//! ```
//!
//! The PostgreSQL arm needs `LAYERFS_TEST_POSTGRES_URL` (NOT_RUN without
//! it). Each case prints one `CONSTRUCTION_EDIT` JSON line: counted work by
//! role (`[connects, round_trips, statements, transactions]`), the Store's
//! object and length lookups (batches and ids), wall time, and the server's
//! top statements when `pg_stat_statements` is loaded.
use crate::rt::{self, branch_arg as branch, path_arg as path, t, Store};

use layerfs_content::filesystem::PathName;
use layerfs_history::{BranchId, HistoryName, WorkspaceId};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::store::{BindRequest, CommitOptions};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::time::Instant;

/// About 16 MiB of numbered lines.
fn text() -> Vec<u8> {
    let (mut text, mut n) = (Vec::with_capacity((16 << 20) + 64), 0u64);
    while text.len() < 16 << 20 {
        text.extend_from_slice(format!("line {n} of a large text file\n").as_bytes());
        n += 1;
    }
    text
}

/// A kernel write of `bytes` at `offset` into `path` on Branch `work`
/// through a bound Workspace, then its Commit (support `sdk.rs`
/// `workspace_commit`, at an offset).
fn mounted_write(opened: &rt::Opened, path: &str, offset: u64, bytes: &[u8]) {
    let request = BindRequest {
        workspace: WorkspaceId::from_authority([7; 32]).unwrap(),
        branch: BranchId::named(rt::stack(), &HistoryName::new(rt::BRANCH).unwrap()),
    };
    let bound = opened.service.store.bind(opened.owner.client(), request);
    let workspace = bound.unwrap().workspace;
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let overlay = operation.overlay();
    let source = overlay.acquire_base_source(route, 9001).unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let mut serial = view.root_serial();
    for name in path.split('/').filter(|part| !part.is_empty()) {
        let name = PathName::new(name).unwrap();
        serial = view.lookup(overlay, serial, &name).unwrap().serial;
    }
    let write = Operation::Write {
        serial,
        position: Position::At(offset),
        data: bytes.to_vec().into(),
    };
    let time = Time {
        seconds: 123,
        nanoseconds: 0,
    };
    let applied = operation
        .workspace()
        .mutate(overlay, operation.ports(), &view, write, time)
        .unwrap();
    let Outcome::Applied { publication, .. } = applied else {
        panic!("Workspace write: {applied:?}");
    };
    overlay.reply_attempted(publication).unwrap();
    drop(view);
    overlay.release_base_source(route, source).unwrap();
    drop(operation);
    let options = CommitOptions {
        caller: None,
        force: false,
        message: Some("mounted write".into()),
        expected: None,
        writeback: false,
    };
    let committed = workspace.commit_captured(&options).unwrap();
    assert!(committed.history.is_some(), "{:?}", committed.history);
    workspace.close().unwrap();
}

fn scenarios(store: &mut Store) {
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("setup");
    rt::fork_work(&opened);
    opened
        .call(
            "file.write",
            vec![
                branch(),
                path("/big.txt"),
                ("bytes", SdkValue::Bytes(text())),
            ],
        )
        .unwrap();
    opened.stop();
    let cases: [(&str, &str, &str, bool); 2] = [
        (
            "edit.line_mid",
            "line 270000 of a",
            "LINE 270000 of a",
            false,
        ),
        (
            "edit.every_1000th",
            "000 of a large",
            "000 OF a large",
            true,
        ),
    ];
    for (cache_label, cache_bytes) in [
        ("small64k", rt::CACHE_BYTES),
        ("sdk16m", layerfs_store_service::SDK_CACHE_BYTES),
    ] {
        // Fork a fresh Branch per cache arm from the initial Commit so both
        // arms edit the exact same base bytes and CDC chunk layout.
        let arm_branch = format!("work-{cache_label}");
        let setup = store.open(&format!("fork-{cache_label}"));
        setup
            .call(
                "branch.fork",
                vec![("name", t(&arm_branch)), ("from", t(rt::BRANCH))],
            )
            .unwrap();
        setup.stop();
        for (case, old, new, all) in cases {
            let label = format!("{case}.{cache_label}");
            let opened = store.open_sized(&label, cache_bytes);
            let mut fields = vec![
                ("branch", t(&arm_branch)),
                path("/big.txt"),
                ("oldText", t(old)),
                ("newText", t(new)),
            ];
            if all {
                fields.push(("replaceAll", SdkValue::Bool(true)));
            }
            let before = opened.service.store.work();
            let (m, reply) = rt::measure_call(store, &opened, &label, "file.edit", fields);
            reply.unwrap();
            let after = opened.service.store.work();
            let lookups = [
                after.object_batches - before.object_batches,
                after.object_ids - before.object_ids,
                after.length_batches - before.length_batches,
                after.length_ids - before.length_ids,
            ];
            print(store, &label, &m, lookups);
            opened.stop();
        }
    }
    let case = "mounted.write_mid";
    let opened = store.open_sdk(case);
    let before = (opened.work(), opened.service.store.work(), store.snapshot());
    let started = Instant::now();
    mounted_write(&opened, "/big.txt", 8 << 20, &[b'#'; 4096]);
    let ms = started.elapsed().as_secs_f64() * 1e3;
    let (work, after) = (
        rt::since(&opened.work(), &before.0),
        opened.service.store.work(),
    );
    let m = rt::Measured {
        case: case.to_owned(),
        roles: [
            rt::counts(&work[0]),
            rt::counts(&work[1]),
            rt::counts(&work[2]),
        ],
        server: store.server_delta(before.2),
        outcome: "Committed".to_owned(),
        ms,
    };
    let lookups = [
        after.object_batches - before.1.object_batches,
        after.object_ids - before.1.object_ids,
        after.length_batches - before.1.length_batches,
        after.length_ids - before.1.length_ids,
    ];
    print(store, case, &m, lookups);
    opened.stop();
}

/// One `CONSTRUCTION_EDIT` line.
fn print(store: &Store, case: &str, m: &rt::Measured, lookups: [u64; 4]) {
    let server = m.server.as_ref().map_or("null".to_owned(), |s| s.json(12));
    println!(
        "CONSTRUCTION_EDIT {{\"backend\":\"{}\",\"case\":\"{case}\",\"writer\":{:?},\"control\":{:?},\"workspace\":{:?},\"lookups\":{lookups:?},\"round_trips\":{},\"statements\":{},\"ms\":{:.1},\"server\":{server}}}",
        store.backend.name(),
        m.roles[0],
        m.roles[1],
        m.roles[2],
        m.roles.iter().map(|r| r[1]).sum::<u64>(),
        m.roles.iter().map(|r| r[2]).sum::<u64>(),
        m.ms,
    );
}

#[test]
#[ignore = "#272 construction arm: run by hand"]
fn construction_edit_sqlite() {
    let mut store = Store::sqlite("construction-edit");
    scenarios(&mut store);
}

#[test]
#[ignore = "#272 construction arm: run by hand"]
fn construction_edit_postgresql() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("construction_edit") else {
        return;
    };
    scenarios(&mut store);
}
