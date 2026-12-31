//! An unsettled install breaks the default mount. Discard can end it.
//!
//! There is no install fault hook. The only lever from outside is the
//! overlay page quota: the install is one overlay transaction (state row,
//! RETIRE enqueue), so the overlay is filled to `ENOSPC` through the mount
//! and a few pages are freed before each Commit, hoping the capture and
//! construction fit and the install's enqueue does not. A run that never
//! sees a published Commit with phase `Install` is NOT_REACHED.
use crate::{bounded_commit, bounded_unmount, quota, refusal_text, rig, rig::root, rw, PAGE};
use layerfs_daemon::workspace::Failure;
use std::{fs, os::unix::fs::FileExt};

#[test]
#[ignore = "precondition never reached: no install fault hook exists, so a default-mount install failure after publication cannot be made; run explicitly with --ignored"]
fn default_install_failure_then_discard() {
    let rig = rig::Rig::profiled("wb4-default-install", quota(96), crate::base);
    let a = rig.mount(4);
    let mount = root(&a).to_path_buf();
    let page = vec![0x5au8; PAGE];
    let mut seen = Vec::new();
    let mut reached = false;
    for k in 0..16usize {
        let path = mount.join(format!("fill{k}.bin"));
        let file = rw(&path);
        let mut offset = 0u64;
        let mut stop = String::new();
        while offset < (64 << 20) {
            match file.write_at(&page, offset) {
                Ok(n) => offset += n as u64,
                Err(error) => {
                    stop = format!("{error}");
                    break;
                }
            }
        }
        let freed = (k as u64 % 8) * PAGE as u64;
        let cut = file.set_len(offset.saturating_sub(freed));
        drop(file);
        let tiny = fs::write(mount.join(format!("tiny{k}")), b"t");
        let done = bounded_commit(&rig, a.token, &format!("s10 commit {k}"));
        let text = refusal_text(&done);
        seen.push(format!(
            "{k}: filled {offset} ({stop}), freed {freed} {cut:?}, tiny {tiny:?} -> {}",
            text.chars().take(240).collect::<String>()
        ));
        if let Err(Failure::Commit(failed)) = &done {
            if format!("{:?}", failed.phase) == "Install" && failed.published.is_some() {
                reached = true;
                break;
            }
        }
        let _ = fs::remove_file(&path);
        let _ = bounded_commit(&rig, a.token, &format!("s10 reset {k}"));
    }
    for line in &seen {
        println!("WB4 s10: {line}");
    }
    if !reached {
        let _ = rig.harness.try_unmount(a.token);
        rig.finish();
        panic!("NOT_REACHED: no default-mount install failure after publication");
    }
    let status = rig.harness.status(a.token);
    assert!(status.broken.is_some() && status.published.is_some());
    let later = bounded_commit(&rig, a.token, "s10 later");
    assert!(matches!(later, Err(Failure::Kernel(k)) if k.phase == "workspace:broken"));
    let after = rig.harness.status(a.token);
    assert_eq!(
        (
            after.activity,
            &after.binding,
            &after.published,
            &after.broken
        ),
        (
            status.activity,
            &status.binding,
            &status.published,
            &status.broken
        )
    );
    let discard = bounded_unmount(&rig, a.token, "s10 discard").unwrap();
    assert!(
        matches!(discard.reply, layerfs_protocol::daemon::Reply::ForceUnmounted(done) if done.token == a.token)
    );
    rig.finish();
}
