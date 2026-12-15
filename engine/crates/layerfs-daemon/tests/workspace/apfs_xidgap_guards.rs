//! macOS APFSX synthesized checkpoint xid gap guards (MACPERF-XIDGAP).
//!
//! Verifies that synthesized APFSX images stamp the latest checkpoint (block 0
//! NXSB, checkpoint map, checkpoint NXSB copy, and ephemeral checkpoint objects)
//! at least 3 xids ahead of all synthesized B-tree/volume nodes (`template.xid`),
//! keeping valid Fletcher-64 checksums and passing `fsck_apfs -n` before and
//! after read/write/delete operations.
use layerfs_daemon::application::internals::apfs::synthesize_to_raw;
use layerfs_daemon::{
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    os::unix::fs::{symlink, FileExt},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

const BLK: usize = 4096;

struct MountGuard<'a> {
    service: &'a Service,
    token: Option<WorkspaceToken>,
}

impl Drop for MountGuard<'_> {
    fn drop(&mut self) {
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

struct RawMountGuard {
    mount_point: PathBuf,
    whole_dev: String,
    mounted: bool,
}

impl Drop for RawMountGuard {
    fn drop(&mut self) {
        if self.mounted {
            let _ = layerfs_os::process::unmount_path(&self.mount_point, true);
        }
        let _ = layerfs_os::process::detach_disk(&self.whole_dev, true, Duration::from_secs(10));
        let _ = fs::remove_dir(&self.mount_point);
    }
}

fn start_apfs_service(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    mounts: PathBuf,
    apfs_cache: PathBuf,
    apfs_work: PathBuf,
) -> Service {
    fs::create_dir_all(&mounts).unwrap();
    let helper = Helper(vec!["/usr/bin/true".into()]);
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(
        mounts,
        uid,
        gid,
        Mounter {
            mount: helper.clone(),
            unmount: helper.clone(),
            force: helper,
            ..Mounter::host()
        },
    );
    cfg.enable_apfs(apfs_cache, apfs_work);
    let export = Arc::new(ExportServing::start(cfg));
    Service::with_export(store.clone(), owner, export)
}

fn mount_ws(service: &Service, branch: BranchId, tag: u8) -> (MountGuard<'_>, PathBuf) {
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

fn commit_ws(service: &Service, token: WorkspaceToken, msg: &str) {
    let reply = service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some(msg.into()),
            caller: None,
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Committed(CommitOutcome::Committed { .. })),
        "commit {msg} failed: {reply:?}"
    );
}

fn unmount_ws(mut guard: MountGuard<'_>, discard: bool) {
    let token = guard.token.take().expect("active mount token");
    let reply = guard
        .service
        .execute_control(&Request::Unmount(UnmountControl { token, discard }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Unmounted(_)),
        "expected Unmounted (discard={discard}), got {reply:?}"
    );
}

fn r_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

fn r_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn r_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn read_blk(f: &fs::File, paddr: u64) -> [u8; BLK] {
    let mut buf = [0u8; BLK];
    f.read_exact_at(&mut buf, paddr * (BLK as u64)).unwrap();
    buf
}

fn fletcher64_valid(blk: &[u8; BLK]) -> bool {
    const MOD: u64 = 0xFFFF_FFFF;
    let mut sum1: u64 = 0;
    let mut sum2: u64 = 0;
    for batch in blk[8..].chunks(256 * 4) {
        for chunk in batch.chunks_exact(4) {
            let word = u64::from(u32::from_le_bytes(chunk.try_into().unwrap()));
            sum1 += word;
            sum2 += sum1;
        }
        sum1 %= MOD;
        sum2 %= MOD;
    }
    let check1 = MOD - ((sum1 + sum2) % MOD);
    let check2 = MOD - ((sum1 + check1) % MOD);
    let expected = (check2 << 32) | check1;
    r_u64(blk, 0) == expected
}

fn fixed_omap_map(
    f: &fs::File,
    root_paddr: u64,
    out: &mut HashMap<u64, u64>,
    nodes: &mut Vec<u64>,
) {
    let blk = read_blk(f, root_paddr);
    assert!(
        fletcher64_valid(&blk),
        "bad checksum on omap node {root_paddr}"
    );
    nodes.push(root_paddr);
    let flags = r_u16(&blk, 32);
    let level = r_u16(&blk, 34);
    let nkeys = r_u32(&blk, 36) as usize;
    let toc_len = r_u16(&blk, 42) as usize;
    let end_off = if flags & 1 != 0 { BLK - 40 } else { BLK };
    let key_base = 56 + toc_len;
    let fixed = flags & 4 != 0;
    assert!(fixed, "expected fixed omap node at {root_paddr}");
    for i in 0..nkeys {
        let k_off = r_u16(&blk, 56 + i * 4) as usize;
        let v_off = r_u16(&blk, 56 + i * 4 + 2) as usize;
        let oid = r_u64(&blk, key_base + k_off);
        let val_start = end_off - v_off;
        if level > 0 {
            let child = r_u64(&blk, val_start);
            fixed_omap_map(f, child, out, nodes);
        } else {
            let phys = r_u64(&blk, val_start + 8);
            out.insert(oid, phys);
        }
    }
}

fn collect_var_btree_nodes(
    f: &fs::File,
    paddr: u64,
    vom: Option<&HashMap<u64, u64>>,
    out: &mut Vec<u64>,
) {
    let blk = read_blk(f, paddr);
    assert!(fletcher64_valid(&blk), "bad checksum on btree node {paddr}");
    out.push(paddr);
    let flags = r_u16(&blk, 32);
    let level = r_u16(&blk, 34);
    if level == 0 {
        return;
    }
    let nkeys = r_u32(&blk, 36) as usize;
    let end_off = if flags & 1 != 0 { BLK - 40 } else { BLK };
    let fixed = flags & 4 != 0;
    for i in 0..nkeys {
        let v_off = if fixed {
            r_u16(&blk, 56 + i * 4 + 2) as usize
        } else {
            r_u16(&blk, 56 + i * 8 + 4) as usize
        };
        let child_id = r_u64(&blk, end_off - v_off);
        let child_paddr = match vom {
            Some(map) => *map
                .get(&child_id)
                .unwrap_or_else(|| panic!("missing vom entry for oid {child_id}")),
            None => child_id,
        };
        collect_var_btree_nodes(f, child_paddr, vom, out);
    }
}

fn run_fsck(img: &Path) {
    let out = Command::new("/sbin/fsck_apfs")
        .arg("-n")
        .arg(img)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fsck_apfs -n failed on {}: {}{}",
        img.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn mac_xidgap_synthesized_checkpoint_leads_trees_and_passes_fsck_rw() {
    let f = crate::fixture::Fixture::new("apfs-xidgap");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // 1. Seed a multi-level tree (20 subdirs x 10 files = 200 files + 1 symlink).
    let svc1 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
    );
    let (g_seed, p_seed) = mount_ws(&svc1, branch, 141);
    let mut expected_files: Vec<(String, Vec<u8>)> = Vec::new();
    for d in 0..20u32 {
        fs::create_dir_all(p_seed.join(format!("d{d:02}"))).unwrap();
        for k in 0..10u32 {
            let rel = format!("d{d:02}/f{k}");
            let body = format!("payload-{d:02}-{k}\n").into_bytes();
            fs::write(p_seed.join(&rel), &body).unwrap();
            expected_files.push((rel, body));
        }
    }
    symlink("d00/f0", p_seed.join("sym_link")).unwrap();
    commit_ws(&svc1, g_seed.token.unwrap(), "seed-200");
    unmount_ws(g_seed, true);

    // 2. Synthesize pre-mount raw image directly (`synthesize_to_raw`) so we
    //    verify exact on-disk checkpoint/tree xids before any kernel R/W mount.
    let Reply::Bound {
        token: prep_tok, ..
    } = svc1
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([142; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let pre_raw = f.host.directory.join("pre_mount_synth.raw");
    {
        let op = svc1.operation(prep_tok).unwrap();
        let base = op.workspace().base().unwrap();
        assert!(
            synthesize_to_raw(&apfs_cache, &apfs_work, &pre_raw, &base, op.ports()).unwrap(),
            "expected synthetic APFSX output"
        );
    }
    let _ = svc1
        .execute_control(&Request::Unmount(UnmountControl {
            token: prep_tok,
            discard: true,
        }))
        .unwrap();
    drop(svc1);

    let raw_path = &pre_raw;

    // 3. Verify pre-mount checkpoint xid >= tree_xid + 3 (and == tree_xid + 16), checksums,
    //    and xids across checkpoint blocks + VOM/FSROOT/EXTENTREF B-tree nodes.
    {
        let img = fs::File::open(raw_path).unwrap();
        let b0 = read_blk(&img, 0);
        assert!(fletcher64_valid(&b0), "bad checksum on block 0 NXSB");
        assert_eq!(&b0[32..36], b"NXSB");
        let ckpt_xid = r_u64(&b0, 16);
        let nx_next_xid = r_u64(&b0, 96);
        assert_eq!(nx_next_xid, ckpt_xid + 1, "nx_next_xid mismatch");

        let desc_blocks = u64::from(r_u32(&b0, 104) & 0x7fff_ffff);
        let desc_base = r_u64(&b0, 112);
        let desc_index = u64::from(r_u32(&b0, 136));
        let desc_len = u64::from(r_u32(&b0, 140));
        let mut ckpt_blocks = BTreeSet::new();
        ckpt_blocks.insert(0u64);
        for i in 0..desc_len {
            let p = desc_base + (desc_index + i) % desc_blocks;
            ckpt_blocks.insert(p);
            let blk = read_blk(&img, p);
            if r_u32(&blk, 24) & 0xffff == 0xc {
                let cnt = r_u32(&blk, 36) as usize;
                for e in 0..cnt {
                    ckpt_blocks.insert(r_u64(&blk, 40 + e * 40 + 32));
                }
            }
        }
        for p in &ckpt_blocks {
            let blk = read_blk(&img, *p);
            assert!(fletcher64_valid(&blk), "bad checksum on ckpt block {p}");
            assert_eq!(
                r_u64(&blk, 16),
                ckpt_xid,
                "checkpoint object {p} xid mismatch"
            );
        }

        let nx_omap_paddr = r_u64(&b0, 160);
        let nx_fs_oid = r_u64(&b0, 184);
        let c_omap_hdr = read_blk(&img, nx_omap_paddr);
        let mut c_omap = HashMap::new();
        let mut c_nodes = Vec::new();
        fixed_omap_map(&img, r_u64(&c_omap_hdr, 48), &mut c_omap, &mut c_nodes);
        let apsb_paddr = c_omap[&nx_fs_oid];
        let apsb = read_blk(&img, apsb_paddr);
        assert!(fletcher64_valid(&apsb), "bad checksum on APSB");
        assert_eq!(&apsb[32..36], b"APSB");
        let tree_xid = r_u64(&apsb, 16);

        assert!(
            ckpt_xid >= tree_xid + 3,
            "checkpoint xid ({ckpt_xid}) must lead tree xid ({tree_xid}) by at least 3"
        );
        assert_eq!(ckpt_xid, tree_xid + 16);

        let vom_hdr_paddr = r_u64(&apsb, 128);
        let root_void = r_u64(&apsb, 136);
        let extref_paddr = r_u64(&apsb, 144);
        let vom_hdr = read_blk(&img, vom_hdr_paddr);
        assert!(fletcher64_valid(&vom_hdr), "bad checksum on VOM hdr");
        let mut vom_map = HashMap::new();
        let mut tree_nodes = Vec::new();
        fixed_omap_map(&img, r_u64(&vom_hdr, 48), &mut vom_map, &mut tree_nodes);
        let fsroot_paddr = vom_map[&root_void];
        collect_var_btree_nodes(&img, fsroot_paddr, Some(&vom_map), &mut tree_nodes);
        collect_var_btree_nodes(&img, extref_paddr, None, &mut tree_nodes);
        assert!(!tree_nodes.is_empty());
        for p in tree_nodes {
            let blk = read_blk(&img, p);
            assert_eq!(
                r_u64(&blk, 16),
                tree_xid,
                "tree node {p} must keep tree_xid {tree_xid}"
            );
        }
    }

    // 4. Read-only fsck on synthesized image.
    run_fsck(raw_path);

    // 5. Clone, attach, mount R/W, read & compare all 200 files + symlink,
    //    write and delete files, unmount, eject, and re-run fsck_apfs -n.
    let rw_raw = f.host.directory.join("rw_verify.raw");
    layerfs_os::process::clonefile(raw_path, &rw_raw).unwrap();
    let (whole_dev, vol_dev) =
        layerfs_os::process::di2_attach(rw_raw.to_str().unwrap(), None, true).unwrap();
    let vol_dev = vol_dev.expect("expected APFS volume");
    let mnt_dir = f.host.directory.join("rw_mnt");
    fs::create_dir_all(&mnt_dir).unwrap();
    let mut raw_guard = RawMountGuard {
        mount_point: mnt_dir.clone(),
        whole_dev: whole_dev.clone(),
        mounted: false,
    };
    layerfs_os::process::mount_apfs_volume(&vol_dev, &mnt_dir, true, true).unwrap();
    raw_guard.mounted = true;

    for (rel, expected) in &expected_files {
        let got = fs::read(mnt_dir.join(rel)).unwrap();
        assert_eq!(&got, expected, "content mismatch at {rel}");
    }
    assert_eq!(
        fs::read_link(mnt_dir.join("sym_link")).unwrap(),
        Path::new("d00/f0")
    );
    fs::write(mnt_dir.join("added_1.txt"), b"hello-1\n").unwrap();
    fs::write(mnt_dir.join("d00/added_2.txt"), b"hello-2\n").unwrap();
    fs::remove_file(mnt_dir.join("d00/f0")).unwrap();
    fs::remove_file(mnt_dir.join("d01/f1")).unwrap();

    layerfs_os::process::unmount_path(&mnt_dir, false).unwrap();
    raw_guard.mounted = false;
    drop(raw_guard);
    run_fsck(&rw_raw);

    f.cleanup();
}
