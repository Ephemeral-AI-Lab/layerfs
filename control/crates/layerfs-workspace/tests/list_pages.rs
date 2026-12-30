//! workspace.list's public cursor and its worker-side ordered record window.
// Exercises the Unix worker listing and its host record permissions.
#![cfg(unix)]
use layerfs_home::disk::{paths, write_entity};
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::list::{in_worker, list, ListRequest};
use std::path::{Path, PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("layerfs-list-{case}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        layerfs_home::disk::open(&dir).unwrap();
        Self(dir)
    }

    fn sandbox(&self, name: &str, machine: &str) {
        write_entity(
            &paths::sandbox_record(&self.0, name),
            &SdkValue::map([
                ("name", SdkValue::text(name)),
                ("machine", SdkValue::text(machine)),
                ("id", SdkValue::text("runtime")),
            ]),
        )
        .unwrap();
    }

    fn record(&self, sandbox: &str, id: usize, name: Option<&str>, path: &str) -> PathBuf {
        let file = paths::workspace_dir(&self.0, sandbox).join(format!("{id:064x}.json"));
        layerfs_sandbox::record::WorkspaceRecord::mounted(
            format!("{id:064x}"),
            name,
            ("project", "store"),
            ("dev", path),
            id as i64,
        )
        .write(&file)
        .unwrap();
        file
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn worker(root: &Path, names: &[&str], after: Option<(&str, &str)>, limit: i64) -> SdkValue {
    let mut args = vec![
        (
            "sandboxes".to_owned(),
            SdkValue::List(names.iter().map(|s| SdkValue::text(*s)).collect()),
        ),
        ("limit".to_owned(), SdkValue::Int(limit)),
    ];
    if let Some((s, n)) = after {
        args.extend([
            ("after_sandbox".to_owned(), SdkValue::text(s)),
            ("after_name".to_owned(), SdkValue::text(n)),
        ]);
    }
    in_worker(root, &SdkValue::Map(args)).unwrap()
}

fn rows<'a>(reply: &'a SdkValue, field: &str, item: &str) -> Vec<&'a str> {
    let Some(SdkValue::List(rows)) = reply.get(field) else {
        panic!("missing {field}: {reply:?}");
    };
    rows.iter().map(|row| row.get_text(item).unwrap()).collect()
}

#[test]
fn worker_seeks_in_effective_name_order_and_observes_atomic_old_writer_changes() {
    let fx = Fixture::new("ordered");
    for i in (0..128).rev() {
        fx.record("s", 127 - i, Some(&format!("ws{i:03}")), "/w");
    }
    let first = worker(&fx.0, &["s"], None, 1);
    assert_eq!(rows(&first, "items", "workspace"), ["s:ws000"]);
    assert_eq!(first.get("more"), Some(&SdkValue::Bool(true)));
    assert!(paths::sandbox_dir(&fx.0, "s")
        .join("workspace-list.index")
        .is_file());
    for i in 1..128 {
        let answer = worker(&fx.0, &["s"], Some(("s", &format!("ws{:03}", i - 1))), 1);
        assert_eq!(rows(&answer, "items", "workspace"), [format!("s:ws{i:03}")]);
        assert_eq!(answer.get("more"), Some(&SdkValue::Bool(i < 127)));
    }
    // Replace an existing ID's JSON atomically as an older writer would:
    // ordered by its path, shown by its id, the handle its unmount takes.
    let file = fx.record("s", 1, None, "/old/name");
    assert_eq!(
        rows(&worker(&fx.0, &["s"], None, 1), "items", "workspace"),
        [format!("s:{:064x}", 1)]
    );
    std::fs::remove_file(file).unwrap();
    assert_eq!(
        rows(&worker(&fx.0, &["s"], None, 1), "items", "workspace"),
        ["s:ws000"]
    );
}

#[test]
fn worker_bounds_bytes_and_stops_before_a_later_sandbox() {
    let fx = Fixture::new("bytes");
    fx.record("a", 1, Some("large"), &"p".repeat(65537));
    fx.record("b", 2, Some("next"), "/b");
    // The first non-returned row in B proves continuation. C is unreachable
    // from this page and a damaged record there must not break it.
    let file = fx.record("c", 3, Some("last"), "/c");
    std::fs::write(file, b"bad").unwrap();
    let first = worker(&fx.0, &["a", "b", "c"], None, 10);
    assert_eq!(rows(&first, "items", "workspace"), ["a:large"]);
    assert_eq!(first.get("more"), Some(&SdkValue::Bool(true)));
    assert_eq!(
        rows(
            &worker(&fx.0, &["a", "b"], Some(("a", "large")), 10),
            "items",
            "workspace"
        ),
        ["b:next"]
    );
}

#[test]
fn public_pages_report_only_reached_sandboxes_including_a_newly_blocked_cursor_owner() {
    let fx = Fixture::new("skipped");
    let host = layerfs_home::names::HOST_MACHINE;
    for s in ["b", "d"] {
        fx.sandbox(s, host);
    }
    for s in ["a", "c", "e"] {
        fx.sandbox(s, "stopped");
    }
    write_entity(
        &paths::machine_record(&fx.0, "stopped"),
        &SdkValue::map([
            ("name", SdkValue::text("stopped")),
            ("platform", SdkValue::text("lima")),
            ("state", SdkValue::text("stopped")),
        ]),
    )
    .unwrap();
    fx.record("b", 1, Some("one"), "/1");
    fx.record("b", 2, Some("two"), "/2");
    fx.record("d", 3, Some("three"), "/3");
    let first = list(
        &fx.0,
        &ListRequest {
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&first, "items", "workspace"), ["b:one"]);
    assert_eq!(rows(&first, "not_listed", "sandbox"), ["a"]);
    fx.sandbox("b", "stopped");
    let last = list(
        &fx.0,
        &ListRequest {
            limit: Some(1),
            cursor: Some(first.get_text("next_cursor").unwrap().to_owned()),
            sandbox: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&last, "items", "workspace"), ["d:three"]);
    assert_eq!(rows(&last, "not_listed", "sandbox"), ["b", "c", "e"]);
    assert_eq!(last.get("next_cursor"), Some(&SdkValue::Null));
}

#[test]
fn a_replaced_or_incomplete_index_is_rebuilt_from_the_id_records() {
    let fx = Fixture::new("corrupt-cache");
    fx.record("s", 1, Some("a"), "/a");
    fx.record("s", 2, Some("b"), "/b");
    let original = worker(&fx.0, &["s"], None, 2);
    let dir = paths::sandbox_dir(&fx.0, "s");
    let index = dir.join("workspace-list.index");
    // An interrupted copy or an unrelated empty SQLite database cannot
    // turn the authoritative list into an apparently successful empty page.
    std::fs::write(&index, b"incomplete index").unwrap();
    assert_eq!(worker(&fx.0, &["s"], None, 2), original);
    std::fs::remove_file(dir.join("workspace-list.seal")).unwrap();
    assert_eq!(worker(&fx.0, &["s"], None, 2), original);
}

#[test]
fn read_only_inventory_can_return_a_page_without_creating_an_index() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new("read-only");
    fx.record("s", 1, Some("z"), "/z");
    fx.record("s", 2, Some("a"), "/a");
    let dir = paths::sandbox_dir(&fx.0, "s");
    // The build lock also keeps this a read-only-path test under root,
    // whose open would otherwise bypass 0500 permissions.
    let lock = layerfs_home::lock::entity::take(
        &dir.join(".workspace-list.lock"),
        std::time::Duration::ZERO,
        "test owns cache lock",
    )
    .unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let first = worker(&fx.0, &["s"], None, 1);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    drop(lock);
    assert_eq!(rows(&first, "items", "workspace"), ["s:a"]);
    assert_eq!(first.get("more"), Some(&SdkValue::Bool(true)));
    assert!(!dir.join("workspace-list.index").exists());
}

#[test]
fn a_worker_prefix_merges_with_interleaved_local_sandboxes_at_the_byte_boundary() {
    use layerfs_home::disk::write_record;
    use layerfs_machine::route::{read_frame, write_frame, Hello};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let fx = Fixture::new("mixed-owner");
    let worker_records = Fixture::new("mixed-owner-worker");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    write_record(
        &paths::machine_record(&fx.0, "box"),
        &SdkValue::map([
            ("name", SdkValue::text("box")),
            ("platform", SdkValue::text("lima")),
            ("vm_name", SdkValue::text("layerfs-00000000-box")),
            ("state", SdkValue::text("running")),
        ]),
    )
    .unwrap();
    let secret = "0123456789abcdef0123456789abcdef";
    write_record(
        &paths::worker_record(&fx.0, "box"),
        &SdkValue::map([
            (
                "address",
                SdkValue::text(listener.local_addr().unwrap().to_string()),
            ),
            ("secret", SdkValue::text(secret)),
        ]),
    )
    .unwrap();
    for s in ["a", "d"] {
        fx.sandbox(s, "box");
        worker_records.record(s, 1, Some("w"), "/w");
    }
    for s in ["b", "c"] {
        fx.sandbox(s, layerfs_home::names::HOST_MACHINE);
    }
    fx.record("b", 2, Some("w"), &"x".repeat(65537));
    fx.record("c", 3, Some("w"), "/c");

    let worker_root = worker_records.0.clone();
    let server = std::thread::spawn(move || {
        for (expected_names, after) in [(vec!["a", "d"], None), (vec!["d"], Some("b"))] {
            let until = Instant::now() + Duration::from_secs(5);
            let mut socket = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                    {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert_eq!(
                read_frame(&mut socket).unwrap().unwrap().get_text("secret"),
                Some(secret)
            );
            write_frame(&mut socket, &Hello::own().to_frame()).unwrap();
            let request = read_frame(&mut socket).unwrap().unwrap();
            assert_eq!(request.get_text("op"), Some(layerfs_workspace::list::OP));
            let args = request.get("args").unwrap();
            assert_eq!(args.get_int("limit"), Some(3));
            assert_eq!(args.get_text("after_sandbox"), after);
            assert_eq!(
                args.get("sandboxes"),
                Some(&SdkValue::List(
                    expected_names.into_iter().map(SdkValue::text).collect()
                ))
            );
            let answer = in_worker(&worker_root, args).unwrap();
            write_frame(&mut socket, &SdkValue::map([("value", answer)])).unwrap();
        }
    });
    let first = list(
        &fx.0,
        &ListRequest {
            limit: Some(3),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&first, "items", "workspace"), ["a:w", "b:w"]);
    assert_eq!(
        rows(&first, "items", "id"),
        [format!("{:064x}", 1), format!("{:064x}", 2)]
    );
    let second = list(
        &fx.0,
        &ListRequest {
            limit: Some(3),
            cursor: Some(first.get_text("next_cursor").unwrap().to_owned()),
            sandbox: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&second, "items", "workspace"), ["c:w", "d:w"]);
    assert_eq!(
        rows(&second, "items", "id"),
        [format!("{:064x}", 3), format!("{:064x}", 1)]
    );
    assert_eq!(second.get("next_cursor"), Some(&SdkValue::Null));
    server.join().unwrap();
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn inventories_crossing_either_sort_bound_seek_the_same_flat_index() {
    let fx = Fixture::new("spill");
    for i in (0..300).rev() {
        fx.record("count", 300 - i, Some(&format!("w{i:03}")), "/w");
    }
    let huge = format!("/old/{}", "x".repeat(33 * 1024));
    fx.record("bytes", 1, None, &huge);
    fx.record("bytes", 2, Some("z"), "/z");
    for (s, after, last) in [
        ("count", "w298", "count:w299"),
        ("bytes", huge.as_str(), "bytes:z"),
    ] {
        let first = worker(&fx.0, &[s], None, 1);
        assert_eq!(first.get("more"), Some(&SdkValue::Bool(true)));
        let index = paths::sandbox_dir(&fx.0, s).join("workspace-list.index");
        let bytes = std::fs::read(index).unwrap();
        assert_eq!(&bytes[..8], b"LFSWLI01");
        let end = worker(&fx.0, &[s], Some((s, after)), 1);
        assert_eq!(rows(&end, "items", "workspace"), [last]);
        assert_eq!(end.get("more"), Some(&SdkValue::Bool(false)));
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn either_nonregular_cache_sidecar_is_replaced_from_records() {
    use std::os::unix::fs::symlink;
    let fx = Fixture::new("nonregular");
    fx.record("s", 1, Some("a"), "/a");
    let answer = worker(&fx.0, &["s"], None, 1);
    let dir = paths::sandbox_dir(&fx.0, "s");
    for name in ["workspace-list.seal", "workspace-list.index"] {
        let path = dir.join(name);
        let copy = dir.join(format!("{name}.copy"));
        std::fs::copy(&path, &copy).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&copy, &path).unwrap();
        assert_eq!(worker(&fx.0, &["s"], None, 1), answer);
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert!(copy.is_file());
    }
}

/// `--project` and `--by` select rows before the page budget, in the record
/// owner, and the cursor carries them: a filter left off continues, one
/// given again must be the same, another is refused.
#[test]
fn project_and_by_filter_before_the_budget_and_ride_the_cursor() {
    let fx = Fixture::new("filters");
    let host = layerfs_home::names::HOST_MACHINE;
    fx.sandbox("s", host);
    // record() keeps project `store/project`; a second project's rows are
    // written with mounted_by for their caller
    let make = |id: usize, name: &str, project: (&str, &str), caller: Option<&str>| {
        let file = paths::workspace_dir(&fx.0, "s").join(format!("{id:064x}.json"));
        layerfs_sandbox::record::WorkspaceRecord::mounted_by(
            format!("{id:064x}"),
            Some(name),
            project,
            ("dev", "/w"),
            id as i64,
            caller,
        )
        .write(&file)
        .unwrap();
    };
    // ordered rows: w1..w4 — only w2 (project) and w3 (caller) match
    make(1, "w1", ("project", "store"), None);
    make(2, "w2", ("other", "store"), None);
    make(3, "w3", ("project", "store"), Some("dsh_root"));
    make(4, "w4", ("project", "store"), Some("somebody"));
    let by_project = |cursor: Option<String>, limit: i64| {
        list(
            &fx.0,
            &ListRequest {
                project: Some("store/other".to_owned()),
                limit: Some(limit),
                cursor,
                ..Default::default()
            },
        )
        .unwrap()
    };
    // --project: filtered rows cost no budget, so a page of one finds w2
    let first = by_project(None, 1);
    assert_eq!(rows(&first, "items", "workspace"), ["s:w2"]);
    assert_eq!(first.get("next_cursor"), Some(&SdkValue::Null));

    // --by: `dsh_root_` matches the root and its subagents, before budget
    let by = list(
        &fx.0,
        &ListRequest {
            by: Some("dsh_root_".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&by, "items", "workspace"), ["s:w3"]);
    // rows carry the caller, running and commands (empty here)
    let first_item = match by.get("items") {
        Some(SdkValue::List(items)) => items[0].clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(first_item.get_text("caller"), Some("dsh_root"));
    assert_eq!(first_item.get("running"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(
        first_item.get("commands"),
        Some(&SdkValue::List(Vec::new()))
    );
    // a record an earlier build wrote has no caller and matches no --by
    let nobody = list(
        &fx.0,
        &ListRequest {
            by: Some("somebody".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&nobody, "items", "workspace"), ["s:w4"]);
    assert!(list(
        &fx.0,
        &ListRequest {
            by: Some("nobody".to_owned()),
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap()
    .get_text("next_cursor")
    .is_none());

    // the cursor carries the filter: paged at one row per project-matched page
    let paged = list(
        &fx.0,
        &ListRequest {
            project: Some("store/project".to_owned()),
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&paged, "items", "workspace"), ["s:w1"]);
    let cursor = paged.get_text("next_cursor").unwrap().to_owned();
    // filter left off: continues with the cursor's project
    let next = list(
        &fx.0,
        &ListRequest {
            limit: Some(1),
            cursor: Some(cursor.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&next, "items", "workspace"), ["s:w3"]);
    // the same filter again is admitted
    let same = list(
        &fx.0,
        &ListRequest {
            project: Some("store/project".to_owned()),
            limit: Some(1),
            cursor: Some(cursor.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows(&same, "items", "workspace"), ["s:w3"]);
    // a changed filter is refused
    let refusal = list(
        &fx.0,
        &ListRequest {
            project: Some("store/other".to_owned()),
            cursor: Some(cursor),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(refusal.code, "InvalidInput");
}

#[test]
fn unreadable_exec_records_answer_running_and_commands_null() {
    let fx = Fixture::new("unknown-running");
    fx.record("s", 1, Some("one"), "/1");
    let exec = paths::sandbox_dir(&fx.0, "s")
        .join("workspace")
        .join(format!("{:064x}", 1))
        .join("exec");
    std::fs::create_dir_all(&exec).unwrap();
    std::fs::write(exec.join("exec-damaged.json"), b"bad").unwrap();
    let unknown = |item: &SdkValue| {
        assert_eq!(item.get("running"), Some(&SdkValue::Null), "{item:?}");
        assert_eq!(item.get("commands"), Some(&SdkValue::Null), "{item:?}");
    };
    // the paged worker window
    let paged = worker(&fx.0, &["s"], None, 10);
    let Some(SdkValue::List(items)) = paged.get("items") else {
        panic!("{paged:?}");
    };
    assert_eq!(items.len(), 1);
    unknown(&items[0]);
    // the grouped worker reply
    let grouped = in_worker(
        &fx.0,
        &SdkValue::map([("sandboxes", SdkValue::List(vec![SdkValue::text("s")]))]),
    )
    .unwrap();
    let Some(SdkValue::List(groups)) = grouped.get("sandboxes") else {
        panic!("{grouped:?}");
    };
    let Some(SdkValue::List(records)) = groups[0].get("workspaces") else {
        panic!("{grouped:?}");
    };
    unknown(&records[0]);
}

/// A list filtered by `--by` or `--project` names a Sandbox it could not
/// read only when that Sandbox may hold a Workspace the filter selects:
/// another caller's lost Sandbox on this host (its records in the home, none
/// matching) is left out, while the whole-home list names every one. A
/// Sandbox whose records its machine's worker keeps, unread, is still named.
#[test]
fn a_filtered_list_leaves_out_unrelated_lost_sandboxes() {
    let fx = Fixture::new("unrelated-lost");
    let host = layerfs_home::names::HOST_MACHINE;
    let lost = |name: &str| {
        write_entity(
            &paths::sandbox_record(&fx.0, name),
            &SdkValue::map([
                ("name", SdkValue::text(name)),
                ("machine", SdkValue::text(host)),
                // An ended Sandbox keeps its record with a null runtime id.
                ("id", SdkValue::Null),
            ]),
        )
        .unwrap();
    };
    let make = |sandbox: &str, id: usize, caller: &str| {
        let file = paths::workspace_dir(&fx.0, sandbox).join(format!("{id:064x}.json"));
        layerfs_sandbox::record::WorkspaceRecord::mounted_by(
            format!("{id:064x}"),
            Some("w"),
            ("project", "store"),
            ("dev", "/w"),
            id as i64,
            Some(caller),
        )
        .write(&file)
        .unwrap();
    };
    fx.sandbox("mine", host);
    make("mine", 1, "user_me");
    lost("lost-empty");
    lost("lost-mine");
    make("lost-mine", 2, "user_me");
    lost("lost-other");
    make("lost-other", 3, "user_other");
    fx.sandbox("on-stopped", "stopped");
    write_entity(
        &paths::machine_record(&fx.0, "stopped"),
        &SdkValue::map([
            ("name", SdkValue::text("stopped")),
            ("platform", SdkValue::text("lima")),
            ("state", SdkValue::text("stopped")),
        ]),
    )
    .unwrap();
    let listed = |by: Option<&str>, project: Option<&str>| {
        list(
            &fx.0,
            &ListRequest {
                by: by.map(str::to_owned),
                project: project.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let all = listed(None, None);
    assert_eq!(
        rows(&all, "not_listed", "sandbox"),
        ["lost-empty", "lost-mine", "lost-other", "on-stopped"]
    );
    let mine = listed(Some("user_me"), None);
    assert_eq!(rows(&mine, "items", "workspace"), ["mine:w"]);
    assert_eq!(
        rows(&mine, "not_listed", "sandbox"),
        ["lost-mine", "on-stopped"]
    );
    let nobody = listed(Some("user_nobody"), None);
    assert_eq!(rows(&nobody, "not_listed", "sandbox"), ["on-stopped"]);
    let other_project = listed(None, Some("store/other"));
    assert_eq!(
        rows(&other_project, "not_listed", "sandbox"),
        ["on-stopped"]
    );
    let project = listed(None, Some("store/project"));
    assert_eq!(
        rows(&project, "not_listed", "sandbox"),
        ["lost-mine", "lost-other", "on-stopped"]
    );
}
