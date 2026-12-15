//! Helpers for APFSX merged-install tests: a daemon serving APFSX, mounts,
//! and another writer on the same Branch committing from a plain directory.
use crate::fixture::Fixture;
use layerfs_daemon::application::internals::apfs::{
    plan_direct_commit, produce_direct_root, scan_live, DirectPlan, Manifest,
};
use layerfs_daemon::store::{BoundWorkspace, CommitOptions};
use layerfs_daemon::workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_store_service::store::BindRequest;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub fn lookup_serial(base: &layerfs_vfs::BaseView, root_serial: u64, rel: &[u8]) -> Option<u64> {
    let mut dir = root_serial;
    for part in rel.split(|b| *b == b'/') {
        let mut after: Option<Vec<u8>> = None;
        let mut found = None;
        loop {
            let page = base
                .list_after_bytes(dir, after.as_deref(), 256, 65536)
                .ok()?;
            if page.entries.is_empty() {
                break;
            }
            if let Some((_, serial)) = page
                .entries
                .iter()
                .find(|(name, _)| name.as_str().as_bytes() == part)
            {
                found = Some(*serial);
                break;
            }
            after = page
                .entries
                .last()
                .map(|(n, _)| n.as_str().as_bytes().to_vec());
        }
        dir = found?;
    }
    Some(dir)
}

/// A manifest of `work` whose serials are the bound Workspace's base serials.
pub fn manifest_of(work: &Path, bound: &BoundWorkspace) -> Manifest {
    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let root_serial = base.root().root_inode().serial();
    let live = scan_live(work).unwrap();
    let mut entries = BTreeMap::new();
    for (rel, entry) in &live.entries {
        let mut copy = entry.clone();
        copy.serial = lookup_serial(&base, root_serial, rel)
            .unwrap_or_else(|| panic!("{} not in base", String::from_utf8_lossy(rel)));
        entries.insert(rel.clone(), copy);
    }
    Manifest {
        root_serial,
        root_mode: live.root_mode,
        root_mtime_sec: live.root_mtime_sec,
        root_mtime_nsec: live.root_mtime_nsec,
        entries,
    }
}

/// Commits what `edit` changes in the plain directory `work` through
/// `bound`, as another writer on the same Branch.
pub fn commit_other(bound: &BoundWorkspace, work: &Path, scratch: &Path, edit: impl FnOnce(&Path)) {
    let manifest = manifest_of(work, bound);
    edit(work);
    let DirectPlan::Changed(plan) = plan_direct_commit(work, &manifest, bound).unwrap() else {
        panic!("other writer changed nothing");
    };
    let (work, scratch) = (work.to_path_buf(), scratch.to_path_buf());
    let res = bound
        .commit_direct(
            &CommitOptions {
                message: Some("other writer".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work, &scratch, &plan, ctx, consumer),
        )
        .unwrap();
    assert!(
        matches!(res.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        res.history
    );
}

pub fn commit(service: &Service, token: WorkspaceToken, message: &str) -> Result<Reply, String> {
    service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some(message.into()),
            caller: None,
            expected: None,
        }))
        .map(|success| success.reply)
        .map_err(|failure| format!("{failure:?}"))
}

pub fn ino(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

pub struct MountGuard<'a> {
    pub service: &'a Service,
    pub token: Option<WorkspaceToken>,
    pub locked: Option<PathBuf>,
}

impl Drop for MountGuard<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.locked.take() {
            let _ = Command::new("/usr/bin/chflags")
                .arg("nouchg")
                .arg(path)
                .status();
        }
        if let Some(token) = self.token.take() {
            let _ = self
                .service
                .execute_control(&Request::Unmount(UnmountControl {
                    token,
                    discard: true,
                }));
        }
    }
}

/// A daemon serving APFSX from `f`'s Store, as the daemon tests build one
/// (no cold-NFS routing: a root over 160 MiB attaches Lazy HTTP).
pub fn apfs_service(f: &Fixture, mounts: &str) -> Service {
    let mounts = f.host.directory.join(mounts);
    fs::create_dir_all(&mounts).unwrap();
    let helper = Helper(vec!["/usr/bin/true".into()]);
    let mut cfg = ExportServingConfig::new(
        mounts,
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
        Mounter {
            mount: helper.clone(),
            unmount: helper.clone(),
            force: helper,
            ..Mounter::host()
        },
    );
    cfg.enable_apfs(
        f.host.directory.join("apfs-cache"),
        f.host.directory.join("apfs"),
    );
    let export = Arc::new(ExportServing::start(cfg));
    Service::with_export(f.installed.opened.store.clone(), &f.owner, export)
}

pub fn branch_of(f: &Fixture) -> BranchId {
    BranchId::from_bytes(f.host.project.manifest.branch).unwrap()
}

pub fn mount(service: &Service, branch: BranchId, tag: u8) -> (MountGuard<'_>, PathBuf) {
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let guard = MountGuard {
        service,
        token: Some(token),
        locked: None,
    };
    let Reply::Ready(ready) = service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    else {
        panic!("expected Ready reply");
    };
    (guard, PathBuf::from(&ready.directory))
}

/// Another writer's Workspace on `branch`, bound at its current head.
pub fn bind(f: &Fixture, branch: BranchId, tag: u8) -> BoundWorkspace {
    f.installed
        .opened
        .store
        .bind(
            f.owner.client(),
            BindRequest {
                branch,
                workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}
