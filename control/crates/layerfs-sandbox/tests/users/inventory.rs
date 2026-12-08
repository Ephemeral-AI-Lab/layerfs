//! The relationships no record stores (#536 §5, §9.2): which Stores and
//! Sandboxes a machine holds, which Sandboxes a Store or a project has, and
//! the `InUse`/`Busy` refusals built from them, with their texts. Layout 4: a
//! Sandbox is read from `sandbox/<name>/` alone; a layout 2 folder under a
//! machine is never read.
use layerfs_home::disk::{paths, write_record};
use layerfs_home::json::parse;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::status::inventory;
use layerfs_store::admin::record::store::StoreRecord;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// One home per call: parallel tests can read the same clock value (macOS
/// gives microseconds), so a counter keeps their homes apart.
fn tempdir() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "layerfs-inventory-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn record(path: &Path, text: &str) {
    write_record(path, &parse(text).unwrap()).unwrap();
}

/// Machines `native`, `dev` (Lima) and `fc` (an old Firecracker record
/// hosted on `dev`); Stores `shop` (on
/// `dev`), `docs` (no machine: `native`) and `pg` (PostgreSQL); Sandboxes
/// (records layout 4) `a` (a daemon of shop, on dev), `b` (a daemon of
/// docs holding a Workspace of docs/web, on native) and `c` (a daemon of
/// shop starting, on dev); a folder `d` with no record and a layout 2 record `z` under
/// `machine/dev/sandbox/`, which no call reads.
fn home() -> PathBuf {
    let home = tempdir();
    record(
        &paths::machine_record(&home, layerfs_home::names::HOST_MACHINE),
        r#"{"platform":"host"}"#,
    );
    record(
        &paths::machine_record(&home, "dev"),
        // a 2.0 record names its VM (one without is an earlier build's)
        r#"{"platform":"lima","vm_name":"layerfs-00000000-dev"}"#,
    );
    record(
        &paths::machine_record(&home, "fc"),
        r#"{"platform":"firecracker","host":"dev"}"#,
    );
    record(
        &paths::store_record(&home, "shop"),
        r#"{"kind":"sqlite","machine":"dev"}"#,
    );
    record(&paths::store_record(&home, "docs"), r#"{"kind":"sqlite"}"#);
    record(
        &paths::store_record(&home, "pg"),
        r#"{"kind":"postgresql"}"#,
    );
    record(
        &paths::sandbox_record(&home, "a"),
        r#"{"v":1,"layout":4,"name":"a","machine":"dev","daemons":[{"store":"shop","state":"started"}]}"#,
    );
    record(
        &paths::sandbox_record(&home, "b"),
        &r#"{"v":1,"layout":4,"name":"b","machine":"HOST_MACHINE","daemons":[{"store":"docs","state":"started"}]}"#
            .replace("HOST_MACHINE", layerfs_home::names::HOST_MACHINE),
    );
    record(
        &paths::sandbox_record(&home, "c"),
        r#"{"v":1,"layout":4,"name":"c","machine":"dev","daemons":[{"store":"shop","state":"starting"}]}"#,
    );
    // b, on this computer, holds a Workspace of docs/web
    let id = "0b".repeat(32);
    layerfs_sandbox::record::WorkspaceRecord::mounted(
        id.clone(),
        None,
        ("web", "docs"),
        ("main", "/w/b"),
        1,
    )
    .write(
        &paths::sandbox_dir(&home, "b")
            .join("workspace")
            .join(format!("{id}.json")),
    )
    .unwrap();
    std::fs::create_dir_all(paths::sandbox_dir(&home, "d")).unwrap();
    record(
        &paths::machine_dir(&home, "dev").join("sandbox/z/record.json"),
        r#"{"name":"z","project":"shop/api","machine":"dev"}"#,
    );
    home
}

#[test]
fn relationships_are_read_from_the_records() {
    let home = home();
    assert_eq!(inventory::stores_on(&home, "dev").unwrap(), ["shop"]);
    assert_eq!(
        inventory::stores_on(&home, layerfs_home::names::HOST_MACHINE).unwrap(),
        ["docs"]
    );
    assert_eq!(inventory::sandboxes_on(&home, "dev").unwrap(), ["a", "c"]);
    assert_eq!(inventory::hosted_on(&home, "dev").unwrap(), ["fc"]);
    let names: Vec<_> = inventory::sandboxes(&home)
        .unwrap()
        .iter()
        .map(|s| (s.machine().to_owned(), s.name().to_owned()))
        .collect();
    assert_eq!(
        names,
        [
            ("dev".into(), "a".into()),
            (layerfs_home::names::HOST_MACHINE.into(), "b".into()),
            ("dev".into(), "c".into())
        ]
    );
    assert_eq!(
        inventory::sandbox(&home, "b").unwrap().unwrap().machine(),
        layerfs_home::names::HOST_MACHINE
    );
    assert!(inventory::sandbox(&home, "d").unwrap().is_none());
    assert!(inventory::sandbox(&home, "z").unwrap().is_none());
    assert_eq!(
        inventory::sandboxes_of_store(&home, "shop").unwrap(),
        ["a", "c"]
    );
    assert_eq!(
        inventory::sandboxes_of_project(&home, "docs/web").unwrap(),
        ["b"]
    );
    assert!(inventory::sandboxes_of_project(&home, "docs/api")
        .unwrap()
        .is_empty());
    // §5: an open Sandbox of the project refuses `project.delete` with
    // `Busy`, even with nothing mounted.
    let refusal = inventory::can_remove_project(&home, "docs/web").unwrap_err();
    assert_eq!(refusal.code, "Busy");
    assert_eq!(refusal.message, "Sandbox b of docs/web is running");
    // #536 §10: the detail names the entity and phase/op, not only `related`
    let entity = refusal.detail.get("entity").expect("entity");
    assert_eq!(entity.get_text("kind"), Some("project"));
    assert_eq!(entity.get_text("name"), Some("docs/web"));
    assert_eq!(refusal.detail.get("phase"), Some(&SdkValue::Null));
    assert_eq!(refusal.detail.get("op"), Some(&SdkValue::Null));
    assert_eq!(
        refusal.detail.get("related"),
        Some(&SdkValue::List(vec![SdkValue::map([
            ("kind", SdkValue::text("sandbox")),
            ("name", SdkValue::text("b"))
        ])]))
    );
    let refusal = inventory::can_remove_project(&home, "shop/api").unwrap_err();
    assert_eq!(refusal.code, "Busy");
    assert!(inventory::can_remove_project(&home, "docs/api").is_ok());
    let _ = std::fs::remove_dir_all(&home);
}

/// A Store record can name a machine with no record of its own: the doctor's
/// data-volume check inventories those sqlite Stores before an orphan volume
/// is removed.
#[test]
fn stores_on_a_machine_with_no_record_are_still_read() {
    let home = home();
    record(
        &paths::store_record(&home, "orphan"),
        r#"{"kind":"sqlite","machine":"ghost"}"#,
    );
    assert_eq!(inventory::stores_on(&home, "ghost").unwrap(), ["orphan"]);
    let _ = std::fs::remove_dir_all(&home);
}

/// A PostgreSQL Store is on no machine: a machine's own connection to one
/// (its record's `machines`) and a Sandbox of one hold no Store on the
/// machine, so only its sqlite Stores, Sandboxes and hosted records refuse
/// its removal.
#[test]
fn a_postgresql_store_holds_no_machine() {
    let home = home();
    record(
        &paths::store_record(&home, "team"),
        r#"{"kind":"postgresql","machines":{"dev":{"url":"postgresql://lfs_dev@10.0.0.5/team"}}}"#,
    );
    assert_eq!(inventory::stores_on(&home, "dev").unwrap(), ["shop"]);
    let refusal = inventory::can_remove_machine(&home, "dev").unwrap_err();
    assert!(
        refusal.message.contains("Stores shop;"),
        "{}",
        refusal.message
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_checks_refuse_in_use_with_the_same_texts() {
    let home = home();
    let refusal = inventory::can_remove_machine(&home, "dev").unwrap_err();
    assert_eq!(refusal.code, "InUse");
    assert_eq!(
        refusal.message,
        "machine dev holds Stores shop; Sandboxes a, c; old Firecracker machines fc"
    );
    // each kind as a next field; Stores hold it too, so no single fix
    let listed =
        |names: &[&str]| SdkValue::List(names.iter().map(|n| SdkValue::text(*n)).collect());
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(next.get("stores"), Some(&listed(&["shop"])));
    assert_eq!(next.get("sandboxes"), Some(&listed(&["a", "c"])));
    assert_eq!(next.get("machines"), Some(&listed(&["fc"])));
    assert_eq!(refusal.detail.get("fix"), None);
    // #536 §10b: what holds it, in `detail.related`
    let held = |kind: &str, name: &str| {
        SdkValue::map([
            ("kind", SdkValue::text(kind)),
            ("name", SdkValue::text(name)),
        ])
    };
    assert_eq!(
        refusal.detail.get("related"),
        Some(&SdkValue::List(vec![
            held("store", "shop"),
            held("sandbox", "a"),
            held("sandbox", "c"),
            held("machine", "fc"),
        ]))
    );
    let refusal = inventory::can_stop_machine(&home, "dev").unwrap_err();
    assert_eq!(
        refusal.message,
        "machine dev runs Sandboxes a, c: remove them first, or stop it with --force"
    );
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(next.get("sandboxes"), Some(&listed(&["a", "c"])));
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs sandbox remove a && layerfs sandbox remove c && layerfs machine stop dev")
    );
    let related = refusal.detail.get("related").unwrap();
    assert_eq!(
        related,
        &SdkValue::List(
            ["a", "c"]
                .iter()
                .map(|n| SdkValue::map([
                    ("kind", SdkValue::text("sandbox")),
                    ("name", SdkValue::text(*n))
                ]))
                .collect()
        )
    );
    let refusal =
        inventory::can_change_machine(&home, layerfs_home::names::HOST_MACHINE).unwrap_err();
    assert_eq!(
        refusal.message,
        format!("Sandbox b runs on machine {HOST_MACHINE}: remove it before changing it")
    );
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(next.get("sandboxes"), Some(&listed(&["b"])));
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs sandbox remove b")
    );
    let refusal = inventory::store_idle(&home, "shop").unwrap_err();
    assert_eq!(refusal.message, "Store shop has running Sandboxes: a, c");
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(next.get("sandboxes"), Some(&listed(&["a", "c"])));
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs sandbox remove a && layerfs sandbox remove c")
    );
    let names = |related: &SdkValue| match related {
        SdkValue::List(items) => items
            .iter()
            .map(|i| i.get_text("name").unwrap().to_owned())
            .collect(),
        _ => Vec::new(),
    };
    assert_eq!(names(refusal.detail.get("related").unwrap()), ["a", "c"]);
    assert!(inventory::store_idle(&home, "pg").is_ok());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_move_checks_the_stores_side() {
    use layerfs_store::backend::sqlite::move_leftover::can_move;
    let home = home();
    let store = |name: &str, text: &str| StoreRecord::from_record(name, parse(text).unwrap());
    let on_dev = store("shop", r#"{"name":"shop","kind":"sqlite","machine":"dev"}"#);
    let here = store(
        "app",
        &r#"{"name":"app","kind":"sqlite","machine":"HOST_MACHINE"}"#
            .replace("HOST_MACHINE", layerfs_home::names::HOST_MACHINE),
    );
    let pg = store(
        "pg",
        r#"{"name":"pg","kind":"postgresql","url":"postgresql://u@h/d"}"#,
    );
    let code = |result: Result<Option<String>, layerfs_protocol::sdk::SdkRefusal>| {
        result.unwrap_err().code
    };
    // to or from this computer: the machine it goes from
    assert_eq!(
        can_move(&home, &on_dev, layerfs_home::names::HOST_MACHINE).unwrap(),
        Some("dev".to_owned())
    );
    assert_eq!(
        can_move(&home, &here, "dev").unwrap(),
        Some(layerfs_home::names::HOST_MACHINE.to_owned())
    );
    assert_eq!(
        can_move(&home, &here, layerfs_home::names::HOST_MACHINE).unwrap(),
        None
    );
    let refusal = can_move(&home, &pg, layerfs_home::names::HOST_MACHINE).unwrap_err();
    assert!(
        refusal.message.contains("does not move"),
        "{}",
        refusal.message
    );
    // between two other machines: refused, naming the move here first (C13)
    let refusal = can_move(&home, &on_dev, "fc").unwrap_err();
    assert_eq!(refusal.code, "InvalidInput");
    assert!(
        refusal
            .message
            .contains(&format!("`layerfs store move shop {HOST_MACHINE}`")),
        "{}",
        refusal.message
    );
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some(format!("layerfs store move shop {HOST_MACHINE}").as_str())
    );
    assert_eq!(code(can_move(&home, &here, "nosuch")), "NotFound");
    assert_eq!(code(can_move(&home, &pg, "dev")), "InvalidInput");
    let _ = std::fs::remove_dir_all(&home);
}

/// Held by Sandboxes alone, a machine's removal is fixed by removing them
/// first; a stopped machine gets no such fix, since `sandbox remove` cannot
/// reach a daemon on it (LF2 review).
#[test]
fn a_stopped_machine_offers_no_sandbox_removal() {
    let home = home();
    let machine = paths::machine_record(&home, "box");
    record(
        &machine,
        r#"{"platform":"lima","vm_name":"layerfs-00000000-box","state":"running"}"#,
    );
    record(
        &paths::sandbox_record(&home, "s1"),
        r#"{"v":1,"name":"s1","project":"docs/web","machine":"box"}"#,
    );
    let refusal = inventory::can_remove_machine(&home, "box").unwrap_err();
    assert_eq!(refusal.message, "machine box holds Sandboxes s1");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs sandbox remove s1 && layerfs machine remove box")
    );
    record(
        &machine,
        r#"{"platform":"lima","vm_name":"layerfs-00000000-box","state":"stopped"}"#,
    );
    let refusal = inventory::can_remove_machine(&home, "box").unwrap_err();
    assert_eq!(refusal.code, "InUse");
    assert!(
        refusal
            .message
            .starts_with("machine box holds Sandboxes s1; it is stopped"),
        "{}",
        refusal.message
    );
    assert_eq!(refusal.detail.get("fix"), None);
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(
        next.get("sandboxes"),
        Some(&SdkValue::List(vec![SdkValue::text("s1")]))
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A machine whose record has no 2.0 name (`vm_name`) and still holds
/// Sandboxes, a Store and an old Firecracker record: its state, as the
/// records give it, shows the same fix chain as its remove's `InUse`
/// refusal (RT5 note 3), built by the one builder; with nothing on it the
/// fix is the bare remove.
#[test]
fn a_nameless_machines_state_shows_its_refusals_chain() {
    let home = home();
    let machine = paths::machine_record(&home, "dev");
    record(&machine, r#"{"platform":"lima","state":"running"}"#);
    let chain = "layerfs sandbox remove a && layerfs sandbox remove c && \
                 layerfs store remove shop && layerfs machine remove fc && \
                 layerfs machine remove dev";
    let refusal = inventory::can_remove_machine(&home, "dev").unwrap_err();
    assert_eq!(refusal.code, "InUse");
    assert_eq!(refusal.detail.get_text("fix"), Some(chain));
    let read = layerfs_machine::record::machine::MachineRecord::read(&home, "dev").unwrap();
    let state = inventory::machine_state(&home, "dev", read.as_ref()).unwrap();
    let fields = state.write(SdkValue::Map(Vec::new()));
    assert_eq!(fields.get_text("reason"), Some("outdated"), "{fields:?}");
    assert_eq!(fields.get_text("fix"), Some(chain));
    // the same machine with nothing recorded on it
    let bare = tempdir();
    record(
        &paths::machine_record(&bare, "dev"),
        r#"{"platform":"lima","state":"running"}"#,
    );
    let read = layerfs_machine::record::machine::MachineRecord::read(&bare, "dev").unwrap();
    let state = inventory::machine_state(&bare, "dev", read.as_ref()).unwrap();
    let fields = state.write(SdkValue::Map(Vec::new()));
    assert_eq!(fields.get_text("fix"), Some("layerfs machine remove dev"));
    inventory::can_remove_machine(&bare, "dev").unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&bare);
}

/// The host environment (H-5) holds its machine and its Stores only while a
/// daemon of it runs, and is never offered for removal: an idle one is not
/// named; a running one is named with what frees it, and the fix removes
/// only the other Sandboxes.
#[test]
fn the_host_environment_holds_only_while_a_daemon_runs_and_is_never_removed_by_a_fix() {
    let home = home();
    record(
        &paths::sandbox_record(&home, "host"),
        &r#"{"v":1,"layout":4,"name":"host","machine":"HOST_MACHINE","daemons":[{"store":"docs","state":"started"}]}"#
            .replace("HOST_MACHINE", HOST_MACHINE),
    );
    // no daemon record, no process, no start holding its turn: idle
    let refusal = inventory::can_change_machine(&home, HOST_MACHINE).unwrap_err();
    assert_eq!(
        refusal.message,
        format!("Sandbox b runs on machine {HOST_MACHINE}: remove it before changing it")
    );
    assert_eq!(inventory::sandboxes_of_store(&home, "docs").unwrap(), ["b"]);
    // a start holds its turn: it runs, and holds both
    let turn = home.join("sandbox/host/serve.lock");
    let file = std::fs::File::create(&turn).unwrap();
    assert!(layerfs_home::lock::flock::try_lock(&file, true).unwrap());
    let checks = [
        inventory::can_change_machine(&home, HOST_MACHINE).unwrap_err(),
        inventory::can_stop_machine(&home, HOST_MACHINE).unwrap_err(),
        inventory::store_idle(&home, "docs").unwrap_err(),
    ];
    layerfs_home::lock::flock::unlock(&file);
    for refusal in checks {
        assert!(
            refusal.message.contains("host")
                && refusal
                    .message
                    .contains("the host environment is never removed"),
            "{}",
            refusal.message
        );
        assert_eq!(
            refusal.detail.get_text("fix"),
            Some("layerfs sandbox remove b"),
            "{refusal:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// A host daemon that ended itself idle holds its Store no longer; once the
/// Store is free (`store remove` and the other `store_idle` callers), the
/// host environment forgets it, so no later host call reads that Store.
#[test]
fn a_free_store_s_ended_host_daemon_is_forgotten() {
    let home = home();
    let run = home.join("run/layerfs-0-host");
    let daemon = run.join("daemon/docs");
    std::fs::create_dir_all(&daemon).unwrap();
    std::fs::write(
        daemon.join("daemon.log"),
        "LAYERFS_DAEMON_LISTEN 127.0.0.1:1\nLAYERFS_DAEMON_IDLE_EXIT\n",
    )
    .unwrap();
    record(
        &paths::sandbox_record(&home, "host"),
        &format!(
            r#"{{"v":1,"layout":4,"name":"host","machine":"{HOST_MACHINE}","environment":{{"directory":"{}"}},"daemons":[{{"store":"docs","state":"started"}}]}}"#,
            run.display()
        ),
    );
    let records = home.join("sandbox/host/daemon/docs");
    record(
        &records.join("record.json"),
        &format!(
            r#"{{"directory":"{}","pid":999999999,"start":"1","boot":"0000000000000000000000000000000a"}}"#,
            daemon.display()
        ),
    );
    // b, a Sandbox of docs that runs, still holds it: nothing is forgotten
    assert!(inventory::store_idle(&home, "docs").is_err());
    assert!(records.is_dir());
    std::fs::remove_dir_all(home.join("sandbox/b")).unwrap();
    inventory::store_idle(&home, "docs").unwrap();
    let host = std::fs::read_to_string(paths::sandbox_record(&home, "host")).unwrap();
    assert!(!host.contains("\"docs\""), "{host}");
    assert!(!records.exists(), "its daemon record folder goes");
    assert!(!daemon.exists(), "its run folder goes too");
    let _ = std::fs::remove_dir_all(&home);
}

/// A host daemon whose recorded process is gone without the idle marker
/// was lost (it crashed). While a Workspace record of its Store is left,
/// that Workspace may hold uncommitted changes, so the daemon still holds
/// its Store and its machine: a Store call refuses `InUse`, naming the
/// Workspace, with the unmount that forgets it as its fix while its overlay
/// holds no change, and no fix once it does. Once no record
/// of its Store is left it holds neither (the Store call forgets it then:
/// `tests/lifecycle/orphan_forget.rs`), except while a start or mount
/// holds its turn.
#[test]
fn a_lost_host_daemon_holds_its_store_while_its_workspaces_are_recorded() {
    use layerfs_sandbox::record::built_ins;
    let home = home();
    let run = home.join("run/layerfs-0-host");
    let daemon = run.join("daemon/docs");
    std::fs::create_dir_all(&daemon).unwrap();
    // its log ends without the idle marker: it did not end itself
    std::fs::write(
        daemon.join("daemon.log"),
        "LAYERFS_DAEMON_LISTEN 127.0.0.1:1\n",
    )
    .unwrap();
    record(
        &paths::sandbox_record(&home, "host"),
        &format!(
            r#"{{"v":1,"layout":4,"name":"host","machine":"{HOST_MACHINE}","environment":{{"directory":"{}"}},"daemons":[{{"store":"docs","state":"started"}}]}}"#,
            run.display()
        ),
    );
    let dir = paths::sandbox_dir(&home, "host");
    let records = dir.join("daemon/docs");
    // no process has this id: proven gone
    record(
        &records.join("record.json"),
        &format!(
            r#"{{"directory":"{}","pid":999999999,"start":"1","boot":"0000000000000000000000000000000a"}}"#,
            daemon.display()
        ),
    );
    // a Workspace it served
    let id = "0c".repeat(32);
    let json = dir.join("workspace").join(format!("{id}.json"));
    let point = home.join("w");
    layerfs_sandbox::record::WorkspaceRecord::mounted(
        id.clone(),
        Some("w"),
        ("web", "docs"),
        ("main", point.to_str().unwrap()),
        1,
    )
    .write(&json)
    .unwrap();
    assert!(built_ins::lost(&dir, "docs"));
    let kept = built_ins::left_behind(&dir, "docs").expect("gone");
    let kept: Vec<_> = kept.iter().filter_map(|w| w.name()).collect();
    assert_eq!(kept, ["w"]);
    assert!(!built_ins::ended(&dir, "docs"));
    // it holds its Store and its machine while that record is left
    let of = inventory::sandboxes_of_store(&home, "docs").unwrap();
    assert!(of.contains(&"host".to_owned()), "{of:?}");
    let on = inventory::sandboxes_on(&home, HOST_MACHINE).unwrap();
    assert!(on.contains(&"host".to_owned()), "{on:?}");
    // the Store free of b: refused, naming the Workspace and its unmount
    std::fs::remove_dir_all(home.join("sandbox/b")).unwrap();
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(
        refusal.message.contains("is gone") && refusal.message.contains("host:w"),
        "{refusal:?}"
    );
    assert!(!refusal.message.contains("never removed"), "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w"),
        "{refusal:?}"
    );
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(
        next.get("workspaces"),
        Some(&SdkValue::List(vec![SdkValue::text("host:w")])),
        "{refusal:?}"
    );
    // `project delete` of its project: the same Workspace and fix, never
    // one of another project of the Store
    let other = dir
        .join("workspace")
        .join(format!("{}.json", "0d".repeat(32)));
    layerfs_sandbox::record::WorkspaceRecord::mounted(
        "0d".repeat(32),
        Some("x"),
        ("api", "docs"),
        ("main", home.join("x").to_str().unwrap()),
        2,
    )
    .write(&other)
    .unwrap();
    let refusal = inventory::can_remove_project(&home, "docs/web").unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(refusal.message.contains("host:w"), "{refusal:?}");
    assert!(!refusal.message.contains("host:x"), "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w"),
        "{refusal:?}"
    );
    assert!(json.is_file() && records.is_dir() && daemon.is_dir());
    // a record with no name is named by its id, the handle its unmount
    // takes; its overlay, the empty template every overlay starts as, holds
    // no change, so the plain unmount is the fix
    let nameless_id = "0e".repeat(32);
    let nameless = dir.join("workspace").join(format!("{nameless_id}.json"));
    layerfs_sandbox::record::WorkspaceRecord::mounted(
        nameless_id.clone(),
        None,
        ("web", "docs"),
        ("main", home.join("n").to_str().unwrap()),
        3,
    )
    .write(&nameless)
    .unwrap();
    let overlay = daemon.join("overlay/3.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(&overlay).unwrap();
    db.execute_batch(include_str!(
        "../../../../../engine/crates/layerfs-overlay/sql/schema.sql"
    ))
    .unwrap();
    drop(db);
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    let unmount = format!("layerfs workspace unmount host:{nameless_id}");
    assert!(
        refusal.message.contains(&format!("host:{nameless_id}")),
        "{refusal:?}"
    );
    let fix = refusal.detail.get_text("fix").unwrap_or_default();
    assert!(fix.split(" && ").any(|step| step == unmount), "{refusal:?}");
    assert!(!refusal.message.contains("--discard"), "{refusal:?}");
    // with a change in it, that unmount would refuse `Dirty`: no fix, the
    // message names `--discard`, which drops the change, and the next
    // field `unsaved` names the Workspace; the overlay is left as it was
    let db = rusqlite::Connection::open(&overlay).unwrap();
    db.execute("INSERT INTO fs_entry VALUES (1, x'61', 1, 2, 0)", [])
        .unwrap();
    drop(db);
    let bytes = std::fs::read(&overlay).unwrap();
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.detail.get_text("fix"), None, "{refusal:?}");
    assert!(
        refusal.message.contains(&format!("`{unmount} --discard`")),
        "{refusal:?}"
    );
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(
        next.get("unsaved"),
        Some(&SdkValue::List(vec![SdkValue::text(format!(
            "host:{nameless_id}"
        ))])),
        "{refusal:?}"
    );
    assert_eq!(std::fs::read(&overlay).unwrap(), bytes);
    std::fs::remove_file(&overlay).unwrap();
    std::fs::remove_file(&nameless).unwrap();
    // its Workspaces forgotten (as their unmount does): it holds nothing
    std::fs::remove_file(&json).unwrap();
    std::fs::remove_file(&other).unwrap();
    assert_eq!(built_ins::left_behind(&dir, "docs"), Some(Vec::new()));
    assert_eq!(
        inventory::sandboxes_of_store(&home, "docs").unwrap(),
        Vec::<String>::new()
    );
    let on = inventory::sandboxes_on(&home, HOST_MACHINE).unwrap();
    assert!(!on.contains(&"host".to_owned()), "{on:?}");
    // while a start or mount holds its turn, it holds again
    let turn = dir.join("serve.lock");
    let held = std::fs::File::create(&turn).unwrap();
    assert!(layerfs_home::lock::flock::try_lock(&held, true).unwrap());
    let during = inventory::sandboxes_of_store(&home, "docs").unwrap();
    layerfs_home::lock::flock::unlock(&held);
    assert!(during.contains(&"host".to_owned()), "{during:?}");
    let _ = std::fs::remove_dir_all(&home);
}

/// A host daemon whose recorded process cannot be proven gone (this
/// process's own identity: it runs) was not lost, whatever its log says:
/// it holds its Store, with no Workspace record at all.
#[test]
fn a_host_daemon_not_proven_gone_holds_its_store() {
    use layerfs_sandbox::record::built_ins;
    let home = home();
    let run = home.join("run/layerfs-0-host");
    let daemon = run.join("daemon/docs");
    std::fs::create_dir_all(&daemon).unwrap();
    record(
        &paths::sandbox_record(&home, "host"),
        &format!(
            r#"{{"v":1,"layout":4,"name":"host","machine":"{HOST_MACHINE}","environment":{{"directory":"{}"}},"daemons":[{{"store":"docs","state":"started"}}]}}"#,
            run.display()
        ),
    );
    let dir = paths::sandbox_dir(&home, "host");
    let me = layerfs_os::process::LocalProcess::observe(std::process::id()).unwrap();
    record(
        &dir.join("daemon/docs/record.json"),
        &format!(
            r#"{{"directory":"{}","pid":{},"start":"{}","boot":"{:032x}"}}"#,
            daemon.display(),
            me.pid,
            me.start,
            me.boot.unwrap()
        ),
    );
    assert!(built_ins::left_behind(&dir, "docs").is_none());
    assert!(!built_ins::lost(&dir, "docs"));
    let of = inventory::sandboxes_of_store(&home, "docs").unwrap();
    assert!(of.contains(&"host".to_owned()), "{of:?}");
    let _ = std::fs::remove_dir_all(&home);
}
