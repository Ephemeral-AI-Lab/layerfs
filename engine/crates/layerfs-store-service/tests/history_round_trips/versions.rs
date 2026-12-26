//! #818 lane RH (H5): a history walk that looks its path up in version
//! windows answers exactly as the walk that looks each version up alone,
//! and refuses where it did. A window reads ahead of the walk through
//! per-object reads, so an object damaged in a version past the point where
//! the walk stops never surfaces, and one in a version the walk reaches
//! refuses there, as before.
//!
//! A window also reads ahead what the walk reads at its versions (#818 H6):
//! lengths, blame's texts, the revisions' metadata. A damaged text past the
//! point where the walk stops never surfaces either, and one the call reaches
//! refuses there.
//!
//! The product's windows ([`Batching::Provider`], on PostgreSQL with the
//! storage reader's per-object demands, #818 lane S) are held to the walk
//! that looks each version up alone ([`Batching::Alone`]). PostgreSQL only
//! (the row windows that name a window's versions are PostgreSQL's);
//! NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
use crate::rt;

use layerfs_history::HistoryName;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::filesystem::{
    cache::Cached,
    paged::{query, revision},
    root,
    text::blame,
    tree::visibility::Visibility,
    versions::{windows_resolved, Batching},
};
use layerfs_store_service::history::rows::Rows;
use layerfs_store_service::StoreService;
use rt::{path_arg as path, t, Store};

fn stack(service: &StoreService) -> layerfs_history::LayerStackRecord {
    service
        .store
        .published(|history| history.layer_stack_named(&HistoryName::new(rt::PROJECT).unwrap()))
        .unwrap()
        .expect("the project")
}

/// `file.blame` of `file` at `name`, as the method runs it, with `batching`.
fn blame(
    service: &StoreService,
    name: &str,
    file: &str,
    batching: Batching,
) -> Result<SdkValue, SdkRefusal> {
    blame_from(service, name, file, 1, batching)
}

/// [`blame`] from line `from`.
fn blame_from(
    service: &StoreService,
    name: &str,
    file: &str,
    from: u64,
    batching: Batching,
) -> Result<SdkValue, SdkRefusal> {
    let stack = stack(service);
    let (reader, snap) = root::open(&service.store, &stack, name)?;
    let cached = Cached::new(&reader)?;
    let seen = Visibility::for_snap(&service.store, &snap)?;
    let mut rows = Rows::new(&service.store);
    blame::blame(
        &mut rows,
        &cached,
        &snap,
        file,
        &seen,
        blame::Window {
            from: Ok(from),
            count: Ok(2000),
        },
        &mut blame::Limits {
            versions: query::MAXIMUM_QUERY_WORK,
            bytes: 64 * 1024 * 1024,
        },
        batching,
    )
}

/// `file.history` of `file` at `name` on Branch `work`, with `batching`.
fn revisions(
    service: &StoreService,
    name: &str,
    file: &str,
    size: Option<i64>,
    batching: Batching,
) -> Result<SdkValue, SdkRefusal> {
    let stack = stack(service);
    let (reader, snap) = root::open(&service.store, &stack, name)?;
    let args = SdkValue::Map(
        size.map(|size| ("pageSize".to_owned(), SdkValue::Int(size)))
            .into_iter()
            .collect(),
    );
    revision::list(
        &service.store,
        &reader,
        snap.node,
        revision::Request {
            path: file,
            traversal: "provenance",
            page: query::result_page(&args)?,
            branch: rt::BRANCH,
            continuation: None,
            stack: stack.id,
            batching,
        },
    )
}

/// The answer or refusal, with both modes required to agree and a window
/// read; returns it.
fn alike(
    label: &str,
    call: impl Fn(Batching) -> Result<SdkValue, SdkRefusal>,
) -> Result<SdkValue, SdkRefusal> {
    let alone = call(Batching::Alone);
    let before = windows_resolved();
    let windowed = call(Batching::Provider);
    assert!(windows_resolved() > before, "{label}: a window was read");
    assert_eq!(windowed, alone, "{label}: windows answer as the lone walk");
    alone
}

#[test]
fn windows_answer_as_the_lone_walk() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("versions_rh") else {
        return;
    };
    let ids = rt::probe_store(&mut store);
    let opened = store.open("versions");
    let service = &opened.service;
    let a = "/hist/a.txt";
    for (label, name) in [("h100", rt::BRANCH), ("h10", ids[9].as_str())] {
        alike(&format!("blame {label}"), |b| blame(service, name, a, b)).unwrap();
        alike(&format!("revision {label}"), |b| {
            revisions(service, name, a, None, b)
        })
        .unwrap();
    }
    alike("blame other", |b| {
        blame(service, rt::BRANCH, "/hist/other.txt", b)
    })
    .unwrap();
    alike("revision page 7", |b| {
        revisions(service, rt::BRANCH, a, Some(7), b)
    })
    .unwrap();
    opened.stop();
}

/// The root of the Commit a `file.write` reply names.
fn root_of(service: &StoreService, reply: &SdkValue) -> Vec<u8> {
    let id = rt::commit_id(reply);
    let node = layerfs_store_service::lookup::node(&id).unwrap();
    let layerfs_history::NodeId::Commit(commit) = node else {
        panic!("a Commit")
    };
    service
        .store
        .published(|history| history.commit(commit))
        .unwrap()
        .expect("the Commit")
        .root
        .as_bytes()
        .to_vec()
}

/// How a test damages the Store: the location row of one object, the
/// bytes of the pack that holds it after its directory (a refused pack,
/// #818 M3 review), or that whole pack row.
#[derive(Clone, Copy, Debug)]
enum Damage {
    Location,
    PackBody,
    Pack,
}

/// `/hist/kept.txt` written once, then 20 Commits that change only
/// `/hist/a.txt` (one line, new each time); then the tree root of the 10th
/// Commit from the head is damaged, in each way in turn and undone after it.
/// Blame of `a.txt` and a one-item revision page stop at the head's parent,
/// before it, and answer as before; blame of `kept.txt` walks every version,
/// reaches it and refuses as before; each with the product's windows and
/// walked alone.
///
/// With the pack row gone (#818 M3 review), the per-object demand's locate
/// (`locate_chains_each`) gives each object located in it that object's own
/// `Io(Malformed)`, the refusal its lone locate meets, and the rest of the
/// window is read: the window refuses only where the lone walk does.
#[test]
fn a_damaged_version_refuses_only_where_the_walk_reaches_it() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("versions_damage_rh") else {
        return;
    };
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("setup");
    rt::fork_work(&opened);
    let write = |file: &str, text: String| {
        opened
            .call(
                "file.write",
                vec![
                    ("branch", t(rt::BRANCH)),
                    path(file),
                    ("bytes", SdkValue::Bytes(text.into_bytes())),
                ],
            )
            .unwrap()
    };
    write("/hist/kept.txt", "kept\n".to_owned());
    let mut roots = Vec::new();
    for n in 0..20 {
        roots.push(root_of(
            &opened.service,
            &write("/hist/a.txt", format!("x{n}\n")),
        ));
    }
    opened.stop();
    let damaged = roots[roots.len() - 10].clone();
    let mut admin = postgres::Client::connect(&store.url, postgres::NoTls).unwrap();
    // A published pack is immutable and its locations reference it: the test
    // lifts both guards for its own session.
    admin
        .batch_execute(&format!(
            "SET search_path TO {}; SET session_replication_role = replica",
            store.schema
        ))
        .unwrap();
    let pack: i64 = admin
        .query_one(
            "SELECT pack_id FROM object_location WHERE object_id = $1",
            &[&damaged],
        )
        .unwrap()
        .get(0);
    admin
        .batch_execute(
            "CREATE TEMP TABLE kept_object_location (LIKE object_location); \
             CREATE TEMP TABLE kept_pack (LIKE pack)",
        )
        .unwrap();
    let mut row = |sql: &str, damage: Damage| {
        let location = matches!(damage, Damage::Location);
        let (table, named) = match location {
            true => ("object_location", "object_id = $1"),
            false => ("pack", "pack_id = $1"),
        };
        let sql = sql.replace("TABLE", table).replace("NAMED", named);
        let changed = match location {
            true => admin.execute(&sql, &[&damaged]),
            false => admin.execute(&sql, &[&pack]),
        };
        changed.unwrap()
    };
    for damage in [Damage::Location, Damage::PackBody, Damage::Pack] {
        let kept = row(
            "INSERT INTO kept_TABLE SELECT * FROM TABLE WHERE NAMED",
            damage,
        );
        assert_eq!(kept, 1, "{damage:?}: the damaged root's row");
        let changed = match damage {
            // Every byte after the pack's directory becomes 0xff; the row
            // keeps its length and directory.
            Damage::PackBody => row(
                "UPDATE pack SET body = directory || decode(repeat('ff', \
                 (length - octet_length(directory))::int), 'hex') WHERE NAMED",
                damage,
            ),
            Damage::Location | Damage::Pack => row("DELETE FROM TABLE WHERE NAMED", damage),
        };
        assert_eq!(changed, 1, "{damage:?}: the damage");
        stops_before(&store, damage);
        row("DELETE FROM TABLE WHERE NAMED", damage);
        let back = row(
            "INSERT INTO TABLE SELECT * FROM kept_TABLE WHERE NAMED",
            damage,
        );
        assert_eq!(back, 1, "{damage:?}: the row put back");
        row("DELETE FROM kept_TABLE WHERE NAMED", damage);
    }
}

/// The calls that end before the damaged version answer, and those that
/// reach it refuse.
fn stops_before(store: &Store, damage: Damage) {
    let opened = store.open(&format!("damaged-{damage:?}"));
    let service = &opened.service;
    let a = "/hist/a.txt";
    let answer = alike("blame stops before", |b| blame(service, rt::BRANCH, a, b));
    assert!(
        answer.is_ok(),
        "{damage:?}: the walk stops before the damage: {answer:?}"
    );
    let page = alike("revision stops before", |b| {
        revisions(service, rt::BRANCH, a, Some(1), b)
    });
    assert!(
        page.is_ok(),
        "{damage:?}: the page ends before the damage: {page:?}"
    );
    let reached = alike("blame reaches it", |b| {
        blame(service, rt::BRANCH, "/hist/kept.txt", b)
    });
    assert!(
        reached.is_err(),
        "{damage:?}: the walk reaches the damage: {reached:?}"
    );
    let listed = alike("revision reaches it", |b| {
        revisions(service, rt::BRANCH, "/hist/kept.txt", None, b)
    });
    assert!(
        listed.is_err(),
        "{damage:?}: the list reaches the damage: {listed:?}"
    );
    opened.stop();
}

/// The object id of `file`'s content in the tree of the Commit a `file.write`
/// reply names.
fn content_of(service: &StoreService, reply: &SdkValue, file: &str) -> Vec<u8> {
    let root = layerfs_content::ObjectId::from_bytes(&root_of(service, reply)).unwrap();
    let stack = stack(service);
    let (reader, _) = root::open(&service.store, &stack, rt::BRANCH).unwrap();
    let cached = Cached::new(&reader).unwrap();
    let entry = cached.entry(root, file).unwrap().expect("the file");
    entry.value.content_root.as_bytes().to_vec()
}

#[test]
fn a_damaged_text_refuses_only_where_the_call_reaches_it() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("versions_text_rh") else {
        return;
    };
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("setup");
    rt::fork_work(&opened);
    // 20 Commits of `/hist/b.txt`: its first line never changes, its second
    // is new each time.
    let mut texts = Vec::new();
    for n in 0..20 {
        let reply = opened
            .call(
                "file.write",
                vec![
                    ("branch", t(rt::BRANCH)),
                    path("/hist/b.txt"),
                    (
                        "bytes",
                        SdkValue::Bytes(format!("keep\nx{n}\n").into_bytes()),
                    ),
                ],
            )
            .unwrap();
        texts.push(content_of(&opened.service, &reply, "/hist/b.txt"));
    }
    opened.stop();
    // The text of the 10th Commit from the head: blame of line 2 and a
    // one-item revision page stop before it; blame of line 1 and the whole
    // revision list reach it.
    let at = texts.len() - 10;
    let mut admin = postgres::Client::connect(&store.url, postgres::NoTls).unwrap();
    admin
        .batch_execute(&format!("SET search_path TO {}", store.schema))
        .unwrap();
    let removed = admin
        .execute(
            "DELETE FROM object_location WHERE object_id = $1",
            &[&texts[at]],
        )
        .unwrap();
    assert_eq!(removed, 1, "the damaged text's location");

    let opened = store.open("damaged");
    let service = &opened.service;
    let b = "/hist/b.txt";
    let stops = alike("blame line 2", |m| blame_from(service, rt::BRANCH, b, 2, m));
    assert!(stops.is_ok(), "line 2's walk stops before: {stops:?}");
    let page = alike("revision page", |m| {
        revisions(service, rt::BRANCH, b, Some(1), m)
    });
    assert!(page.is_ok(), "the page ends before the damage: {page:?}");
    let reached = alike("blame line 1", |m| blame_from(service, rt::BRANCH, b, 1, m));
    assert!(reached.is_err(), "line 1's walk reaches it: {reached:?}");
    let listed = alike("revision list", |m| {
        revisions(service, rt::BRANCH, b, None, m)
    });
    assert!(listed.is_err(), "the list reaches it: {listed:?}");
    opened.stop();
}
