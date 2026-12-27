//! `file.list` of a directory none of whose direct children is hidden while
//! the project holds active markers elsewhere: its `pagePos` and `afterName`
//! pages answer exactly what they answer with no marker at all, and exactly
//! its numbered pages. The zero hidden count is what lets such a page skip its
//! per-entry filter, so each boundary of that count is pinned: a direct
//! child's marker at, above and below the snapshot, a hidden child recreated
//! and then deleted above the frontier, a marker below a listed child, a name
//! that prefixes its sibling, a stale marker on the listed folder itself, a
//! marker in a folder whose name the listed folder's name prefixes, another
//! project's markers, the refusals, and a damaged object.
use crate::{installed, support};

use layerfs_content::{
    filesystem::tree::inode::read::{lookup as inode_lookup, InodeReadWork},
    object::AuthenticatedObjects,
    ContentResult, ObjectId,
};
use layerfs_history::{BranchId, HistoryName, LayerStackId, NodeId};
use layerfs_project::store::{AddRequest, ProjectApi};
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::{
    families,
    filesystem::{cache::Cached, root},
    lookup,
};
use layerfs_telemetry::timer::Timing;
use std::{
    cell::RefCell,
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use support::{operation, paths, write, Fixture};

const PROJECT: &str = "installed";

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// Hides `path` in the fixture's project; the frontier its marker got.
fn hide(fixture: &Fixture, path: &str) -> i64 {
    let removed = fixture.call("project.hide_path", vec![("path", text(path))]);
    assert_eq!(
        removed.get_text("kind"),
        Some("Removed"),
        "{path}: {removed:?}"
    );
    removed.get_int("frontier_serial").unwrap()
}

/// The `history_serial` of the head node of the fixture project's `branch`.
fn serial(fixture: &Fixture, branch: &str) -> i64 {
    let store = &fixture.service.store;
    let stack = lookup::project(store, PROJECT).unwrap();
    let node = match branch {
        "main" => NodeId::Layer(stack.head_layer),
        _ => lookup::branch_node(&lookup::branch(store, &stack, branch).unwrap()),
    };
    let serial = store
        .published(|history| history.node_history_serial(node))
        .unwrap()
        .unwrap();
    i64::try_from(serial).unwrap()
}

/// One `file.list` call of the fixture's project.
fn list(fixture: &Fixture, fields: Vec<(&str, SdkValue)>) -> Result<SdkValue, SdkRefusal> {
    fixture.try_call("file.list", fields)
}

/// The three ways a listing is paged.
#[derive(Clone, Copy, Debug)]
enum Paging {
    /// `pagePos`, a number of entries skipped.
    Position,
    /// `afterName`, the last name of the page before.
    AfterName,
    /// The numbered `page` arm.
    Numbered,
}

/// Every page of the listing of `path` on `branch`, `size` entries a page,
/// each answer whole and in order.
fn walk(fixture: &Fixture, branch: &str, path: &str, size: i64, paging: Paging) -> Vec<SdkValue> {
    let (mut position, mut number) = (0, 1);
    let mut after: Option<String> = None;
    let mut pages = Vec::new();
    loop {
        assert!(pages.len() < 64, "the listing of {path} does not end");
        let mut fields = vec![
            ("branch", text(branch)),
            ("path", text(path)),
            ("pageSize", SdkValue::Int(size)),
        ];
        match paging {
            Paging::Position if position > 0 => fields.push(("pagePos", SdkValue::Int(position))),
            Paging::AfterName => {
                if let Some(after) = &after {
                    fields.push(("afterName", text(after)));
                }
            }
            Paging::Numbered => fields.push(("page", SdkValue::Int(number))),
            Paging::Position => {}
        }
        let keyed = after.is_some();
        let page = fixture.call("file.list", fields);
        let more = page.get_bool("hasMore");
        pages.push(page.clone());
        if !more {
            return pages;
        }
        match paging {
            Paging::Position => position = page.get_int("nextPagePos").unwrap(),
            // A page asked by name names the next; it gives no position.
            Paging::AfterName => {
                if keyed {
                    assert_eq!(page.get("nextPagePos"), Some(&SdkValue::Null), "{page:?}");
                }
                after = Some(page.get_text("nextAfterName").unwrap().to_owned());
            }
            Paging::Numbered => number += 1,
        }
    }
}

/// The paths of every page's items, in order.
fn listed(pages: &[SdkValue]) -> Vec<&str> {
    pages.iter().flat_map(paths).collect()
}

/// Each page's `removed_count`.
fn removed(pages: &[SdkValue]) -> Vec<i64> {
    pages
        .iter()
        .map(|page| page.get_int("removed_count").unwrap())
        .collect()
}

/// `/target` holds `CHILDREN` files and a folder with one file; `/other`
/// holds ten files.
const CHILDREN: usize = 100;
/// Active markers, none on a direct child of `/target`.
const UNRELATED: usize = 1_000;

fn planted(source: &Path) -> usize {
    fs::create_dir_all(source.join("target/sub")).unwrap();
    for index in 0..CHILDREN {
        fs::write(source.join("target").join(format!("f{index:03}")), "").unwrap();
    }
    fs::write(source.join("target/sub/deep.txt"), "").unwrap();
    fs::create_dir_all(source.join("other")).unwrap();
    for index in 0..10 {
        fs::write(source.join("other").join(format!("o{index:02}")), "").unwrap();
    }
    CHILDREN + 14
}

#[test]
fn unrelated_markers_leave_every_page_as_it_was_without_them() {
    let fixture = Fixture::new("list-zero-hidden", planted);
    fixture.fork("work");
    let arms = [Paging::Position, Paging::AfterName, Paging::Numbered];
    let plain: Vec<_> = arms
        .iter()
        .map(|paging| walk(&fixture, "work", "/target", 7, *paging))
        .collect();
    let expected: Vec<String> = (0..CHILDREN)
        .map(|index| format!("/target/f{index:03}"))
        .chain(["/target/sub".to_owned()])
        .collect();
    for pages in &plain {
        assert_eq!(pages.len(), 15, "{pages:?}");
        assert_eq!(listed(pages), expected, "{pages:?}");
        assert_eq!(removed(pages), vec![0; 15]);
    }

    // Active at the head: in another folder, below a listed child, or on a
    // path no Branch holds.
    let head = serial(&fixture, "work");
    for index in 0..UNRELATED {
        let path = match index % 3 {
            0 => format!("/other/hidden-{index:04}"),
            1 => format!("/target/sub/hidden-{index:04}"),
            _ => format!("/never/here-{index:04}"),
        };
        assert!(
            hide(&fixture, &path) >= head,
            "{path} is active at the head"
        );
    }

    for (paging, plain) in arms.into_iter().zip(&plain) {
        let marked = walk(&fixture, "work", "/target", 7, paging);
        assert_eq!(
            &marked, plain,
            "{paging:?}: the pages with the markers and without them"
        );
        assert_eq!(removed(&marked), vec![0; 15]);
    }
    // Both positional kinds and the numbered arm list the same entries.
    assert_eq!(listed(&plain[0]), listed(&plain[2]));
    assert_eq!(listed(&plain[1]), listed(&plain[2]));
    fixture.cleanup();
}

/// One marker on a direct child hides it at the node its frontier names and
/// at every older node, where each listing counts it. A node made after the
/// marker records the path absent, and the entry re-created above the
/// frontier is listed: the marker is below that node and hides nothing there.
#[test]
fn a_direct_child_marker_hides_at_and_above_its_frontier_and_not_below() {
    let fixture = Fixture::new("list-frontier", |source| {
        fs::create_dir_all(source.join("target")).unwrap();
        for name in ["a", "ab", "b"] {
            fs::write(source.join("target").join(name), "").unwrap();
        }
        4
    });
    fixture.fork("work");
    let first = fixture
        .apply("work", vec![write("/target/c", "c\n")])
        .get_text("head")
        .unwrap()
        .to_owned();
    let frontier = hide(&fixture, "/target/ab");
    let target = |extra: Vec<(&str, SdkValue)>| {
        let mut fields = vec![("branch", text("work")), ("path", text("/target"))];
        fields.extend(extra);
        list(&fixture, fields).unwrap()
    };

    // Equal: the head is the node the frontier names. The sibling the hidden
    // name prefixes is listed.
    assert_eq!(frontier, serial(&fixture, "work"));
    let equal = target(Vec::new());
    assert_eq!(paths(&equal), ["/target/a", "/target/b", "/target/c"]);
    assert_eq!(equal.get_int("removed_count"), Some(1));

    // Above: main's node is older than the frontier and holds the path.
    assert!(serial(&fixture, "main") < frontier);
    let main = fixture.call(
        "file.list",
        vec![("branch", text("main")), ("path", text("/target"))],
    );
    assert_eq!(paths(&main), ["/target/a", "/target/b"]);
    assert_eq!(main.get_int("removed_count"), Some(1));

    // Below: the Workspace a Commit runs in already lacks the hidden path, so
    // a node made after the marker records its absence; nothing is left to
    // count.
    fixture.apply("work", vec![write("/target/d", "d\n")]);
    assert!(serial(&fixture, "work") > frontier);
    let later = target(Vec::new());
    assert_eq!(
        paths(&later),
        ["/target/a", "/target/b", "/target/c", "/target/d"]
    );
    assert_eq!(later.get_int("removed_count"), Some(0));

    // Re-created above the frontier: an entry the stale marker cannot hide.
    fixture.apply("work", vec![write("/target/ab", "again\n")]);
    assert!(serial(&fixture, "work") > frontier);
    let stale = target(Vec::new());
    assert_eq!(
        paths(&stale),
        [
            "/target/a",
            "/target/ab",
            "/target/b",
            "/target/c",
            "/target/d"
        ]
    );
    assert_eq!(stale.get_int("removed_count"), Some(0));

    // The node the frontier names, read again by its Commit.
    let old = target(vec![("commit", text(&first))]);
    assert_eq!(paths(&old), ["/target/a", "/target/b", "/target/c"]);
    assert_eq!(old.get_int("removed_count"), Some(1));
    fixture.cleanup();
}

/// A hidden child written again above the frontier is listed, and deleted
/// above it is gone, from those nodes on, each counted zero; the nodes at and
/// below the frontier keep hiding it.
#[test]
fn a_hidden_child_recreated_and_deleted_above_the_frontier_is_listed_from_there_on() {
    let fixture = Fixture::new("list-recreated", |source| {
        fs::create_dir_all(source.join("target")).unwrap();
        for name in ["gone", "kept"] {
            fs::write(source.join("target").join(name), name.as_bytes()).unwrap();
        }
        3
    });
    fixture.fork("work");
    let frontier = hide(&fixture, "/target/gone");
    let target = |extra: Vec<(&str, SdkValue)>| {
        let mut fields = vec![("branch", text("work")), ("path", text("/target"))];
        fields.extend(extra);
        list(&fixture, fields).unwrap()
    };
    let head = |answer: SdkValue| answer.get_text("head").unwrap().to_owned();

    assert_eq!(frontier, serial(&fixture, "work"));
    let hidden = target(Vec::new());
    assert_eq!(paths(&hidden), ["/target/kept"]);
    assert_eq!(hidden.get_int("removed_count"), Some(1));

    // Recreated above the frontier: an ordinary visible entry.
    let recreated = head(fixture.apply("work", vec![write("/target/gone", "again\n")]));
    assert!(serial(&fixture, "work") > frontier);
    let again = target(Vec::new());
    assert_eq!(paths(&again), ["/target/gone", "/target/kept"]);
    assert_eq!(again.get_int("removed_count"), Some(0));

    // Deleted above the frontier: gone from the listing and no longer counted.
    let deleted = head(fixture.apply("work", vec![operation("rm", "/target/gone")]));
    assert!(serial(&fixture, "work") > frontier);
    let absent = target(Vec::new());
    assert_eq!(paths(&absent), ["/target/kept"]);
    assert_eq!(absent.get_int("removed_count"), Some(0));

    // Each node read again by its Commit, and the node the frontier names.
    let at_recreation = target(vec![("commit", text(&recreated))]);
    assert_eq!(paths(&at_recreation), ["/target/gone", "/target/kept"]);
    assert_eq!(at_recreation.get_int("removed_count"), Some(0));
    let at_deletion = target(vec![("commit", text(&deleted))]);
    assert_eq!(paths(&at_deletion), ["/target/kept"]);
    assert_eq!(at_deletion.get_int("removed_count"), Some(0));
    let main = fixture.call(
        "file.list",
        vec![("branch", text("main")), ("path", text("/target"))],
    );
    assert_eq!(paths(&main), ["/target/kept"]);
    assert_eq!(main.get_int("removed_count"), Some(1));
    fixture.cleanup();
}

/// A marker below a listed child hides nothing in the child's parent's
/// listing, whose count stays zero on every page, and counts once in the
/// listing of the folder that holds the hidden entry.
#[test]
fn a_marker_below_a_listed_child_counts_in_that_childs_listing_alone() {
    let fixture = Fixture::new("list-nested", |source| {
        fs::create_dir_all(source.join("target/sub")).unwrap();
        for name in ["a", "ab"] {
            fs::write(source.join("target").join(name), "").unwrap();
        }
        for name in ["secret.txt", "shown.txt"] {
            fs::write(source.join("target/sub").join(name), "").unwrap();
        }
        6
    });
    fixture.fork("work");
    hide(&fixture, "/target/sub/secret.txt");
    let inside = fixture.call(
        "file.list",
        vec![("branch", text("work")), ("path", text("/target/sub"))],
    );
    assert_eq!(paths(&inside), ["/target/sub/shown.txt"]);
    assert_eq!(inside.get_int("removed_count"), Some(1));
    for paging in [Paging::Position, Paging::AfterName] {
        let pages = walk(&fixture, "work", "/target", 1, paging);
        assert_eq!(listed(&pages), ["/target/a", "/target/ab", "/target/sub"]);
        assert_eq!(removed(&pages), [0, 0, 0]);
    }

    // A name that prefixes its sibling hides that sibling not.
    hide(&fixture, "/target/a");
    for paging in [Paging::Position, Paging::AfterName] {
        let pages = walk(&fixture, "work", "/target", 1, paging);
        assert_eq!(listed(&pages), ["/target/ab", "/target/sub"]);
        assert_eq!(removed(&pages), [1, 1]);
    }
    fixture.cleanup();
}

/// The markers of another project of the same Store, on this project's own
/// folder and names, hide nothing here and count zero; there they hide.
#[test]
fn another_projects_markers_hide_nothing_in_this_one() {
    let fixture = Fixture::new("list-two-projects", |source| {
        fs::create_dir_all(source.join("target")).unwrap();
        for name in ["a", "b"] {
            fs::write(source.join("target").join(name), "").unwrap();
        }
        3
    });
    fixture.fork("work");
    let source = fixture.host.directory.join("neighbor");
    fs::create_dir_all(source.join("target")).unwrap();
    for name in ["a", "b"] {
        fs::write(source.join("target").join(name), "").unwrap();
    }
    let added = Timing::disabled("list-two-projects.add", |timer| {
        ProjectApi::new().add_project(
            AddRequest {
                source,
                store: fixture.host.config.clone().into(),
                binding: installed::BINDING.to_vec(),
                cursor_key: installed::CURSOR,
                stack: LayerStackId::from_authority([0x41; 16]),
                stack_name: HistoryName::new("neighbor").unwrap(),
                branch: BranchId::from_authority([0x42; 16]),
                branch_name: HistoryName::new("main").unwrap(),
                scope_seed: [0x43; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            timer,
            Arc::new(Default::default()),
        )
    })
    .0
    .unwrap();
    assert_eq!(added.initialized.entries, 4, "the neighbor's entries");
    let neighbor = |method: &str, fields: Vec<(&str, SdkValue)>| {
        let mut fields = fields;
        fields.push(("project", text("neighbor")));
        families::call(
            &fixture.service,
            &SdkCall {
                method: method.into(),
                args: SdkValue::Map(
                    fields
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value))
                        .collect(),
                ),
            },
        )
    };
    for index in 0..200 {
        let path = format!("/target/b-{index:03}");
        let marked = neighbor("project.hide_path", vec![("path", text(&path))]).unwrap();
        assert_eq!(marked.get_text("kind"), Some("Removed"), "{path}");
    }
    let marked = neighbor("project.hide_path", vec![("path", text("/target/a"))]).unwrap();
    assert_eq!(marked.get_text("kind"), Some("Removed"));

    for paging in [Paging::Position, Paging::AfterName] {
        let pages = walk(&fixture, "work", "/target", 1, paging);
        assert_eq!(listed(&pages), ["/target/a", "/target/b"]);
        assert_eq!(removed(&pages), [0, 0]);
    }
    let there = neighbor(
        "file.list",
        vec![("branch", text("main")), ("path", text("/target"))],
    )
    .unwrap();
    assert_eq!(paths(&there), ["/target/b"]);
    assert_eq!(there.get_int("removed_count"), Some(1));
    fixture.cleanup();
}

/// A hidden directory refuses `Removed` with the frontier of its own marker
/// or of its hidden ancestor; an absent path, a file and a bad cursor refuse
/// as they do with no marker.
#[test]
fn a_hidden_directory_refuses_removed_and_a_bad_cursor_refuses_invalid_input() {
    let fixture = Fixture::new("list-refusals", |source| {
        fs::create_dir_all(source.join("outer/inner")).unwrap();
        fs::write(source.join("outer/inner/a"), "").unwrap();
        fs::create_dir_all(source.join("target/sub")).unwrap();
        fs::write(source.join("target/a"), "").unwrap();
        fs::write(source.join("target/sub/b"), "").unwrap();
        7
    });
    fixture.fork("work");
    let own = hide(&fixture, "/target/sub");
    let ancestor = hide(&fixture, "/outer");
    for (path, frontier) in [("/target/sub", own), ("/outer/inner", ancestor)] {
        let refusal = list(
            &fixture,
            vec![("branch", text("work")), ("path", text(path))],
        )
        .expect_err(path);
        assert_eq!(refusal.code, "Removed", "{path}: {refusal:?}");
        let Some(SdkValue::List(hidden)) = refusal.detail.get("paths") else {
            panic!("no paths detail: {:?}", refusal.detail);
        };
        assert_eq!(hidden.len(), 1, "{refusal:?}");
        assert_eq!(hidden[0].get_text("path"), Some(path));
        assert_eq!(hidden[0].get_int("frontier_serial"), Some(frontier));
    }

    // Each hidden folder is one hidden entry of its parent's listing.
    for (path, expected) in [("/", vec!["/target"]), ("/target", vec!["/target/a"])] {
        let answer = list(
            &fixture,
            vec![("branch", text("work")), ("path", text(path))],
        )
        .unwrap();
        assert_eq!(paths(&answer), expected, "{path}: {answer:?}");
        assert_eq!(
            answer.get_int("removed_count"),
            Some(1),
            "{path}: {answer:?}"
        );
    }

    for (path, code) in [
        ("/absent", "NoSuchPath"),
        ("/target/a/b", "NoSuchPath"),
        ("/target/a", "NotDirectory"),
    ] {
        let refusal = list(
            &fixture,
            vec![("branch", text("work")), ("path", text(path))],
        )
        .expect_err(path);
        assert_eq!(refusal.code, code, "{path}: {refusal:?}");
    }

    let message = |extra: Vec<(&str, SdkValue)>| {
        let mut fields = vec![
            ("branch", text("work")),
            ("path", text("/target")),
            ("pageSize", SdkValue::Int(1)),
        ];
        fields.extend(extra);
        list(&fixture, fields).expect_err("a bad afterName").message
    };
    for (extra, expected) in [
        (
            vec![("afterName", text("a")), ("pagePos", SdkValue::Int(0))],
            "afterName cannot be combined with page or pagePos",
        ),
        (
            vec![("afterName", text("a")), ("page", SdkValue::Int(1))],
            "afterName cannot be combined with page or pagePos",
        ),
        (vec![("afterName", text(""))], "invalid afterName"),
        (vec![("afterName", text("a/b"))], "invalid afterName"),
        (vec![("afterName", text(".."))], "invalid afterName"),
        (
            vec![("afterName", SdkValue::Int(1))],
            "afterName must be a nonempty entry name",
        ),
    ] {
        assert_eq!(message(extra.clone()), expected, "{extra:?}");
        // Refused before the path is read.
        let mut absent = vec![("path", text("/absent"))];
        absent.extend(extra);
        assert_eq!(message(absent), expected);
    }
    fixture.cleanup();
}

/// A marker on the listed folder itself, stale once the folder is made again
/// above its frontier, hides nothing in it or below it: the count is zero, so
/// the `pagePos` and `afterName` pages skip their filter, and they list
/// exactly the new entries, as the numbered arm does. `main`, older than the
/// frontier, still holds the folder hidden.
#[test]
fn a_stale_marker_on_the_listed_folder_itself_hides_nothing_in_it() {
    let fixture = Fixture::new("list-stale-folder", |source| {
        fs::create_dir_all(source.join("target")).unwrap();
        for name in ["old-a", "old-b"] {
            fs::write(source.join("target").join(name), "").unwrap();
        }
        3
    });
    fixture.fork("work");
    let frontier = hide(&fixture, "/target");
    assert_eq!(frontier, serial(&fixture, "work"));
    let mut changes = vec![operation("mkdir", "/target/sub")];
    changes.extend((0..6).map(|index| write(&format!("/target/n{index}"), "n\n")));
    changes.push(write("/target/sub/deep", "d\n"));
    fixture.apply("work", changes);
    assert!(serial(&fixture, "work") > frontier);

    let expected: Vec<String> = (0..6)
        .map(|index| format!("/target/n{index}"))
        .chain(["/target/sub".to_owned()])
        .collect();
    for paging in [Paging::Position, Paging::AfterName, Paging::Numbered] {
        let pages = walk(&fixture, "work", "/target", 2, paging);
        assert_eq!(listed(&pages), expected, "{paging:?}: {pages:?}");
        assert_eq!(removed(&pages), vec![0; 4], "{paging:?}");
    }
    // Below the folder the stale marker governs as an ancestor: nothing hidden.
    for paging in [Paging::Position, Paging::AfterName] {
        let pages = walk(&fixture, "work", "/target/sub", 1, paging);
        assert_eq!(listed(&pages), ["/target/sub/deep"], "{paging:?}");
        assert_eq!(removed(&pages), [0], "{paging:?}");
    }

    let refusal = list(
        &fixture,
        vec![("branch", text("main")), ("path", text("/target"))],
    )
    .expect_err("main holds the hidden folder");
    assert_eq!(refusal.code, "Removed", "{refusal:?}");
    fixture.cleanup();
}

/// A marker in a sibling folder whose name the listed folder's name
/// prefixes, `/target2/f001` or `/target-x/f001` beside `/target/f001`, is no
/// direct child of `/target`: it counts zero there, so the `pagePos` and
/// `afterName` pages skip their filter and list every entry, as the numbered
/// arm does; in its own folder it hides and counts.
#[test]
fn a_marker_in_a_folder_the_listed_name_prefixes_counts_zero() {
    let fixture = Fixture::new("list-prefix-folder", |source| {
        for folder in ["target", "target2", "target-x"] {
            fs::create_dir_all(source.join(folder)).unwrap();
            for name in ["f000", "f001", "f002"] {
                fs::write(source.join(folder).join(name), "").unwrap();
            }
        }
        12
    });
    fixture.fork("work");
    let head = serial(&fixture, "work");
    for path in ["/target2/f001", "/target-x/f001"] {
        assert!(hide(&fixture, path) >= head, "{path} is active at the head");
    }

    let expected = ["/target/f000", "/target/f001", "/target/f002"];
    for paging in [Paging::Position, Paging::AfterName, Paging::Numbered] {
        let pages = walk(&fixture, "work", "/target", 2, paging);
        assert_eq!(listed(&pages), expected, "{paging:?}: {pages:?}");
        assert_eq!(removed(&pages), [0, 0], "{paging:?}");
    }
    for folder in ["/target2", "/target-x"] {
        let there = fixture.call(
            "file.list",
            vec![("branch", text("work")), ("path", text(folder))],
        );
        assert_eq!(
            paths(&there),
            [format!("{folder}/f000"), format!("{folder}/f002")],
            "{folder}: {there:?}"
        );
        assert_eq!(there.get_int("removed_count"), Some(1), "{folder}");
    }
    fixture.cleanup();
}

/// Records every object a read asks for, and reads it through `inner`.
struct Asked<'a> {
    inner: &'a dyn AuthenticatedObjects,
    ids: RefCell<Vec<ObjectId>>,
}

impl AuthenticatedObjects for Asked<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.ids.borrow_mut().extend_from_slice(ids);
        self.inner.read_canonical_batch(ids)
    }
}

/// The inode tree leaf that holds the row of `serial`: the last page its
/// lookup reads.
fn leaf(cached: &Cached, snap: &root::Snap, serial: u64) -> ObjectId {
    let asked = Asked {
        inner: cached,
        ids: RefCell::new(Vec::new()),
    };
    let row = inode_lookup(
        &asked,
        snap.tree.table,
        serial,
        &mut InodeReadWork::default(),
    )
    .unwrap();
    assert!(row.is_some(), "the row of serial {serial}");
    let pages = asked.ids.into_inner();
    assert!(pages.len() >= 2, "a leaf below the root page: {pages:?}");
    *pages.last().unwrap()
}

/// Opens the closed fixture again; the overlay template its stopped owner
/// left behind is removed first.
fn reopen(host: installed::Fixture) -> Fixture {
    fs::remove_file(host.directory.join("overlay.sqlite")).unwrap();
    Fixture::open(host)
}

/// Removes the location row of `id` from the closed Store, as a damaged
/// object: a read that reaches it fails.
fn damage(store: &installed::Fixture, id: ObjectId) {
    let removed = rusqlite::Connection::open(&store.config.path)
        .unwrap()
        .execute(
            "DELETE FROM object_location WHERE object_id = ?1",
            rusqlite::params![id.as_bytes().to_vec()],
        )
        .unwrap();
    assert_eq!(removed, 1, "the damaged object's location");
}

/// A damaged hidden folder distinguishes a skipped count from a count that
/// ran and discarded its answer. The visible page ends before that folder.
#[test]
fn glob_reads_a_hidden_folder_only_when_the_count_needs_it() {
    let fixture = Fixture::new("glob-hidden-reads", |source| {
        fs::create_dir(source.join("src")).unwrap();
        fs::create_dir(source.join("src2")).unwrap();
        for file in ["src/a.rs", "src/b.rs", "src2/hidden.rs"] {
            fs::write(source.join(file), "").unwrap();
        }
        5
    });
    fixture.fork("work");
    hide(&fixture, "/src2");
    let folder = {
        let store = &fixture.service.store;
        let stack = lookup::project(store, PROJECT).unwrap();
        let (reader, snap) = root::open(store, &stack, "work").unwrap();
        let cached = Cached::new(&reader).unwrap();
        cached
            .entry(snap.root, "/src2")
            .unwrap()
            .unwrap()
            .value
            .content_root
    };
    let host = fixture.close();
    damage(&host, folder);
    let fixture = reopen(host);
    let glob = |pattern: &str, omit: bool| {
        let mut fields = vec![
            ("branch", text("work")),
            ("pattern", text(pattern)),
            ("pageSize", SdkValue::Int(1)),
        ];
        if omit {
            fields.push(("omitHiddenCount", SdkValue::Bool(true)));
        }
        fixture.try_call("file.glob", fields)
    };
    let short = glob("*.rs", true).unwrap();
    assert!(short.get("removed_count").is_none());
    assert_eq!(short.get_text("nextAfterPath"), Some("/src/a.rs"));
    let scoped = glob("src/*.rs", false).unwrap();
    assert_eq!(scoped.get_int("removed_count"), Some(0));
    assert_eq!(scoped.get("items"), short.get("items"));
    assert_eq!(glob("*.rs", false).unwrap_err().code, "Failed");
    fixture.cleanup();
}

/// A listing whose count is zero still refuses the object it cannot read: a
/// damaged folder page where the page lists, a damaged inode leaf where it
/// takes its entries' kinds; an intact folder beside them still answers.
#[test]
fn a_damaged_folder_page_or_inode_leaf_refuses_the_listing() {
    const WIDE: usize = 250;
    let fixture = Fixture::new("list-damaged", |source| {
        fs::create_dir_all(source.join("target")).unwrap();
        for index in 0..WIDE {
            fs::write(source.join("target").join(format!("f{index:04}")), "").unwrap();
        }
        fs::create_dir_all(source.join("spare")).unwrap();
        fs::write(source.join("spare/s"), "").unwrap();
        WIDE + 3
    });
    fixture.fork("work");
    for index in 0..50 {
        hide(&fixture, &format!("/never/here-{index:03}"));
    }
    // Read before any damage: `/spare`'s folder page, and an inode leaf that
    // holds rows of `/target`'s files alone, which resolving `/target` never
    // reads.
    let (folder, files) = {
        let service = &fixture.service.store;
        let stack = lookup::project(service, PROJECT).unwrap();
        let (reader, snap) = root::open(service, &stack, "work").unwrap();
        let cached = Cached::new(&reader).unwrap();
        let entry = |path: &str| {
            cached
                .entry(snap.root, path)
                .unwrap()
                .unwrap_or_else(|| panic!("{path}"))
        };
        let folder = entry("/spare").value.content_root;
        let resolving = [
            leaf(&cached, &snap, snap.tree.root_serial()),
            leaf(&cached, &snap, entry("/target").serial),
        ];
        let files = (0..WIDE)
            .map(|index| {
                leaf(
                    &cached,
                    &snap,
                    entry(&format!("/target/f{index:04}")).serial,
                )
            })
            .find(|page| !resolving.contains(page))
            .expect("a leaf that holds rows of /target's files alone");
        (folder, files)
    };
    // The whole listing of `path` on `work` asked as one page.
    fn whole(fixture: &Fixture, path: &str) -> Result<SdkValue, SdkRefusal> {
        list(
            fixture,
            vec![
                ("branch", text("work")),
                ("path", text(path)),
                ("pageSize", SdkValue::Int(1000)),
            ],
        )
    }
    let intact = whole(&fixture, "/target").unwrap();
    assert_eq!(paths(&intact).len(), WIDE);
    assert_eq!(intact.get_int("removed_count"), Some(0));

    let host = fixture.close();
    damage(&host, files);
    let fixture = reopen(host);
    let refusal = whole(&fixture, "/target").expect_err("the listing reaches the damaged leaf");
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
    let spare = whole(&fixture, "/spare").expect("/spare's own pages are intact");
    assert_eq!(paths(&spare), ["/spare/s"]);
    assert_eq!(spare.get_int("removed_count"), Some(0));

    let host = fixture.close();
    damage(&host, folder);
    let fixture = reopen(host);
    let refusal = whole(&fixture, "/spare").expect_err("the listing starts at the damaged page");
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
    fixture.cleanup();
}

#[test]
fn glob_refuses_a_damaged_literal_prefix_even_without_the_hidden_count() {
    let fixture = Fixture::new("glob-prefix-read", |source| {
        fs::create_dir_all(source.join("src/sub")).unwrap();
        for file in ["src/sub/a.rs", "src/sub/b.rs"] {
            fs::write(source.join(file), "").unwrap();
        }
        4
    });
    fixture.fork("work");
    hide(&fixture, "/src/sub/b.rs");
    let glob = |f: &Fixture, pattern: &str, omit: bool, resume: bool| {
        let mut args = vec![
            ("branch", text("work")),
            ("pattern", text(pattern)),
            ("omitHiddenCount", SdkValue::Bool(omit)),
        ];
        if resume {
            args.push(("afterPath", text("/src/sub/a.rs")));
        }
        f.try_call("file.glob", args)
    };
    let pattern = "src/sub/*.rs";
    for omit in [false, true] {
        let answer = glob(&fixture, pattern, omit, false).unwrap();
        assert_eq!(paths(&answer), ["/src/sub/a.rs"]);
        let absent = glob(&fixture, "missing/sub/*.rs", omit, false).unwrap();
        assert!(paths(&absent).is_empty());
        for after in ["/elsewhere/a.rs", "/src/sub/..", "/src/subdir/a.rs"] {
            let invalid = fixture.try_call(
                "file.glob",
                vec![
                    ("branch", text("work")),
                    ("pattern", text(pattern)),
                    ("omitHiddenCount", SdkValue::Bool(omit)),
                    ("exclude", text("src")),
                    ("afterPath", text(after)),
                ],
            );
            assert_eq!(invalid.unwrap_err().code, "InvalidInput");
        }
    }
    let folder = {
        let store = &fixture.service.store;
        let stack = lookup::project(store, PROJECT).unwrap();
        let (reader, snap) = root::open(store, &stack, "work").unwrap();
        let cached = Cached::new(&reader).unwrap();
        cached
            .entry(snap.root, "/src")
            .unwrap()
            .unwrap()
            .value
            .content_root
    };
    let host = fixture.close();
    damage(&host, folder);
    let fixture = reopen(host);
    for omit in [false, true] {
        // A fixed prefix inside an excluded subtree needs no read.
        for excluded in ["src", "src/sub"] {
            let skipped = fixture.call(
                "file.glob",
                vec![
                    ("branch", text("work")),
                    ("pattern", text(pattern)),
                    ("omitHiddenCount", SdkValue::Bool(omit)),
                    ("exclude", text(excluded)),
                ],
            );
            assert!(paths(&skipped).is_empty());
            assert_eq!(skipped.get_int("removed_count"), (!omit).then_some(0));
        }
        for resume in [false, true] {
            let error = glob(&fixture, pattern, omit, resume).unwrap_err();
            assert_eq!(error.code, "Failed", "{error:?}");
        }
    }
    fixture.cleanup();
}

#[test]
fn glob_requires_a_boolean_to_skip_the_hidden_count() {
    let fixture = Fixture::new("glob-omit-type", |source| {
        fs::write(source.join("a.rs"), "").unwrap();
        1
    });
    fixture.fork("work");
    for bad in [SdkValue::Int(1), text("true"), SdkValue::Null] {
        let error = fixture
            .try_call(
                "file.glob",
                vec![
                    ("branch", text("work")),
                    ("pattern", text("*.rs")),
                    ("omitHiddenCount", bad),
                ],
            )
            .unwrap_err();
        assert_eq!(error.code, "InvalidInput", "{error:?}");
    }
    fixture.cleanup();
}
