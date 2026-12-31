//! Acceptance checks for broken Workspace isolation, resource release, and
//! `doctor` `store_custody_uncertain` exemption on `layerfs-daemon::Service`.
#[allow(dead_code)]
#[path = "support/install/control_fixture.rs"]
mod fixture;
#[path = "support/gate/held_writer.rs"]
mod held_writer;
#[allow(dead_code)]
#[path = "support/installed_store.rs"]
mod installed;
#[path = "../../layerfs-store-service/tests/support/reclaim_pin.rs"]
mod reclaim_pin;
#[allow(dead_code)]
#[path = "support/install/host.rs"]
mod support;

use layerfs_daemon::workspace::{Failure, Service};
#[cfg(target_os = "linux")]
use layerfs_daemon::workspace::{KernelConfig, KernelServing};
use layerfs_daemon::{Owner, OwnerConfig, ServiceClass};
use layerfs_history::records::GcScopeKind;
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_overlay::{OverlayError, ProfileConfig};
use layerfs_protocol::daemon::{
    CommitControl, ControlCode, Reply, Request, StoreSession, WorkspaceToken,
};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::{lookup, methods, StoreService};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::io::{Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn bound_token(reply: &Reply) -> WorkspaceToken {
    match reply {
        Reply::Mounted { token, .. } => *token,
        other => panic!("expected Reply::Mounted, got {other:?}"),
    }
}

fn assert_broken_kernel_refusal(
    result: Result<layerfs_daemon::workspace::Success, Failure>,
    expected_substr: &str,
    op: &str,
) {
    match result {
        Err(Failure::Kernel(refusal)) => {
            assert_eq!(refusal.code, ControlCode::Failed, "{op}: {refusal:?}");
            assert_eq!(refusal.phase, "workspace:broken", "{op}: {refusal:?}");
            assert!(
                refusal.detail.contains(expected_substr),
                "{op}: expected cause containing {expected_substr:?}, got {:?}",
                refusal.detail
            );
        }
        other => panic!("{op}: expected Failure::Kernel(workspace:broken), got {other:?}"),
    }
}

fn sdk_call(service: &Service, method: &str, args: SdkValue) -> SdkValue {
    match service
        .execute_control(&Request::Sdk(SdkCall {
            method: method.to_owned(),
            args,
        }))
        .unwrap()
        .reply
    {
        Reply::Sdk(value) => value,
        other => panic!("{method}: expected Reply::Sdk, got {other:?}"),
    }
}

fn open_fds_referencing(file_name: &str) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut found = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
            for entry in entries.flatten() {
                if let Ok(target) = std::fs::read_link(entry.path()) {
                    let text = target.to_string_lossy();
                    if text.contains(file_name) {
                        found.push(text.into_owned());
                    }
                }
            }
        }
        found
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file_name;
        Vec::new()
    }
}

fn wait_until(what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::yield_now();
    }
}

fn assert_file_read_ok(store_path: &Path, project: &str) {
    let parent = store_path.parent().unwrap();
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store_service = StoreService::open_direct(
        store_path,
        b"kernel-install",
        [53; 32],
        &parent.join("store-file-call.sqlite"),
    )
    .unwrap();
    let answer = methods::call(
        &store_service,
        &SdkCall {
            method: "file.read".into(),
            args: SdkValue::map([
                ("project", SdkValue::text(project)),
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/file")),
                ("binary", SdkValue::Bool(true)),
            ]),
        },
    )
    .expect("Store file.read call must succeed beside a broken Workspace");
    assert_eq!(answer.get_text("kind"), Some("ok"), "{answer:?}");
    assert!(
        answer.get_int("size").is_some_and(|n| n > 0),
        "expected non-empty file size from file.read: {answer:?}"
    );
}

fn write_blob(
    service: &Service,
    token: WorkspaceToken,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    static NEXT_SRC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(500);
    let op = service.operation(token).map_err(|e| format!("{e:?}"))?;
    let route = op.workspace().route();
    let source = op
        .overlay()
        .acquire_base_source(
            route,
            NEXT_SRC.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
        .map_err(|e| format!("{e:?}"))?;
    let view = op
        .workspace()
        .view_for_source(source)
        .map_err(|e| format!("{e:?}"))?;
    let root = view.root_serial();
    let created = op
        .workspace()
        .mutate(
            op.overlay(),
            op.ports(),
            &view,
            Operation::Create {
                parent: root,
                name: layerfs_content::filesystem::PathName::new(name).unwrap(),
                mode: 0o644,
            },
            Time {
                seconds: 123,
                nanoseconds: 0,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
    let (pub1, serial) = match created {
        Outcome::Applied {
            publication,
            stat: Some(stat),
        } => (publication, stat.serial),
        other => return Err(format!("{other:?}")),
    };
    op.overlay()
        .reply_attempted(pub1)
        .map_err(|e| format!("{e:?}"))?;
    let written = op
        .workspace()
        .mutate(
            op.overlay(),
            op.ports(),
            &view,
            Operation::Write {
                serial,
                position: Position::At(0),
                data: bytes.to_vec().into(),
            },
            Time {
                seconds: 123,
                nanoseconds: 0,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
    if let Outcome::Applied { publication, .. } = written {
        op.overlay()
            .reply_attempted(publication)
            .map_err(|e| format!("{e:?}"))?;
    }
    drop(view);
    op.overlay()
        .release_base_source(route, source)
        .map_err(|e| format!("{e:?}"))?;
    Ok(())
}

#[test]
fn single_broken_workspace_isolates_peers_new_mounts_and_store_file_calls() {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut f = fixture::Fixture::new("broken-isolation");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    #[cfg(target_os = "linux")]
    {
        let mounts = f.host.directory.join("mounts");
        std::fs::create_dir_all(&mounts).unwrap();
        let identity = std::fs::metadata(&mounts).unwrap();
        let kernel = Arc::new(
            KernelServing::start(KernelConfig {
                mounts,
                owner_uid: identity.uid(),
                owner_gid: identity.gid(),
                command_uid: 65534,
                command_gid: 65534,
                ready_wait: Duration::from_secs(5),
                drain_wait: Duration::from_secs(5),
                control: layerfs_fuse::mount::CONTROL.into(),
                mounting: layerfs_fuse::mount::Mounting::Direct,
            })
            .unwrap(),
        );
        f.service = Arc::new(Service::with_kernel(
            f.installed.opened.store.clone(),
            &f.owner,
            kernel,
        ));
    }

    let ws_a_id = WorkspaceId::from_authority([0x61; 32]).unwrap();
    let ws_b_id = WorkspaceId::from_authority([0x62; 32]).unwrap();
    let ws_c_id = WorkspaceId::from_authority([0x63; 32]).unwrap();

    let token_a = bound_token(
        &f.service
            .execute_control(&Request::Mount {
                workspace: ws_a_id,
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply,
    );
    let token_b = bound_token(
        &f.service
            .execute_control(&Request::Mount {
                workspace: ws_b_id,
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply,
    );

    // Break Workspace A with a panic and trigger a follow-up failure to verify
    // the first cause is preserved.
    let op_a = f.service.operation(token_a).unwrap();
    let route_a = op_a.workspace().route();
    let _ = op_a
        .overlay()
        .call(
            route_a,
            ServiceClass::General,
            None,
            |_| -> Result<(), OverlayError> { panic!("first-isolation-panic") },
        )
        .expect_err("panicking owner job fails");
    let _ = op_a
        .overlay()
        .call(
            route_a,
            ServiceClass::General,
            None,
            |_| -> Result<(), OverlayError> { panic!("second-panic-must-not-overwrite") },
        )
        .expect_err("subsequent job on broken Workspace is refused");
    drop(op_a);

    // Ordinary operations on broken Workspace A are uniformly refused with workspace:broken.
    assert_broken_kernel_refusal(
        f.service.execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_a,
                force: false,
                message: None,
                expected: None,
            },
            None,
        )),
        "first-isolation-panic",
        "commit broken A",
    );
    // A Mount of A's id, which would attach it again, is refused; the rows
    // below still name the first cause.
    assert!(matches!(
        f.service.execute_control(&Request::Mount {
            workspace: ws_a_id,
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        }),
        Err(Failure::Rejected(ControlCode::Busy, _))
    ));

    // Peer Workspace B still writes and commits cleanly.
    fixture::write(&f.service, token_b, 0x77);
    let committed_b = f
        .service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_b,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .expect("peer Workspace B Commit must succeed");
    assert!(
        matches!(
            committed_b.reply,
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            }
        ),
        "unexpected peer Commit reply: {:?}",
        committed_b.reply
    );

    // New mount C on the same daemon succeeds (no mount:debt), writes, and commits.
    let token_c = bound_token(
        &f.service
            .execute_control(&Request::Mount {
                workspace: ws_c_id,
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .expect("new Mount beside broken Workspace must succeed without mount:debt")
            .reply,
    );
    fixture::write(&f.service, token_c, 0x88);
    let committed_c = f
        .service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_c,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .expect("new Workspace C Commit must succeed");
    assert!(
        matches!(
            committed_c.reply,
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            }
        ),
        "unexpected new Workspace Commit reply: {:?}",
        committed_c.reply
    );

    // Store file call succeeds beside the broken Workspace.
    assert_file_read_ok(Path::new(&f.host.project.manifest.locator), "project");

    // Daemon projections: list_workspaces, doctor_workspaces, and list_changed.
    let hex_a = lookup::hex(&ws_a_id.to_bytes());
    let hex_b = lookup::hex(&ws_b_id.to_bytes());

    let listed = sdk_call(
        &f.service,
        "sandbox.list_workspaces",
        SdkValue::map([
            ("project", SdkValue::text("project")),
            ("history", SdkValue::Bool(false)),
        ]),
    );
    let SdkValue::List(ws_rows) = listed.get("workspaces").expect("workspaces list") else {
        panic!("unexpected list_workspaces: {listed:?}");
    };
    let row_a = ws_rows
        .iter()
        .find(|r| r.get_text("workspace") == Some(hex_a.as_str()))
        .expect("row A");
    assert_eq!(
        row_a.get("broken"),
        Some(&SdkValue::Bool(true)),
        "{row_a:?}"
    );
    assert!(
        row_a
            .get_text("brokenCause")
            .is_some_and(|c| c.contains("first-isolation-panic")),
        "{row_a:?}"
    );
    assert_eq!(row_a.get("mountStopped"), None, "{row_a:?}");
    let row_b = ws_rows
        .iter()
        .find(|r| r.get_text("workspace") == Some(hex_b.as_str()))
        .expect("row B");
    assert_eq!(row_b.get("broken"), None, "{row_b:?}");
    assert_eq!(row_b.get("mountStopped"), None, "{row_b:?}");

    let doctor = sdk_call(
        &f.service,
        "sandbox.doctor_workspaces",
        SdkValue::map([("offset", SdkValue::Int(0))]),
    );
    let SdkValue::List(doc_rows) = doctor.get("workspaces").expect("doctor rows") else {
        panic!("unexpected doctor_workspaces: {doctor:?}");
    };
    let doc_a = doc_rows
        .iter()
        .find(|r| r.get_text("workspace") == Some(hex_a.as_str()))
        .expect("doctor row A");
    assert!(
        doc_a
            .get_text("broken")
            .is_some_and(|c| c.contains("first-isolation-panic")),
        "{doc_a:?}"
    );
    assert_eq!(doc_a.get("stopped"), None, "{doc_a:?}");
    let doc_b = doc_rows
        .iter()
        .find(|r| r.get_text("workspace") == Some(hex_b.as_str()))
        .expect("doctor row B");
    assert_eq!(doc_b.get("broken"), Some(&SdkValue::Null), "{doc_b:?}");

    // In their mounts: A answers an error, and B its own bytes.
    #[cfg(target_os = "linux")]
    {
        let read = |token: WorkspaceToken| {
            let mounts = f.host.directory.join("mounts");
            std::fs::read(mounts.join(token.namespace.to_string()).join("file"))
        };
        assert_eq!(read(token_a).unwrap_err().raw_os_error(), Some(5), "EIO");
        assert_eq!(read(token_b).unwrap()[0], 0x77);
    }

    for token in [token_a, token_b, token_c] {
        f.service.unmount(token).unwrap();
    }
    f.cleanup();
}

#[test]
fn non_space_maintenance_failure_breaks_only_that_workspace_without_mount_debt() {
    let base = installed::Fixture::built("broken-maint-no-debt", |source| {
        std::fs::write(source.join("file"), b"initial\n").unwrap();
        1
    });
    let opened = open_store_observed(
        base.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        8 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &base.directory.join("overlay.sqlite"),
        ProfileConfig {
            max_pages: Some(600),
            ..ProfileConfig::default()
        },
        OwnerConfig { namespaces: 4 },
    )
    .unwrap();
    let service = Arc::new(Service::new(opened.store.clone(), &owner));

    let ws_a = WorkspaceId::from_authority([0x71; 32]).unwrap();
    let ws_b = WorkspaceId::from_authority([0x72; 32]).unwrap();
    let token_a = bound_token(
        &service
            .execute_control(&Request::Mount {
                workspace: ws_a,
                target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply,
    );

    // Trigger a non-NoSpace maintenance failure during fold-back: write data,
    // capture, fill the quota-limited overlay so fold-back hits SQLITE_FULL,
    // and hard-link the overlay file so allocation.state() fails Uncertain.
    let op_a = service.operation(token_a).unwrap();
    let route_a = op_a.workspace().route();
    drop(op_a);
    for idx in 0..8 {
        write_blob(&service, token_a, &format!("cap-{idx}"), &[0x31; 32 << 10]).unwrap();
    }
    // A third Workspace keeps the reclaim thread from the fold until the
    // overlay file has its second name.
    let token_pin = bound_token(
        &service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([0x73; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply,
    );
    let route_pin = service.operation(token_pin).unwrap().workspace().route();
    let pin = reclaim_pin::ReclaimPin::hold(&owner.client(), route_pin);
    let capture = owner.client().capture(route_a).unwrap();
    let mut filled = 0;
    while write_blob(
        &service,
        token_a,
        &format!("fill-{filled}"),
        &[0x33; 64 << 10],
    )
    .is_ok()
    {
        filled += 1;
        assert!(filled < 500, "quota must fill overlay");
    }
    while write_blob(
        &service,
        token_a,
        &format!("small-{filled}"),
        &[0x34; 4 << 10],
    )
    .is_ok()
    {
        filled += 1;
        assert!(filled < 1_000, "quota must fill overlay");
    }
    owner.client().resolve_failed(route_a, capture).unwrap();
    let overlay_a = base.directory.join(format!("{}.sqlite", token_a.namespace));
    let hardlink_a = overlay_a.with_extension("extra-link");
    std::fs::hard_link(&overlay_a, &hardlink_a).unwrap();
    pin.release();
    service.unmount(token_pin).unwrap();
    owner.client().reclaim(route_a).unwrap();

    wait_until("non-space maintenance failure", || {
        match owner.client().maintenance_failure() {
            Err(_) | Ok(Some(_)) => true,
            Ok(None) => false,
        }
    });
    std::fs::remove_file(&hardlink_a).unwrap();

    // Mounting a fresh Workspace B must NOT fail with mount:debt.
    let token_b = bound_token(
        &service
            .execute_control(&Request::Mount {
                workspace: ws_b,
                target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .expect("Mount must not be blocked by mount:debt after peer maintenance failure")
            .reply,
    );
    fixture::write(&service, token_b, 0x32);
    let committed_b = service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_b,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .expect("peer Commit must succeed");
    assert!(matches!(
        committed_b.reply,
        Reply::Committed {
            merged: None,
            folded: false,
            ..
        }
    ));

    // A broken Workspace refuses Commit.
    assert_broken_kernel_refusal(
        service.execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_a,
                force: false,
                message: None,
                expected: None,
            },
            None,
        )),
        "",
        "commit after non-space maintenance failure",
    );

    // Unmount ends Workspace A cleanly and removes its overlay file.
    let ended_a = service
        .unmount(token_a)
        .expect("unmount must end broken Workspace after maintenance failure");
    assert_eq!(
        ended_a.reply,
        Reply::Unmounted(token_a, layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    drop(ended_a);
    assert!(
        !overlay_a.exists(),
        "overlay file of broken Workspace A must be deleted"
    );

    service.unmount(token_b).unwrap();
    drop(service);
    owner.stop().unwrap();
    drop(opened);
    base.cleanup();
}

#[test]
fn unmount_ends_broken_workspace_and_releases_all_resources() {
    let base = installed::Fixture::built("broken-release-all", |source| {
        std::fs::write(source.join("file"), b"initial\n").unwrap();
        1
    });
    // Capacity 1 for both Store readers and overlay namespaces so any leaked
    // slot or reader blocks immediate remount.
    let opened = open_store_observed(
        base.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        1,
        8 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &base.directory.join("overlay.sqlite"),
        ProfileConfig::default(),
        OwnerConfig { namespaces: 1 },
    )
    .unwrap();
    let service = Arc::new(Service::new(opened.store.clone(), &owner));

    // Case 1: unmount ends a panicked Workspace, closes DB (0 leaked fds),
    // deletes overlay file, clears gc_intent, releases Store reader and 1/1 slot.
    let ws_a = WorkspaceId::from_authority([0x81; 32]).unwrap();
    let bound_a = service
        .execute_control(&Request::Mount {
            workspace: ws_a,
            target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap();
    let token_a = bound_token(&bound_a.reply);
    drop(bound_a);
    let overlay_a = base.directory.join(format!("{}.sqlite", token_a.namespace));
    assert!(overlay_a.is_file());
    assert_eq!(
        opened
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, base.branch.as_slice())
            .unwrap()
            .len(),
        1
    );

    let op_a = service.operation(token_a).unwrap();
    let route_a = op_a.workspace().route();
    let _ = op_a
        .overlay()
        .call(
            route_a,
            ServiceClass::General,
            None,
            |_| -> Result<(), OverlayError> { panic!("panic-before-discard") },
        )
        .expect_err("panicking job fails");
    drop(op_a);

    let discarded = service
        .unmount(token_a)
        .expect("unmount must end panicked Workspace");
    assert_eq!(
        discarded.reply,
        Reply::Unmounted(token_a, layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    drop(discarded);

    assert!(
        !overlay_a.exists(),
        "overlay file must be deleted after unmount"
    );
    let leaked_fds = open_fds_referencing(&overlay_a.to_string_lossy());
    assert!(
        leaked_fds.is_empty(),
        "overlay DB fd leaked after panic + unmount: {leaked_fds:?}"
    );
    assert!(owner
        .client()
        .observe_cleanup(None, token_a.namespace, token_a.workspace.to_bytes())
        .unwrap());
    assert!(
        opened
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, base.branch.as_slice())
            .unwrap()
            .is_empty(),
        "gc_intent must be cleared after unmount"
    );
    assert_eq!(service.workspaces(), Some(0));
    opened
        .store
        .mount_reader(ws_a)
        .expect("Store reader for broken Workspace must have been released");
    opened.store.close_reader(ws_a).unwrap();

    // Immediate remount on the same 1-slot Store/Branch succeeds.
    let ws_b = WorkspaceId::from_authority([0x82; 32]).unwrap();
    let bound_b = service
        .execute_control(&Request::Mount {
            workspace: ws_b,
            target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .expect("immediate remount on same 1-slot Store/Branch after unmount must succeed");
    let token_b = bound_token(&bound_b.reply);
    drop(bound_b);
    fixture::write(&service, token_b, 0x44);

    // Case 2: Overlay corruption encountered during Commit leaves Activity::Uncertain + broken.
    // doctor store_custody_uncertain must exempt broken (StoreSession::Open), and
    // Unmount must still end it and release every resource.
    for idx in 0..24 {
        write_blob(
            &service,
            token_b,
            &format!("blob-{idx}"),
            &[0x44; 256 << 10],
        )
        .unwrap();
    }
    let overlay_b = base.directory.join(format!("{}.sqlite", token_b.namespace));
    let size = std::fs::metadata(&overlay_b).unwrap().len() as usize;
    assert!(size > 4096, "overlay DB must exceed one page: {size}");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&overlay_b)
            .unwrap();
        f.seek(SeekFrom::Start(4096)).unwrap();
        f.write_all(&vec![0xA5; size - 4096]).unwrap();
        f.flush().unwrap();
    }
    let commit_err = service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_b,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .expect_err("Commit on corrupted overlay must fail");
    drop(commit_err);

    assert_eq!(
        service.store_session(),
        StoreSession::Open,
        "doctor store_custody_uncertain must exempt broken Workspaces"
    );

    // Refuse GC intent release once. Losing a close race must not turn
    // an earlier unknown Commit into an ordinary idle close on retry.
    let writer = held_writer::HeldWriter::acquire(&base.config.path);
    let failed = service.unmount(token_b).unwrap_err();
    // This is now a release-only retry. The old generation must remain
    // closed to operations even though its namespace has not yet retired.
    assert!(service.operation(token_b).is_err());
    assert!(overlay_b.exists());
    writer.release();
    assert!(matches!(failed, Failure::Custody(ref refusal) if refusal.phase == "force:close"));

    let resumed = service
        .execute_control(&Request::ResumeRelease(token_b))
        .expect("resume only the refused release");
    assert_eq!(
        resumed.reply,
        Reply::UnmountPending(token_b, layerfs_protocol::daemon::CommitKnowledge::Unknown)
    );
    wait_until("broken binding and its last overlay pin retired", || {
        service.workspaces() == Some(0)
            && !overlay_b.exists()
            && owner
                .client()
                .observe_cleanup(None, token_b.namespace, token_b.workspace.to_bytes())
                .unwrap()
    });
    assert!(
        !overlay_b.exists(),
        "overlay file must be deleted after unmount"
    );
    let leaked_fds_b = open_fds_referencing(&overlay_b.to_string_lossy());
    assert!(
        leaked_fds_b.is_empty(),
        "overlay DB fd leaked after unmount: {leaked_fds_b:?}"
    );
    assert!(
        opened
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, base.branch.as_slice())
            .unwrap()
            .is_empty(),
        "gc_intent must be cleared after unmount"
    );
    assert_eq!(service.workspaces(), Some(0));
    opened
        .store
        .mount_reader(ws_b)
        .expect("Store reader for broken Workspace must have been released after unmount");
    opened.store.close_reader(ws_b).unwrap();

    // Immediate remount on the same 1-slot Store/Branch succeeds and commits cleanly.
    let ws_c = WorkspaceId::from_authority([0x83; 32]).unwrap();
    let token_c = bound_token(
        &service
            .execute_control(&Request::Mount {
                workspace: ws_c,
                target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .expect("immediate remount on same 1-slot Store/Branch after unmount must succeed")
            .reply,
    );
    fixture::write(&service, token_c, 0x55);
    let committed_c = service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: token_c,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .expect("Commit on remounted Workspace must succeed");
    assert!(matches!(
        committed_c.reply,
        Reply::Committed {
            merged: None,
            folded: false,
            ..
        }
    ));
    let writer = held_writer::HeldWriter::acquire(&base.config.path);
    let call = |request| service.execute_control(&request).map(|done| done.reply);
    assert!(call(Request::ResumeRelease(token_c)).is_err());
    assert_eq!(
        call(Request::RevokeForUnmount(token_c)).unwrap(),
        Reply::Revoked(token_c, 1)
    );
    let receipt = call(Request::DetachRevoked(token_c, 1)).unwrap();
    assert!(matches!(receipt, Reply::UnmountPending(..)));
    wait_until("definite Store release refusal", || {
        matches!(call(Request::Status(token_c)), Ok(Reply::Status(status))
            if status.broken.as_deref() == Some(layerfs_protocol::daemon::RELEASE_PENDING))
    });
    writer.release();
    assert!(service.operation(token_c).is_err());
    assert_eq!(call(Request::ResumeRelease(token_c)).unwrap(), receipt);
    assert!(call(Request::ResumeRelease(token_c)).is_err());
    wait_until("release-only retry", || {
        service.workspaces() == Some(0)
            && owner
                .client()
                .observe_cleanup(None, token_c.namespace, token_c.workspace.to_bytes())
                .unwrap()
    });
    assert!(opened
        .store
        .history()
        .gc_intents(GcScopeKind::Branch, base.branch.as_slice())
        .unwrap()
        .is_empty());

    // Unsupported writeback Mount is refused before binding so no Store row
    // or Workspace entry is created even if the Store writer is held.
    let writer = held_writer::HeldWriter::acquire(&base.config.path);
    let reply = call(Request::Mount {
        workspace: WorkspaceId::from_authority([0x84; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions {
            writeback: true,
            ..Default::default()
        },
    })
    .unwrap();
    assert!(
        matches!(&reply, Reply::SdkRefused(refusal) if refusal.code == "Unsupported"
        && refusal.detail.get("released") == Some(&SdkValue::Bool(true))),
        "{reply:?}"
    );
    writer.release();
    assert_eq!(service.workspaces(), Some(0));
    assert!(opened
        .store
        .history()
        .gc_intents(GcScopeKind::Branch, base.branch.as_slice())
        .unwrap()
        .is_empty());

    drop(service);
    owner.stop().unwrap();
    drop(opened);
    base.cleanup();
}

/// One installed Store and an owner of `namespaces` overlay slots (`K`).
fn capacity_rig(
    label: &str,
    namespaces: usize,
) -> (
    installed::Fixture,
    layerfs_store_service::store::open::OpenedStore,
    Arc<Service>,
    Owner,
) {
    let base = installed::Fixture::built(label, |source| {
        std::fs::write(source.join("file"), b"initial\n").unwrap();
        1
    });
    let opened = open_store_observed(
        base.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        namespaces,
        8 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &base.directory.join("overlay.sqlite"),
        ProfileConfig::default(),
        OwnerConfig { namespaces },
    )
    .unwrap();
    let service = Arc::new(Service::new(opened.store.clone(), &owner));
    (base, opened, service, owner)
}

fn mount(service: &Service, base: &installed::Fixture, tag: u8) -> Result<WorkspaceToken, Failure> {
    service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(base.branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .map(|done| bound_token(&done.reply))
}

/// The next Mount is refused `Capacity` at once: it never waits for a slot.
fn assert_full(service: &Service, base: &installed::Fixture, tag: u8, what: &str) {
    let started = Instant::now();
    let refused = mount(service, base, tag);
    let took = started.elapsed();
    // The registry's own limit and the owner's full slots both answer
    // `Capacity` on the wire.
    let code = refused.as_ref().err().map(|failure| failure.wire().code);
    assert_eq!(code, Some(ControlCode::Capacity), "{what}: {refused:?}");
    assert!(
        took < Duration::from_secs(2),
        "{what}: refusal took {took:?}"
    );
}

fn commit(service: &Service, token: WorkspaceToken) -> Reply {
    service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap_or_else(|error| panic!("Commit of {token:?}: {error:?}"))
        .reply
}

/// 4+1: of four Workspaces mounted at once one breaks; the other three still
/// write and Commit, and a fifth mounts into the last of five slots, so the
/// broken one holds nothing past its own slot.
#[test]
fn four_mounted_one_broken_three_serve_and_a_fifth_mounts() {
    let (base, opened, service, owner) = capacity_rig("broken-four-plus-one", 5);
    let tokens: Vec<WorkspaceToken> = (0..4)
        .map(|n| mount(&service, &base, 0x91 + n).expect("one of four mounts"))
        .collect();
    let broken = tokens[0];
    let op = service.operation(broken).unwrap();
    let route = op.workspace().route();
    let _ = op
        .overlay()
        .call(
            route,
            ServiceClass::General,
            None,
            |_| -> Result<(), OverlayError> { panic!("four-plus-one-panic") },
        )
        .expect_err("panicking owner job fails");
    drop(op);
    assert_broken_kernel_refusal(
        service.execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token: broken,
                force: false,
                message: None,
                expected: None,
            },
            None,
        )),
        "four-plus-one-panic",
        "commit broken of four",
    );
    for (n, token) in tokens[1..].iter().enumerate() {
        write_blob(&service, *token, &format!("peer-{n}"), &[n as u8; 64]).unwrap();
        let reply = commit(&service, *token);
        assert!(
            matches!(
                reply,
                Reply::Committed {
                    merged: None,
                    folded: false,
                    ..
                } | Reply::Committed {
                    merged: Some(_),
                    folded: false,
                    ..
                }
            ),
            "peer {n}: {reply:?}"
        );
        assert!(service.execute_control(&Request::Status(*token)).is_ok());
    }
    let fifth = mount(&service, &base, 0x9f).expect("fifth mount beside the broken one");
    write_blob(&service, fifth, "fifth", b"fifth").unwrap();
    let reply = commit(&service, fifth);
    assert!(
        matches!(
            reply,
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            } | Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            }
        ),
        "fifth: {reply:?}"
    );
    // Five of five slots are taken: the broken Workspace still counts.
    assert_full(&service, &base, 0xa0, "sixth of five");
    for token in tokens.iter().chain([&fifth]) {
        service.unmount(*token).unwrap();
    }
    wait_until("every overlay file deleted", || {
        service.workspaces() == Some(0)
            && (1..=5).all(|n| !base.directory.join(format!("{n}.sqlite")).exists())
    });
    drop(service);
    owner.stop().unwrap();
    drop(opened);
    base.cleanup();
}

/// K and K+1: a closed Workspace whose file is not deleted yet stays visible
/// and keeps its slot, so with K slots taken the next Mount is refused at
/// once; deletion frees the slot. A failed deletion keeps the slot and its
/// observation answers the original cause.
#[test]
fn a_retiring_workspace_counts_toward_k_until_its_file_is_deleted() {
    const K: usize = 2;
    let (base, opened, service, owner) = capacity_rig("broken-retiring-k", K);
    let a = mount(&service, &base, 0xb1).unwrap();
    let b = mount(&service, &base, 0xb2).unwrap();
    assert_full(&service, &base, 0xb3, "K+1 with K live");
    let a_file = base.directory.join(format!("{}.sqlite", a.namespace));
    // A retained request keeps A's file after its terminal close.
    let held = service.operation(a).unwrap();
    let closed = service.unmount(a).unwrap();
    assert_eq!(
        closed.reply,
        Reply::Unmounted(a, layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    drop(closed);
    assert!(a_file.exists(), "the retained request owns A's file");
    let gone = owner
        .client()
        .observe_cleanup(None, a.namespace, a.workspace.to_bytes())
        .unwrap();
    assert!(!gone, "A is not gone while its file is held");
    assert!(matches!(
        service.execute_control(&Request::Status(a)),
        Err(Failure::Rejected(ControlCode::Busy, _))
    ));
    assert_full(&service, &base, 0xb3, "K+1 while A retires");
    drop(held);
    wait_until("A's file deleted", || !a_file.exists());
    assert!(owner
        .client()
        .observe_cleanup(None, a.namespace, a.workspace.to_bytes())
        .unwrap());
    let c = mount(&service, &base, 0xb3).expect("the freed slot mounts again");
    assert_full(&service, &base, 0xb4, "K+1 after remount");

    // A deletion that fails keeps B's slot and reports its cause.
    let b_file = base.directory.join(format!("{}.sqlite", b.namespace));
    let directory = base.directory.clone();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();
    let denied = std::fs::File::create(directory.join("probe")).is_err();
    if denied {
        let closed = service.unmount(b);
        drop(closed);
        let observed = owner
            .client()
            .observe_cleanup(None, b.namespace, b.workspace.to_bytes());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        match observed {
            Err(layerfs_store_service::OwnerError::Retained(cause)) => assert!(
                matches!(
                    &*cause,
                    layerfs_store_service::OwnerError::Deletion { cause, .. }
                        if cause.kind() == std::io::ErrorKind::PermissionDenied
                ),
                "{cause:?}"
            ),
            other => panic!("a failed deletion must answer its cause: {other:?}"),
        }
        assert!(b_file.exists(), "the failed deletion keeps B's file");
        assert_full(&service, &base, 0xb5, "K+1 after a failed deletion");
        println!("retiring-k: failed deletion kept its slot and cause");
    } else {
        // Root ignores the directory mode: no deletion can be made to fail.
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        println!("retiring-k: deletion failure not provoked (directory still writable)");
        service.unmount(b).unwrap();
    }
    service.unmount(c).unwrap();
    drop(service);
    // B's kept file may make the owner's stop answer its failure.
    let _ = owner.stop();
    drop(opened);
    base.cleanup();
}

/// The kernel mount fails while the Store refuses the release of the binding,
/// so the daemon keeps it and answers `Unknown`. A later unmount runs the
/// release again, and the Branch keeps no mount intent.
#[test]
fn a_mount_whose_undo_the_store_refused_ends_with_a_later_unmount() {
    use layerfs_daemon::workspace::{ExportServing, ExportServingConfig, Helper, Mounter};
    let (base, opened, service, owner) = capacity_rig("mount-undo", 1);
    drop(service);
    let (asked, answer) = (
        base.directory.join("mount-asked"),
        base.directory.join("mount-answer"),
    );
    let run = |script: String| Helper(vec!["sh".into(), "-c".into(), script]);
    let mounts = base.directory.join("nfs-mounts");
    std::fs::create_dir_all(&mounts).unwrap();
    // the mount helper says that it runs, then fails when it is told to
    let mounter = Mounter {
        mount: run(format!(
            "touch {}; while ! test -f {}; do sleep 0.01; done; exit 1",
            asked.display(),
            answer.display()
        )),
        force: run("exit 0".to_owned()),
        flush: None,
    };
    let export = ExportServing::start(ExportServingConfig::new(mounts, 501, 20, mounter));
    let service = Service::with_export(opened.store.clone(), &owner, Arc::new(export));
    let call = |request| service.execute_control(&request).map(|done| done.reply);
    let workspace = WorkspaceId::from_authority([0x91; 32]).unwrap();
    let (refused, writer) = std::thread::scope(|scope| {
        let mounting = scope.spawn(|| mount(&service, &base, 0x91));
        wait_until("the mount helper", || asked.exists());
        let writer = held_writer::HeldWriter::acquire(&base.config.path);
        std::fs::write(&answer, b"").unwrap();
        (mounting.join().unwrap().unwrap_err().wire(), writer)
    });
    assert_eq!(refused.code, ControlCode::Unknown, "{refused:?}");
    assert_eq!(refused.phase, "mount:rollback", "{refused:?}");
    assert_eq!(service.workspaces(), Some(1));
    let held = sdk_call(&service, "sandbox.doctor_workspaces", SdkValue::Null);
    let Some(SdkValue::List(held)) = held.get("workspaces") else {
        panic!("{held:?}");
    };
    let token = WorkspaceToken {
        workspace,
        namespace: held[0].get_int("namespace").unwrap(),
    };
    writer.release();
    let Reply::Revoked(_, ticket) = call(Request::RevokeForUnmount(token)).unwrap() else {
        panic!("expected a ticket");
    };
    call(Request::DetachRevoked(token, ticket)).unwrap();
    wait_until("the release", || service.workspaces() == Some(0));
    assert!((opened.store.history())
        .gc_intents(GcScopeKind::Branch, base.branch.as_slice())
        .unwrap()
        .is_empty());
    drop(service);
    owner.stop().unwrap();
    drop(opened);
    base.cleanup();
}
