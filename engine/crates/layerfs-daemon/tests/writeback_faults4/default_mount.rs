//! A default (non-writeback) Workspace whose Commit is published and whose
//! install then fails, followed by a discarding unmount: it must be refused
//! exactly as at base `1bbcd8b05e` (`teardown/normal.rs` `admit_unmount`
//! ran `idle`, which refuses `LocalFailure` with `Custody { code: Unknown,
//! phase: "admission", detail: "original Commit custody retained" }`).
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
    let mut problems = Vec::new();
    let discard = bounded_unmount(&rig, a.token, true, "s10 discard");
    let text = refusal_text(&discard);
    println!("WB4 s10: discard -> {text}");
    let base_like = matches!(&discard, Err(Failure::Custody(refusal))
        if format!("{:?}", refusal.code) == "Unknown"
            && refusal.phase == "admission"
            && refusal.published.is_some()
            && refusal.detail == "original Commit custody retained");
    if !base_like {
        problems.push(format!(
            "discard of a default mount's retained custody: {text}"
        ));
    }
    let normal = bounded_unmount(&rig, a.token, false, "s10 normal");
    println!("WB4 s10: normal unmount -> {}", refusal_text(&normal));
    // The next Commit resolves the custody; then the mount can go.
    let resolved = bounded_commit(&rig, a.token, "s10 resolution");
    println!("WB4 s10: resolution -> {}", refusal_text(&resolved));
    let _ = rig.harness.try_unmount(a.token);
    rig.finish();
    assert!(problems.is_empty(), "s10: {problems:#?}");
}
