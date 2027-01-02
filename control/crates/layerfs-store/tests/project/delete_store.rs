//! `project.delete`'s home path against a real local Store (T4.6): the
//! control layer writes its sidecar naming the admission, then admits the
//! project scope through `gc_register`/`gc_release`, so a live mount refuses
//! with `MountsActive` (its holders) and a live operation with `Busy`; a
//! refusal leaves a pending sidecar, no marker and no leaked admission
//! intent.
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{HistoryName, LayerStackId, NamedSnapshot};
use layerfs_home::disk::{layout, paths};
use layerfs_home::names::{ProjectRef, StoreName};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::state::State;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::branch::branch_named;
use layerfs_store::data::project::delete::run::{delete, Intent};
use layerfs_store::data::project::delete::worker::admit_project;
use layerfs_store::data::project::frame::DeleteAdmitFrame;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use layerfs_store::data::project::record::intent::{begin, DELETE};
use layerfs_store::data::project::with_users;
use layerfs_store::{Related, StoreUsers, LEASES};
use layerfs_store_service::lookup;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "layerfs-delete-store-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&directory);
    layout::create(&directory).unwrap();
    directory
}

/// A folder to initialize a project from: no home layout inside it.
fn plaindir(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "layerfs-delete-store-folder-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// True when the sandbox filesystem cannot hold a directly opened Store, so
/// these real-Store cases cannot run here. The fake-home cases in
/// `project_delete` cover the same home path without a Store.
fn no_direct_store(refusal: &layerfs_protocol::sdk::SdkRefusal) -> bool {
    refusal.code == "Unsupported" && refusal.message.contains("does not carry SQLite locks")
}

/// A home whose Store `shop` holds the live project `app`, and the
/// `OpenArgs` (with the Store record) that reach it. `None` when this
/// filesystem cannot hold a directly opened Store.
fn shop(tag: &str) -> Option<(PathBuf, OpenArgs, LayerStackId)> {
    let home = tempdir(tag);
    match create(&home, &StoreName::parse("shop").unwrap(), None) {
        Ok(_) => {}
        Err(refusal) if no_direct_store(&refusal) => {
            eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store: {refusal:?}");
            let _ = std::fs::remove_dir_all(&home);
            return None;
        }
        Err(refusal) => panic!("store.create: {refusal:?}"),
    }
    let source = plaindir(tag);
    std::fs::write(source.join("a.txt"), b"a\n").unwrap();
    add_project(&ProjectAdd {
        home: home.clone(),
        store: StoreName::parse("shop").unwrap(),
        name: "app".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    let record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    let open = OpenArgs {
        home: Some(home.clone()),
        store: Some("shop".to_owned()),
        project: Some("app".to_owned()),
        store_path: Some(paths::store_file(&home, "shop").display().to_string()),
        store_record: Some(record.to_record().clone()),
        postgresql: None,
    };
    let stack = with_service(&open, |service| {
        Ok(lookup::project(&service.store, "app").unwrap().id)
    })
    .unwrap();
    Some((home, open, stack))
}

struct LocalUsers;

impl StoreUsers for LocalUsers {
    fn related(&self) -> Related {
        LEASES
    }

    fn machine_state(&self, _: &Path, _: &str) -> Result<State, SdkRefusal> {
        unreachable!()
    }

    fn sandboxes_on(&self, _: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
        unreachable!()
    }

    fn store_idle_on(&self, _: &Path, _: &str, _: &str) -> Result<(), SdkRefusal> {
        unreachable!()
    }

    fn nameless_fix(&self, _: &Path, _: &str, _: SdkRefusal) -> SdkRefusal {
        unreachable!()
    }
}

/// `project.delete shop/app` through the control-layer home path; the
/// Sandbox check is a no-op here (that check has its own inventory test).
fn remove(home: &Path) -> Result<SdkValue, SdkRefusal> {
    let pin = begin(home, "shop", "app", DELETE, "mark")?.expect("project or retry");
    let result = delete(
        home,
        &pin,
        &ProjectRef::parse("shop/app").unwrap(),
        LocalUsers.related(),
    );
    if let Some(owner) = pin.claim() {
        if !matches!(&result, Ok(value) if value.get_bool("home_entry_removed")) {
            owner.finish(home, "shop", "app", None)?;
        }
    }
    result
}

/// The live intents at the project scope.
fn intents(open: &OpenArgs, stack: LayerStackId) -> Vec<GcIntent> {
    with_service(open, |service| {
        Ok(service
            .store
            .history()
            .gc_intents(GcScopeKind::Project, stack.as_slice())
            .unwrap())
    })
    .unwrap()
}

/// Registers a live mount of the project's `main` Branch, as a Workspace
/// bind does before it demands the root.
fn mount_main(open: &OpenArgs, stack: LayerStackId, op: [u8; 16]) {
    // `lookup::branch` refuses `main` by design; the snapshot lookup names it
    let branch = with_service(open, |service| {
        let project = HistoryName::new("app").unwrap();
        let main = HistoryName::new("main").unwrap();
        match service
            .store
            .published(|history| history.branch_snapshot_named(&project, &main))
            .unwrap()
        {
            NamedSnapshot::Found(snapshot) => Ok(snapshot.branch.id),
            other => panic!("no main Branch: {other:?}"),
        }
    })
    .unwrap();
    let intent = GcIntent::shared(
        op,
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("app"), Some("main"))
    .placed(Some([9; 32]), Some("sandbox-9"), Some("machine-9"));
    with_service(open, |service| {
        service.store.history().gc_register(&intent).unwrap();
        Ok(())
    })
    .unwrap();
}

fn release(open: &OpenArgs, op: [u8; 16]) {
    with_service(open, |service| {
        service.store.history().gc_release(&op).unwrap();
        Ok(())
    })
    .unwrap();
}

/// `branch_named` resolves `main` to the Branch `add_project` recorded, and
/// the listing names that same Branch: the main mount scope is a real Branch,
/// not the stack line's null id.
#[test]
fn main_resolves_to_the_branch_add_project_recorded() {
    let Some((home, open, _stack)) = shop("main-named") else {
        return;
    };
    // The oracle `mount_main` uses: `lookup::branch` refuses `main` by design,
    // so the snapshot lookup names it.
    let recorded = with_service(&open, |service| {
        let project = HistoryName::new("app").unwrap();
        let main = HistoryName::new("main").unwrap();
        Ok(
            match service
                .store
                .published(|history| history.branch_snapshot_named(&project, &main))
                .unwrap()
            {
                NamedSnapshot::Found(snapshot) => snapshot.branch.id,
                other => panic!("no main Branch: {other:?}"),
            },
        )
    })
    .unwrap();
    assert_eq!(branch_named(&open, "app", "main").unwrap(), recorded);

    let asked = SdkValue::map([
        ("project", SdkValue::text("app")),
        ("name", SdkValue::text("main")),
    ]);
    let listed = with_service(&open, |_| {
        layerfs_store::admin::open::service::call("branch.list", &open, asked)
    })
    .unwrap();
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("no items: {listed:?}");
    };
    assert_eq!(items.len(), 1, "{listed:?}");
    assert_eq!(items[0].get_text("branch"), Some("main"));
    let wanted = recorded.to_string();
    assert_eq!(items[0].get_text("id"), Some(wanted.as_str()), "{listed:?}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_live_mount_refuses_the_delete_after_the_sidecar_and_leaves_no_intent() {
    let Some((home, open, stack)) = shop("mount") else {
        return;
    };
    mount_main(&open, stack, [9; 16]);
    assert!(intents(&open, stack).is_empty(), "no project-scope row yet");

    let refusal = remove(&home).expect_err("a live mount holds the project");
    assert_eq!(refusal.code, "MountsActive", "{refusal:?}");
    let SdkValue::List(holders) = refusal.detail.get("holders").expect("holders") else {
        panic!("{refusal:?}");
    };
    assert_eq!(holders[0].get_text("kind"), Some("mount"));
    assert_eq!(holders[0].get_text("sandbox"), Some("sandbox-9"));

    // A pending sidecar names the identity, but no marker and no leaked
    // admission intent.
    let pending = Intent::read(&home, "shop", "app")
        .unwrap()
        .expect("the pending sidecar precedes the admission");
    assert_eq!(
        pending.state,
        layerfs_store::data::project::delete::run::IntentState::Pending
    );
    assert!(pending.op.is_some());
    assert!(paths::project_dir(&home, "shop", "app").is_dir());
    assert!(
        intents(&open, stack).is_empty(),
        "the refused admission left no project-scope row"
    );
    with_service(&open, |service| {
        assert_eq!(
            lookup::project(&service.store, "app")
                .expect("still live")
                .id,
            stack
        );
        Ok(())
    })
    .unwrap();

    // The mount goes and the same home path retries the pending sidecar: it
    // writes the marker and settles, keeping the entry for the next call.
    release(&open, [9; 16]);
    let outcome = remove(&home).unwrap();
    assert_eq!(outcome.get_text("kind"), Some("Removed"));
    assert_eq!(outcome.get_text("project"), Some("shop/app"));
    assert!(
        !outcome.get_bool("home_entry_removed"),
        "a pending retry settles without finishing the entry"
    );
    assert!(paths::project_dir(&home, "shop", "app").is_dir());
    let settled = Intent::read(&home, "shop", "app")
        .unwrap()
        .expect("the sidecar is marked");
    assert_eq!(
        settled.state,
        layerfs_store::data::project::delete::run::IntentState::Marked
    );
    assert!(
        intents(&open, stack).is_empty(),
        "the admission was released"
    );

    // The marker is confirmed: the next call removes the entry and unlinks
    // the sidecar.
    let outcome = remove(&home).unwrap();
    assert!(outcome.get_bool("home_entry_removed"));
    assert!(!paths::project_dir(&home, "shop", "app").exists());
    assert_eq!(Intent::read(&home, "shop", "app").unwrap(), None);
    assert!(
        intents(&open, stack).is_empty(),
        "the admission was released"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn refused_pending_retry_preserves_the_uncertain_holder_and_receipt() {
    let Some((home, open, stack)) = shop("uncertain-retry") else {
        return;
    };
    mount_main(&open, stack, [8; 16]);
    remove(&home).unwrap_err();
    release(&open, [8; 16]);
    let saved = Intent::read(&home, "shop", "app").unwrap().unwrap();
    let op = saved.op.unwrap();
    let holder =
        layerfs_store_service::history::gc_admission::project_removal_at(stack, op, Some("app"));
    with_service(&open, |service| {
        service.store.history().gc_register(&holder).unwrap();
        Ok(())
    })
    .unwrap();
    let changed = rusqlite::Connection::open(paths::store_file(&home, "shop"))
        .unwrap()
        .execute(
            "UPDATE gc_intent SET state='uncertain', uncertain=1 WHERE op_id=?1",
            [op],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let before = intents(&open, stack);
    assert!(before[0].uncertain);
    assert_eq!(remove(&home).unwrap_err().code, "Conflict");
    assert_eq!(intents(&open, stack), before);
    assert_eq!(Intent::read(&home, "shop", "app").unwrap(), Some(saved));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_live_operation_at_the_project_scope_is_busy_and_keeps_the_pending_sidecar() {
    let Some((home, open, stack)) = shop("busy") else {
        return;
    };
    assert!(intents(&open, stack).is_empty());
    let holder = GcIntent::operation(
        [7; 16],
        GcIntentKind::Removal,
        GcScopeKind::Project,
        stack.as_slice(),
    )
    .named(Some("app"), None);
    with_service(&open, |service| {
        service.store.history().gc_register(&holder).unwrap();
        Ok(())
    })
    .unwrap();

    let refusal = remove(&home).expect_err("another removal holds the project");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    let pending = Intent::read(&home, "shop", "app")
        .unwrap()
        .expect("the pending sidecar stays");
    assert_eq!(
        pending.state,
        layerfs_store::data::project::delete::run::IntentState::Pending
    );
    assert!(pending.op.is_some());
    assert_eq!(intents(&open, stack).len(), 1, "only the test's own holder");
    assert_eq!(intents(&open, stack)[0].op_id, [7; 16]);

    // The operation ends; the pending retry redos the marker, keeps the
    // entry and releases its own admission.
    release(&open, [7; 16]);
    let outcome = remove(&home).unwrap();
    assert!(!outcome.get_bool("home_entry_removed"));
    assert!(paths::project_dir(&home, "shop", "app").is_dir());
    assert_eq!(
        Intent::read(&home, "shop", "app").unwrap().unwrap().state,
        layerfs_store::data::project::delete::run::IntentState::Marked
    );
    assert!(intents(&open, stack).is_empty());
    // The marker is confirmed: the next call finishes the entry.
    assert!(remove(&home).unwrap().get_bool("home_entry_removed"));
    assert_eq!(Intent::read(&home, "shop", "app").unwrap(), None);
    assert!(intents(&open, stack).is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_repair_guard_defers_worker_cleanup_after_the_marker_commits() {
    use layerfs_store::data::project::delete::worker::{delete_project, remove_project_entry};
    use layerfs_store::data::project::frame::{DeleteEntryFrame, DeleteFrame, DeleteReply};
    use layerfs_store::data::project::record::discovery;
    let Some((home, open, stack)) = shop("worker-cleanup") else {
        return;
    };
    let entry = paths::project_dir(&home, "shop", "app");
    let guard = discovery::guard(&entry).unwrap();
    let mut frame = DeleteFrame {
        generation: None,
        store: StoreName::parse("shop").unwrap(),
        project: Some("app".to_owned()),
        stack,
        deleted_ms: Some(42),
        op_id: None,
        pending_retry: None,
        can_defer_cleanup: true,
        store_record: open.store_record.clone(),
    };
    let reply = DeleteReply::decode(&delete_project(&home, &frame).unwrap()).unwrap();
    assert!(reply.cleanup_pending && entry.is_dir());
    assert_eq!(reply.deleted_ms, 42);
    with_service(&open, |service| {
        let marker = service.store.history().stack_deleted_ms(stack).unwrap();
        assert_eq!(marker, Some(42));
        Ok(())
    })
    .unwrap();
    frame.can_defer_cleanup = false;
    let error = delete_project(&home, &frame).unwrap_err();
    assert_eq!(error.code, "Unknown");
    assert!(error.message.contains("committed"));
    drop(guard);

    // A home lock failure after the marker is just as recoverable. Force
    // open() to fail rather than waiting for the full home lock deadline.
    let lock = home.join("layerfs.lock");
    let saved = home.join("held-lock");
    std::fs::rename(&lock, &saved).unwrap();
    std::fs::create_dir(&lock).unwrap();
    frame.can_defer_cleanup = true;
    let retry = DeleteReply::decode(&delete_project(&home, &frame).unwrap()).unwrap();
    assert!(retry.cleanup_pending && entry.is_dir());
    assert_eq!(retry.retired, Some(true));
    assert_eq!(retry.deleted_ms, 42);
    std::fs::remove_dir(&lock).unwrap();
    std::fs::rename(saved, lock).unwrap();
    let finish = DeleteEntryFrame {
        store: frame.store,
        project: frame.project,
        stack,
    };
    remove_project_entry(&home, &finish).unwrap();
    assert!(!entry.exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_dropped_worker_cannot_mark_even_when_the_receipt_is_readmitted() {
    use layerfs_store::data::project::delete::worker::delete_project;
    use layerfs_store::data::project::frame::DeleteFrame;
    let Some((home, open, stack)) = shop("dropped-marker") else {
        return;
    };
    let request = DeleteAdmitFrame {
        fenced: true,
        store: StoreName::parse("shop").unwrap(),
        stack,
        op: [17; 16],
        project: Some("app".to_owned()),
        store_record: open.store_record.clone(),
    };
    let register = || {
        admit_project(&home, &request)
            .unwrap()
            .get_int("generation")
            .unwrap()
    };
    let first = register();
    let mut marker = DeleteFrame {
        generation: Some(first),
        store: request.store.clone(),
        stack,
        project: request.project.clone(),
        op_id: Some(request.op),
        pending_retry: Some(false),
        can_defer_cleanup: true,
        deleted_ms: Some(42),
        store_record: request.store_record.clone(),
    };
    let held = intents(&open, stack);
    with_service(&open, |service| {
        assert!(service
            .store
            .history()
            .gc_drop_holder(&held[0], true)
            .unwrap());
        Ok(())
    })
    .unwrap();
    assert_eq!(delete_project(&home, &marker).unwrap_err().code, "Conflict");
    let second = register();
    assert_ne!(first, second);
    assert_eq!(delete_project(&home, &marker).unwrap_err().code, "Conflict");
    use layerfs_store::data::project::delete::worker::release_project;
    use layerfs_store::data::project::frame::DeleteReleaseFrame;
    let mut release = DeleteReleaseFrame {
        generation: Some(first),
        store: request.store.clone(),
        op: request.op,
        store_record: request.store_record.clone(),
    };
    for generation in [Some(first), None] {
        release.generation = generation;
        let delayed = DeleteReleaseFrame::decode(&release.encode()).unwrap();
        release_project(&home, &delayed).unwrap();
        assert_eq!(intents(&open, stack)[0].generation, second);
    }
    marker.generation = Some(second);
    assert_eq!(
        delete_project(&home, &marker)
            .unwrap()
            .get_int("deleted_ms"),
        Some(42)
    );
    release.generation = Some(second);
    release_project(&home, &release).unwrap();
    assert!(intents(&open, stack).is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn an_unnamed_admission_names_the_project_for_a_later_refusal() {
    let Some((home, open, stack)) = shop("unnamed-admit") else {
        return;
    };
    // A `project.delete.admit` from a caller that does not send the name (an
    // older control, or one that only knows the Stack): the worker fills the
    // name from the Stack record, so the stored row still names the project.
    let frame = DeleteAdmitFrame {
        fenced: false,
        store: StoreName::parse("shop").unwrap(),
        stack,
        op: [7; 16],
        project: None,
        store_record: open.store_record.clone(),
    };
    let mut wrong = frame.clone();
    wrong.project = Some("other".to_owned());
    assert_eq!(admit_project(&home, &wrong).unwrap_err().code, "Unresolved");
    assert!(intents(&open, stack).is_empty());
    let answer = admit_project(&home, &frame).unwrap();
    // Previous callers read only kind and stack_id. A current caller also
    // checks the live name before sending its marker.
    assert_eq!(answer.get_text("kind"), Some("Admitted"), "{answer:?}");
    let id = layerfs_protocol::sdk::hex(stack.as_slice());
    assert_eq!(answer.get_text("stack_id"), Some(id.as_str()));
    assert_eq!(answer.get_text("project"), Some("app"));
    let held = intents(&open, stack);
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0].project.as_deref(),
        Some("app"),
        "an unnamed caller still names the row from the Stack record"
    );

    // A later `project.delete` meets that live row: the `Busy` detail names
    // the project, never the hex LayerStack id.
    let refusal = remove(&home).expect_err("the live admission holds the project");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    let entity = refusal.detail.get("entity").expect("entity");
    assert_eq!(entity.get_text("kind"), Some("project"));
    assert_eq!(entity.get_text("name"), Some("app"), "{refusal:?}");
    assert_eq!(intents(&open, stack).len(), 1, "only the test's own holder");
    release(&open, [7; 16]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn killed_after_marker_reuses_pending_admission_and_finishes_once() {
    use layerfs_store::data::project::delete::run::IntentState;
    use layerfs_store_service::history::gc_admission::project_removal_at;
    use layerfs_store_service::history::project_delete::{delete_stack_with, Deletion};
    use nix::sys::signal::{raise, Signal};
    use std::os::unix::process::ExitStatusExt;

    const CHILD: &str = "LAYERFS_TEST_DELETE_MARKER_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let home = std::env::current_dir().unwrap();
        let saved = Intent::read(&home, "shop", "app").unwrap().unwrap();
        let record = StoreRecord::read(&home, "shop").unwrap().unwrap();
        let open = OpenArgs::of_record(&home, "shop", &record).unwrap();
        let row = project_removal_at(saved.stack, saved.op.unwrap(), Some("app"));
        with_service(&open, |service| {
            let (label, _) = service
                .store
                .history()
                .gc_register_writer(row, None)
                .unwrap();
            let result = delete_stack_with(
                &service.store,
                saved.stack,
                saved.deleted_ms,
                Some("app"),
                Some(label),
            )?;
            assert!(matches!(result, Deletion::Marked { .. }));
            raise(Signal::SIGKILL).unwrap();
            Ok(())
        })
        .unwrap();
        panic!("child returned from marker");
    }

    let Some((home, open, stack)) = shop("killed-marker") else {
        return;
    };
    let saved = Intent {
        store: "shop".to_owned(),
        project: "app".to_owned(),
        stack,
        deleted_ms: 123,
        attempt_ms: 120,
        state: IntentState::Pending,
        op: Some([17; 16]),
    };
    Intent::write(&home, &saved).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "delete_store::killed_after_marker_reuses_pending_admission_and_finishes_once",
        ])
        .current_dir(&home)
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
    assert_eq!(Intent::read(&home, "shop", "app").unwrap(), Some(saved));
    assert_eq!(intents(&open, stack).len(), 1);
    let result = remove(&home).unwrap();
    assert!(result.get_bool("home_entry_removed"));
    assert_eq!(result.get_int("deleted_ms"), Some(123));
    assert!(intents(&open, stack).is_empty());
    assert_eq!(Intent::read(&home, "shop", "app").unwrap(), None);
    assert!(begin(&home, "shop", "app", DELETE, "mark")
        .unwrap()
        .is_none());
    let mut sink = |_| {};
    let refusal = with_users::delete(
        &home,
        &mut Events::new(&mut sink),
        &ProjectRef::parse("shop/app").unwrap(),
        &LocalUsers,
    )
    .unwrap_err();
    assert_eq!(refusal.code, "NoSuchProject");
    assert!(intents(&open, stack).is_empty());
    let _ = std::fs::remove_dir_all(&home);
}
