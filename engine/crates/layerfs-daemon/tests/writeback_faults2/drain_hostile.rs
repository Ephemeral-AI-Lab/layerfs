//! The drain's name walk against symlinks: a directory of an open file
//! replaced by a symlink to a decoy tree outside the mount (holding a
//! regular file at the same relative path), symlink loops beside it, and a
//! process that keeps swapping the directory with a symlink while Commits
//! drain. Every Commit is bounded; it commits the bytes at the file's real
//! name or refuses `Busy`; the decoy outside the mount is never touched.
use crate::{bounded_commit, file, put, rig, rig::root, rw, same_bytes, tree_of, Helper};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::ControlCode;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
    time::Duration,
};

/// `d/sub/f` open for writing; then `d` -> `d.real`, a symlink `d` to a
/// decoy directory outside the mount with `sub/f` in it, `d.real/sub` ->
/// `d.real/sub2` and a self-loop `d.real/sub` -> `sub`, plus a loop pair.
#[test]
fn directory_replaced_by_symlinks_and_loops() {
    let rig = rig::Rig::new("wb2-symlink-swap");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let decoy = rig.fixture.directory.join("decoy");
    fs::create_dir_all(decoy.join("sub")).unwrap();
    fs::write(decoy.join("sub/f"), b"DECOY").unwrap();
    let decoy_before = fs::metadata(decoy.join("sub/f")).unwrap();
    fs::create_dir_all(mount.join("d/sub")).unwrap();
    let fd = rw(&mount.join("d/sub/f"));
    put(&fd, 0, b"real-one;");
    fs::rename(mount.join("d"), mount.join("d.real")).unwrap();
    symlink(&decoy, mount.join("d")).unwrap();
    fs::rename(mount.join("d.real/sub"), mount.join("d.real/sub2")).unwrap();
    symlink("sub", mount.join("d.real/sub")).unwrap();
    symlink("loop-b", mount.join("loop-a")).unwrap();
    symlink("loop-a", mount.join("loop-b")).unwrap();
    put(&fd, 9, b"real-two;");
    let done = bounded_commit(&rig, ready.token, "symlink_swap: open");
    let tree = tree_of(
        &rig,
        &done.unwrap_or_else(|f| panic!("{}", crate::short(&f))),
        "x",
    )
    .expect("no conflict");
    same_bytes(
        file(&tree, "d.real/sub2/f"),
        b"real-one;real-two;",
        "real file",
    );
    let decoy_after = fs::metadata(decoy.join("sub/f")).unwrap();
    assert_eq!(fs::read(decoy.join("sub/f")).unwrap(), b"DECOY");
    assert_eq!(
        (
            decoy_before.mtime(),
            decoy_before.mtime_nsec(),
            decoy_before.size()
        ),
        (
            decoy_after.mtime(),
            decoy_after.mtime_nsec(),
            decoy_after.size()
        ),
        "decoy changed"
    );
    drop(fd);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A helper keeps swapping the open file's directory with a symlink to a
/// decoy outside the mount (`mv sub2 tmp; ln -s decoy sub2; rm sub2; mv tmp
/// sub2`) while ten Commits drain with the file open and written between
/// them. Each Commit returns within the bound; a success holds the bytes
/// written before it at whichever name the file had; a refusal is `Busy`.
#[test]
fn directory_swapped_with_symlink_during_drains() {
    let rig = rig::Rig::new("wb2-symlink-race");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let decoy = rig.fixture.directory.join("decoy2");
    fs::create_dir_all(&decoy).unwrap();
    fs::write(decoy.join("f"), b"DECOY").unwrap();
    fs::create_dir_all(mount.join("w/sub2")).unwrap();
    let fd = rw(&mount.join("w/sub2/f"));
    // Outside the mount: the helper swaps until this file is there.
    let stop = rig.fixture.directory.join("stop-swapping");
    let script = format!(
        "echo go; i=0; while [ ! -e {} ]; do mv sub2 tmp; ln -s {} sub2; rm sub2; mv tmp sub2; i=$((i+1)); done; echo $i; read x; true",
        stop.display(),
        decoy.display()
    );
    let mut written = Vec::new();
    let mut helper = Helper::spawn("sh", &["-c", &script], &mount.join("w"));
    assert_eq!(helper.line(Duration::from_secs(5)).as_deref(), Some("go"));
    let (mut ok, mut busy, mut other) = (0, 0, Vec::new());
    for n in 0..10 {
        let chunk = format!("chunk-{n:02};");
        put(&fd, written.len() as u64, chunk.as_bytes());
        written.extend_from_slice(chunk.as_bytes());
        let done = bounded_commit(&rig, ready.token, &format!("symlink_race {n}"));
        match done {
            Ok(done) => {
                let tree = tree_of(&rig, &done, "race").expect("no conflict");
                let held = ["w/sub2/f", "w/tmp/f"]
                    .iter()
                    .find_map(|p| tree.get(p.as_bytes()).map(|e| e.payload.clone()));
                match held {
                    Some(bytes) if bytes == written => ok += 1,
                    seen => other.push(format!(
                        "{n}: committed {:?}, written {} bytes",
                        seen.map(|b| String::from_utf8_lossy(&b).into_owned()),
                        written.len()
                    )),
                }
            }
            // the drain that runs before the Commit refuses in its own
            // phase, the Commit core in its own
            Err(Failure::Kernel(refused))
                if refused.code == ControlCode::Busy && refused.phase == "commit:drain" =>
            {
                busy += 1;
                println!("WB2 symlink_race {n}: Busy {}", refused.detail);
            }
            Err(Failure::Commit(failed)) if format!("{:?}", failed.error).contains("Busy") => {
                busy += 1;
                println!("WB2 symlink_race {n}: Busy {:?}", failed.error);
            }
            Err(failure) => other.push(format!("{n}: {}", crate::short(&failure))),
        }
    }
    fs::write(&stop, b"").unwrap();
    let swaps = helper.line(Duration::from_secs(60));
    assert!(helper.release());
    drop(fd);
    let done = bounded_commit(&rig, ready.token, "symlink_race: final");
    let tree = tree_of(
        &rig,
        &done.unwrap_or_else(|f| panic!("{}", crate::short(&f))),
        "final",
    )
    .expect("no conflict");
    same_bytes(file(&tree, "w/sub2/f"), &written, "final");
    assert_eq!(fs::read(decoy.join("f")).unwrap(), b"DECOY");
    println!("WB2 symlink_race: ok {ok} busy {busy} other {other:#?}; swaps {swaps:?}");
    assert!(other.is_empty(), "{other:#?}");
    rig.harness.unmount(&ready);
    rig.finish();
}
