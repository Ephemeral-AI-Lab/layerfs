//! A refused writeback Attach. The rig's kernel
//! offers `FUSE_WRITEBACK_CACHE` and the harness has no NFS route, so the
//! refusals reachable here are: (a) a second control Service on the same
//! Store and overlay owner assembled without kernel serving, which refuses
//! a writeback Attach `Unsupported` ("requires FUSE kernel serving"); and
//! (b) a mount directory that already exists (never adopted), a refusal
//! of the Attach itself, not of writeback. After (a) the binding must be
//! released with nothing left; after (b) the binding stays unattached and
//! a later writeback Attach must succeed.
use crate::{outcome, rig};
use layerfs_daemon::workspace::Service;
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{Reply, Request};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// Every path below `root`, except the sealed Store's own directory.
fn listing(root: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if relative.starts_with("store") || relative.starts_with("kernel") {
                continue;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                pending.push(path.clone());
            }
            found.insert(relative);
        }
    }
    found
}

#[test]
fn writeback_attach_without_kernel_serving_releases_binding() {
    let rig = rig::Rig::new("wb3-attach-refused");
    let before = listing(&rig.fixture.directory);
    let plain = Service::new(rig.store.clone(), &rig.harness.owner);
    let workspace = WorkspaceId::from_authority([77; 32]).unwrap();
    let refused = plain.execute_control(&Request::Mount {
        workspace,
        target: layerfs_protocol::daemon::BindTarget::Id(rig.harness.branch),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions {
            writeback: true,
            ..Default::default()
        },
    });
    let during = listing(&rig.fixture.directory);
    let text = match &refused {
        Ok(done) => format!("{:?}", done.reply),
        Err(f) => format!("Err {f:?}"),
    };
    println!("WB3 attach_refused: {text}");
    let token = layerfs_protocol::daemon::WorkspaceToken {
        workspace,
        namespace: 1,
    };
    let status = plain.execute_control(&Request::Status(token));
    let after = listing(&rig.fixture.directory);
    println!(
        "WB3 attach_refused: status after {}; bind added {:?}; left after refusal {:?}",
        outcome(&status),
        during.difference(&before).collect::<Vec<_>>(),
        after.difference(&before).collect::<Vec<_>>()
    );
    let mut problems = Vec::new();
    if !(text.contains("Unsupported") && text.contains("attach:writeback")) {
        problems.push(format!("not an Unsupported writeback refusal: {text}"));
    }
    if !text.contains("released") || !text.contains("Bool(true)") {
        problems.push(format!("binding not reported released: {text}"));
    }
    if status.is_ok() {
        problems.push(format!(
            "binding still answers status: {}",
            outcome(&status)
        ));
    }
    let left: Vec<_> = after.difference(&before).collect();
    if !left.is_empty() {
        problems.push(format!("left behind: {left:?}"));
    }
    // The owner keeps serving the kernel-serving Service.
    let a = rig.mount_writeback(1);
    fs::write(rig::root(&a).join("after.txt"), b"ok").unwrap();
    let done = crate::bounded_commit(&rig, a.token, "attach_refused: commit after");
    if done.is_err() {
        problems.push(format!("Commit after the refusal: {}", outcome(&done)));
    }
    rig.harness.unmount(&a);
    drop(plain);
    assert!(
        problems.is_empty(),
        "refused writeback Attach: {problems:#?}"
    );
    rig.finish();
}

#[test]
fn writeback_attach_over_existing_directory() {
    let rig = rig::Rig::new("wb3-attach-dir");
    let directory = rig.harness.mounts.join("1");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("squatter"), b"mine").unwrap();
    let refused = rig.harness.try_mount_with(5, true);
    let text = match &refused {
        Ok(done) => format!("{:?}", done.reply),
        Err(f) => format!("Err {f:?}").chars().take(800).collect(),
    };
    println!("WB3 attach_dir: {text}");
    let rolled_back = layerfs_protocol::daemon::WorkspaceToken {
        workspace: WorkspaceId::from_authority([5; 32]).unwrap(),
        namespace: 1,
    };
    let status = rig
        .harness
        .service
        .execute_control(&Request::Status(rolled_back));
    println!("WB3 attach_dir: status after {}", outcome(&status));
    let mut problems = Vec::new();
    if refused
        .as_ref()
        .is_ok_and(|d| matches!(d.reply, Reply::Mounted { .. }))
    {
        problems.push("mounted over an existing directory".into());
    }
    if status.is_ok() {
        problems.push("failed mount left a binding behind".into());
    }
    if fs::read(directory.join("squatter")).ok().as_deref() != Some(&b"mine"[..]) {
        problems.push("the existing directory's content was touched".into());
    }
    if crate::mounted::mount_entry(directory.to_str().unwrap()).is_some() {
        problems.push("a mount was left on the existing directory".into());
    }
    fs::remove_file(directory.join("squatter")).unwrap();
    fs::remove_dir(&directory).unwrap();
    let again = rig.harness.try_mount_with(5, true);
    println!("WB3 attach_dir: second mount {}", outcome(&again));
    match again {
        Ok(done) => match done.reply {
            Reply::Mounted {
                ready: Some(ready), ..
            } => {
                fs::write(rig::root(&ready).join("x"), b"x").unwrap();
                let c = crate::bounded_commit(&rig, ready.token, "attach_dir: commit");
                if c.is_err() {
                    problems.push(format!("commit: {}", outcome(&c)));
                }
                rig.harness.unmount(&ready);
            }
            other => {
                problems.push(format!("second mount: {other:?}"));
            }
        },
        Err(f) => {
            problems.push(format!("second mount: {}", crate::short(&f)));
        }
    }
    assert!(
        problems.is_empty(),
        "Attach over an existing directory: {problems:#?}"
    );
    rig.finish();
}
