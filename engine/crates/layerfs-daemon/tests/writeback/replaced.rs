//! A file renamed over another while a Commit drains, its bytes still in the
//! kernel: the Commit must not publish the new name over unwritten data.
#![cfg(target_os = "linux")]
use crate::rig::{root, Rig};
use crate::{file, published, published_any, revision, PAGE};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{Reply, Request};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::FileExt,
    sync::mpsc,
    time::{Duration, Instant},
};

/// Files held open with dirty pages, so the drain lasts long enough.
const LISTED: usize = 400;

/// `f` is replaced by a file created after the drain listed the writable
/// files, renamed over it while still open. The Commit either publishes the
/// old or the new bytes of `f`, or is refused; a later Commit publishes the
/// new ones.
#[test]
fn a_file_renamed_over_another_during_the_drain_is_not_published_partial() {
    let old = vec![b'o'; 8 * PAGE];
    let new = vec![b'n'; 8 * PAGE];
    let base = old.clone();
    let rig = Rig::built("wb-replaced", move |source| {
        fs::write(source.join("f"), &base).unwrap();
    });
    let ready = rig.mount_writeback(1);
    let token = ready.token;
    let mount = root(&ready).to_path_buf();
    let held: Vec<File> = (0..LISTED)
        .map(|n| {
            let file = File::create(mount.join(format!("held{n:03}"))).unwrap();
            file.write_all_at(&[b'h'; PAGE], 0).unwrap();
            file
        })
        .collect();
    let before = revision(&rig, token);
    let (sent, renamed) = mpsc::channel();
    let (go, waited) = mpsc::channel::<()>();
    let new_bytes = new.clone();
    let mut finished = false;
    std::thread::scope(|scope| {
        let (service, mount) = (rig.harness.service.clone(), &mount);
        scope.spawn(move || {
            if waited.recv_timeout(Duration::from_secs(10)).is_err() {
                return;
            }
            // The revision moves once the drain writes a listed file out:
            // the listing is over.
            let until = Instant::now() + Duration::from_secs(20);
            let moved = || {
                let done = service.execute_control(&Request::Status(token));
                matches!(done.map(|done| done.reply), Ok(Reply::Status(status))
                    if status.local.as_ref().is_some_and(|local| local.revision != before))
            };
            while !moved() {
                if Instant::now() >= until {
                    return;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            let mut tmp = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(mount.join("tmp"))
                .unwrap();
            tmp.write_all(&new_bytes).unwrap();
            fs::rename(mount.join("tmp"), mount.join("f")).unwrap();
            let _ = sent.send((tmp, Instant::now()));
        });
        go.send(()).unwrap();
        let done = rig.commit(token);
        let answered = Instant::now();
        let (tmp, at) = renamed
            .recv_timeout(Duration::from_secs(25))
            .expect("the writer renamed");
        assert!(at < answered, "NOT_REACHED: renamed after the Commit");
        match done {
            Ok(done) => {
                let tree = published_any(&rig, &done, "replaced");
                let seen = file(&tree, "f");
                assert!(
                    seen == old || seen == new,
                    "published f is neither the old nor the new file: {} bytes, {} new",
                    seen.len(),
                    seen.iter().filter(|&&byte| byte == b'n').count()
                );
            }
            Err(Failure::Commit(failed)) => {
                assert!(
                    failed.published.is_none() && failed.locally_settled,
                    "{failed:?}"
                );
            }
            Err(other) => panic!("unexpected refusal: {other:?}"),
        }
        // The writer is still open; the next Commit has its bytes.
        let done = rig.commit(token).expect("the next Commit");
        let tree = published_any(&rig, &done, "next");
        assert!(file(&tree, "f") == new, "the next Commit holds the new f");
        drop(tmp);
        finished = true;
    });
    assert!(finished);
    // A file renamed before a Commit's drain is drained under its new name:
    // no refusal.
    fs::rename(mount.join("held000"), mount.join("moved")).unwrap();
    held[0].write_all_at(b"M", 0).unwrap();
    let tree = published(&rig, token, "renamed before the Commit");
    assert_eq!(file(&tree, "moved")[0], b'M');
    drop(held);
    rig.unmount(&ready);
    rig.finish();
}
