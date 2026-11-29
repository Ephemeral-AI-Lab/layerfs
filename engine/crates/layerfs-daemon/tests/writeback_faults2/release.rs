//! The entry release before a merge refusal (`inval_entry`, then at most
//! 100 ms for FORGET), against references it cannot or need not drop: a
//! process whose cwd is the changed file's directory, an `O_PATH`
//! descriptor of the changed file, and a shared mapping whose descriptor is
//! closed (held in a child process). Each merge must refuse cleanly or
//! install with the merged size and bytes in view, never a stale size.
use crate::{
    bounded_commit, file, live_conflict, mutating::path_only, outcome, put, rig, rig::root, rw,
    same_bytes, tree_of, Helper,
};
use layerfs_protocol::daemon::ReadyMount;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const MERGED: &[u8] = b"L1\nL2\n";

fn tree(source: &Path) {
    fs::create_dir(source.join("d")).unwrap();
    fs::write(source.join("d/file"), b"L1\n").unwrap();
}
/// B appends `L2` to `d/file` and publishes; A gets one unrelated change.
fn other_appends(rig: &rig::Rig, a: &ReadyMount, b: &ReadyMount) {
    put(&rw(&root(a).join("mine")), 0, b"mine");
    let mut f = OpenOptions::new()
        .append(true)
        .open(root(b).join("d/file"))
        .unwrap();
    f.write_all(b"L2\n").unwrap();
    drop(f);
    let done = bounded_commit(rig, b.token, "B publishes L2");
    assert!(done.is_ok(), "{}", outcome(&done));
}
/// The merge's answer judged: a clean refusal, or an install whose view
/// holds the merged size and bytes (also as `stat` sees it from `dir`).
fn judge(
    rig: &rig::Rig,
    a: &ReadyMount,
    done: &Result<layerfs_daemon::workspace::Success, layerfs_daemon::workspace::Failure>,
    what: &str,
) -> bool {
    if let Some(published) = live_conflict(done) {
        assert!(!published, "{what}: published, not installed");
        return false;
    }
    let done = done
        .as_ref()
        .unwrap_or_else(|f| panic!("{what}: {}", crate::short(f)));
    let tree = tree_of(rig, done, what).expect("no content conflict");
    same_bytes(file(&tree, "d/file"), MERGED, what);
    let view = root(a).join("d/file");
    let size = fs::metadata(&view).unwrap().len();
    let stat = Command::new("stat")
        .args(["-c", "%s", "file"])
        .current_dir(root(a).join("d"))
        .output()
        .unwrap();
    println!(
        "WB2 {what}: installed; view size {size}, stat in d/ {:?}",
        String::from_utf8_lossy(&stat.stdout).trim()
    );
    assert_eq!(size, 6, "{what}: stale size in view");
    same_bytes(&fs::read(&view).unwrap(), MERGED, &format!("{what}: view"));
    true
}

/// A process whose cwd is `d/` (and that read `d/file` first) stays alive
/// across the merge; `d/file`'s own dentry is not pinned.
#[test]
fn cwd_in_the_changed_files_directory() {
    let rig = rig::Rig::built("wb2-release-cwd", tree);
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let mut helper = Helper::spawn(
        "sh",
        &["-c", "cat file >/dev/null; echo ready; read x; true"],
        &root(&a).join("d"),
    );
    assert_eq!(
        helper.line(Duration::from_secs(5)).as_deref(),
        Some("ready")
    );
    other_appends(&rig, &a, &b);
    let started = Instant::now();
    let done = bounded_commit(&rig, a.token, "cwd: merge");
    let took = started.elapsed();
    let installed = judge(&rig, &a, &done, "cwd");
    println!("WB2 cwd: installed={installed} in {took:?}");
    assert!(helper.release());
    if !installed {
        let done = bounded_commit(&rig, a.token, "cwd: after the process exits");
        assert!(judge(&rig, &a, &done, "cwd after"), "still refused");
    }
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}

/// An `O_PATH` descriptor of `d/file` (a lookup reference, no FUSE open)
/// held across the merge. If it installs, `fstat` on the `O_PATH`
/// descriptor and a path `stat` must both show the merged size.
#[test]
fn o_path_descriptor_of_the_changed_file() {
    let rig = rig::Rig::built("wb2-release-opath", tree);
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let held = path_only(&root(&a).join("d/file"));
    other_appends(&rig, &a, &b);
    let started = Instant::now();
    let done = bounded_commit(&rig, a.token, "o_path: merge");
    let took = started.elapsed();
    let through_fd = held.metadata().unwrap().len();
    println!("WB2 o_path: merge in {took:?}; fstat(O_PATH) size {through_fd}");
    let installed = judge(&rig, &a, &done, "o_path");
    if installed {
        assert_eq!(through_fd, 6, "stale size through the O_PATH descriptor");
    }
    drop(held);
    if !installed {
        let done = bounded_commit(&rig, a.token, "o_path: after close");
        assert!(judge(&rig, &a, &done, "o_path after"), "still refused");
    }
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}

/// A child maps `d/file` shared, closes the descriptor and waits. The
/// mapping keeps the FUSE file open: the merge must refuse; after the child
/// unmaps and exits the next Commit installs. The mapping lives in a child
/// so no `munmap` in this process waits on the in-process daemon.
#[test]
fn shared_mapping_with_descriptor_closed() {
    let rig = rig::Rig::built("wb2-release-mmap", tree);
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let script = "import mmap,os,sys\n\
fd=os.open('file',os.O_RDONLY)\n\
m=mmap.mmap(fd,0,mmap.MAP_SHARED,mmap.PROT_READ)\n\
os.close(fd)\n\
print('ready', m[:3]); sys.stdout.flush()\n\
sys.stdin.read()\n\
m.close()\n";
    let mut helper = Helper::spawn("python3", &["-c", script], &root(&a).join("d"));
    let ready = helper.line(Duration::from_secs(10));
    assert!(
        ready.as_deref().is_some_and(|l| l.starts_with("ready")),
        "{ready:?}"
    );
    other_appends(&rig, &a, &b);
    let done = bounded_commit(&rig, a.token, "mmap: merge with mapping");
    let installed = judge(&rig, &a, &done, "mmap");
    // Closing stdin makes the child unmap and exit.
    let ok = helper.release();
    println!("WB2 mmap: installed with mapping={installed}; child exit ok={ok}");
    assert!(
        !installed,
        "merge installed while a shared mapping held the file open"
    );
    let done = bounded_commit(&rig, a.token, "mmap: after munmap");
    assert!(
        judge(&rig, &a, &done, "mmap after"),
        "still refused after munmap"
    );
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}
