//! layerfs-project#448: a `commit.diff` page reads together what its rows
//! need. A first difference checked every recorded name with a lookup of its
//! own and read every row's pages and contents alone: 3,230 statements for
//! 300 changed files of 12,172 on PostgreSQL. The statements of a page now
//! follow the levels of the tree and the windows of a page, not the files.
//!
//! Nothing is checked less: a lost listing refuses a first difference, and a
//! lost listing or content refuses the pages that come to it or read ahead to
//! it, all with the failure the row's own page has. Nothing is read a second
//! time after a failure. On SQLite, and on PostgreSQL (NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`).
use crate::rt;

use layerfs_content::ObjectId;
use layerfs_persistence::StoreSelection;
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::{pack::layout, port::ObjectKey};
use layerfs_store_service::{
    filesystem::{cache::Cached, root},
    lookup as project,
};
use rt::{Backend, Opened, Store};

/// Folders `/cNNN/g`, each with [`FILES`] files; one of each changes on
/// Branch `work`, and another one of every third on Branch `moved`.
const FOLDERS: usize = 300;
const FILES: usize = 4;
/// Row 250 of the test's difference. Branch `work` changes it once more in a
/// Commit of its own, so its content is alone in its pack.
const ALONE: &str = "/c250/g/f1";
/// Statements (SQLite) and round trips (PostgreSQL) of a first page of 100
/// rows, and of a later one, whose plan is kept.
const FIRST: u64 = 110;
const LATER: u64 = 80;

fn write(path: String, text: String) -> SdkValue {
    SdkValue::map([
        ("op", SdkValue::text("write")),
        ("path", SdkValue::text(path)),
        ("bytes", SdkValue::Bytes(text.into_bytes())),
    ])
}

fn change(opened: &Opened, branch: &str, file: usize, step: usize) {
    opened
        .call("branch.fork", vec![("name", rt::t(branch))])
        .unwrap();
    let changes = (0..FOLDERS)
        .step_by(step)
        .map(|n| write(format!("/c{n:03}/g/f{file}"), format!("{branch} {n}\n")))
        .collect();
    opened
        .call(
            "file.apply",
            vec![
                ("branch", rt::t(branch)),
                ("changes", SdkValue::List(changes)),
            ],
        )
        .unwrap();
}

/// The paths of one page from `from` to `to` and whether a page follows.
fn page(
    opened: &Opened,
    (from, to): (&str, &str),
    limit: usize,
    after: Option<&str>,
) -> Result<(Vec<String>, bool), String> {
    let mut fields = vec![
        ("from", rt::t(from)),
        ("ref", rt::t(to)),
        ("limit", SdkValue::Int(limit as i64)),
    ];
    fields.extend(after.map(|path| ("after", rt::t(path))));
    let answer = opened.call("commit.diff", fields)?;
    let Some(SdkValue::List(items)) = answer.get("items") else {
        panic!("no items: {answer:?}");
    };
    let paths = (items.iter())
        .map(|item| item.get_text("path").unwrap().to_owned())
        .collect();
    let more = !matches!(answer.get("next"), None | Some(SdkValue::Null));
    Ok((paths, more))
}

/// Removes the location row of `id` from the closed Store.
fn lose(store: &Store, id: ObjectId) {
    let id = id.as_bytes().to_vec();
    let removed = if let StoreSelection::Sqlite(config) = store.selection() {
        let store = rusqlite::Connection::open(&config.path).unwrap();
        let delete = "DELETE FROM object_location WHERE object_id = ?1";
        store.execute(delete, rusqlite::params![id]).unwrap() as u64
    } else {
        let mut admin = postgres::Client::connect(&store.url, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("SET search_path TO {}", store.schema))
            .unwrap();
        let delete = "DELETE FROM object_location WHERE object_id = $1";
        admin.execute(delete, &[&id]).unwrap()
    };
    assert_eq!(removed, 1, "the lost object's location");
}

/// Changes the stored bytes of the whole file `id` in the closed Store, and
/// back when called again: every bit of its record's group. The pack's
/// digest is left as it was, or written anew.
fn corrupt(store: &Store, id: ObjectId, digest_too: bool) {
    let id = id.as_bytes().to_vec();
    let flip = |body: &mut Vec<u8>, group: usize| {
        let header = layout::parse_header(body).unwrap();
        assert_eq!(header.lane, layout::PackLane::WholeFile);
        let group = layout::group_view(body, header, group).unwrap();
        body[group.start..group.end]
            .iter_mut()
            .for_each(|b| *b ^= 0xff);
        ObjectKey::for_bytes(body).as_bytes().to_vec()
    };
    let at = "SELECT p.pack_id, p.body, l.group_number FROM pack p \
              JOIN object_location l USING (pack_id) WHERE l.object_id = ";
    if let StoreSelection::Sqlite(config) = store.selection() {
        let store = rusqlite::Connection::open(&config.path).unwrap();
        let (pack, mut body, group): (i64, Vec<u8>, i16) = store
            .query_row(&format!("{at}?1"), [id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        let digest = flip(&mut body, group as usize);
        let guard = "SELECT sql FROM sqlite_master WHERE name = 'pack_immutable_update'";
        let guard: String = store.query_row(guard, [], |row| row.get(0)).unwrap();
        let off = "DROP TRIGGER pack_immutable_update";
        store.execute_batch(off).unwrap();
        let set = "UPDATE pack SET body = ?2, digest = iif(?3, ?4, digest) WHERE pack_id = ?1";
        let changed = store.execute(set, rusqlite::params![pack, body, digest_too, digest]);
        assert_eq!(changed.unwrap(), 1);
        store.execute_batch(&guard).unwrap();
    } else {
        let mut admin = postgres::Client::connect(&store.url, postgres::NoTls).unwrap();
        let off = "SET session_replication_role = replica; SET search_path TO ";
        admin
            .batch_execute(&format!("{off}{}", store.schema))
            .unwrap();
        let row = admin.query_one(&format!("{at}$1"), &[&id]).unwrap();
        let (pack, mut body, group): (i64, Vec<u8>, i16) = (row.get(0), row.get(1), row.get(2));
        let digest = flip(&mut body, group as usize);
        let set = "UPDATE pack SET body = $2, \
                   digest = CASE WHEN $3 THEN $4 ELSE digest END WHERE pack_id = $1";
        let changed = admin.execute(set, &[&pack, &body, &digest_too, &digest]);
        assert_eq!(changed.unwrap(), 1);
    }
}

fn check(mut store: Store) {
    let source = store.dir.join("source");
    for n in 0..FOLDERS {
        let folder = source.join(format!("c{n:03}/g"));
        std::fs::create_dir_all(&folder).unwrap();
        for f in 0..FILES {
            std::fs::write(folder.join(format!("f{f}")), format!("{n} {f}\n")).unwrap();
        }
        // Listings of their own: a name no other folder has.
        std::fs::write(folder.join(format!("own{n}")), b"x").unwrap();
    }
    rt::freeze_times(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("changes");
    change(&opened, "work", 1, 1);
    let again = SdkValue::List(vec![write(ALONE.into(), "alone\n".into())]);
    let again = vec![("branch", rt::t("work")), ("changes", again)];
    opened.call("file.apply", again).unwrap();
    change(&opened, "moved", 2, 3);
    opened.stop();

    let sides = ("moved", "work");
    let mut every: Vec<String> = (0..FOLDERS)
        .flat_map(|n| {
            let moved = (n % 3 == 0).then(|| format!("/c{n:03}/g/f2"));
            std::iter::once(format!("/c{n:03}/g/f1")).chain(moved)
        })
        .collect();
    every.sort();
    let opened = store.open("counted");
    let counted = |what: &str, bound: u64, after: Option<&str>| {
        let before = opened.work();
        let answer = page(&opened, sides, 100, after).unwrap();
        let work = rt::total(&rt::since(&opened.work(), &before));
        println!(
            "DIFF_READS {} {what} {}",
            store.backend.name(),
            rt::work_json(&work)
        );
        let sent = match store.backend {
            Backend::Sqlite => work.statements,
            Backend::Postgresql => work.round_trips,
        };
        assert!(sent <= bound, "{what}: {sent} for a page of 100");
        answer.0
    };
    let first = counted("first", FIRST, None);
    assert_eq!(first, every[..100]);
    let second = counted("later", LATER, Some(&every[99]));
    assert_eq!(second, every[100..200]);
    // Pages that end inside, at and past a window of 64 rows.
    for limit in [63, 64, 65, 130] {
        let (mut listed, mut after): (Vec<String>, Option<String>) = (Vec::new(), None);
        loop {
            let (paths, more) = page(&opened, sides, limit, after.as_deref()).unwrap();
            listed.extend(paths);
            after = listed.last().cloned();
            if !more {
                break;
            }
        }
        assert_eq!(listed, every, "pages of {limit}");
    }

    // The pages of the difference from main, one row a folder.
    let sides = ("main", "work");
    let rows: Vec<String> = (0..FOLDERS).map(|n| format!("/c{n:03}/g/f1")).collect();
    assert_eq!(page(&opened, sides, 100, None).unwrap().0, rows[..100]);
    let (listing, content) = {
        let service = &opened.service.store;
        let stack = project::project(service, rt::PROJECT).unwrap();
        let (reader, snap) = root::open(service, &stack, "work").unwrap();
        let cached = Cached::new(&reader).unwrap();
        let of = |path: &str| {
            let entry = cached.entry(snap.root, path).unwrap().expect(path);
            entry.value.content_root
        };
        (of("/c150/g"), of(&rows[250]))
    };
    opened.stop();

    // Pages of `limit` rows after row `at`: which answer, which refuse, the
    // last of them the row's own page.
    let pages = |tag: &str, answered: &[(usize, usize)], refused: &[(usize, usize)]| {
        let opened = store.open(tag);
        for &(at, limit) in answered {
            let after = at.checked_sub(1).map(|at| rows[at].as_str());
            let (paths, _) = page(&opened, sides, limit, after)
                .unwrap_or_else(|error| panic!("{tag} {limit} after {after:?}: {error}"));
            assert_eq!(paths, rows[at..(at + limit).min(FOLDERS)], "{tag} {at}");
        }
        let mut failure = None;
        for &(at, limit) in refused.iter().rev() {
            let after = at.checked_sub(1).map(|at| rows[at].as_str());
            // A Store open refuses all once one demand failed: each alone.
            let opened = store.open(&format!("{tag}-{at}-{limit}"));
            let answer = page(&opened, sides, limit, after);
            let error = answer.expect_err(&format!("{tag} {limit} after {after:?}"));
            let failure = failure.get_or_insert_with(|| error.clone());
            assert_eq!(error, *failure, "{tag} {limit} after {after:?}");
            opened.stop();
        }
        opened.stop();
    };
    // A changed file's content whose bytes changed: the page that lists the
    // row refuses, the page that ends right before it too (it reads one row
    // more), and no other.
    assert_eq!(rows[250], ALONE);
    for digest_too in [false, true] {
        corrupt(&store, content, digest_too);
        pages(
            &format!("changed-{digest_too}"),
            &[(0, 100), (100, 100), (200, 40), (200, 49), (251, 49)],
            &[(200, 50), (200, 51), (200, 100), (250, 1)],
        );
        corrupt(&store, content, digest_too);
    }
    pages("restored", &[(200, 100)], &[]);
    // One that is gone.
    lose(&store, content);
    pages(
        "content",
        &[(0, 100), (100, 100), (200, 40), (200, 49), (251, 49)],
        &[(200, 50), (200, 51), (200, 100), (250, 1)],
    );
    // A folder's listing: a page reads it ahead with the names after its own,
    // and again where it resumes in that folder.
    lose(&store, listing);
    pages(
        "listing",
        &[(0, 100), (100, 49), (152, 50)],
        &[(100, 50), (100, 100), (151, 1), (150, 1)],
    );
    // A first difference checks every recorded name.
    let opened = store.open("first");
    let answer = page(&opened, ("work", "main"), 1, None);
    assert!(answer.is_err(), "a first difference: {answer:?}");
    opened.stop();
}

#[test]
fn sqlite_a_diff_page_reads_together_and_refuses_where_it_comes() {
    check(Store::sqlite("diff-reads-sqlite"));
}

#[test]
fn postgresql_a_diff_page_reads_together_and_refuses_where_it_comes() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("diff_reads") {
        check(store);
    }
}
