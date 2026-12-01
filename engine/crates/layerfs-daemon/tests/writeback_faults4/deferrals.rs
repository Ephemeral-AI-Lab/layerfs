//! Two deferrals in a row: a writeback Workspace's merged Commit is
//! published and not installed; late rows fold it back (merge base: the
//! first capture's candidate) and the continued merged Commit is published
//! and not installed again, before any install; late rows fold that back
//! too (merge base: the second capture's candidate), and the final Commit
//! must publish exactly the second publication plus what A did since. A
//! stale first merge base would bring back `newK.txt`, which A created
//! after the first deferral (so the second publication holds it) and
//! deleted after the second.
//!
//! One writeback Workspace A runs every attempt (one race file each): B
//! changes `race/fK` and publishes, A writes a scratch file and commits
//! while a thread opens A's `race/fK` after an adaptive delay. A deferral
//! with no fold-back pending starts a chain (A then writes `newK.txt` and
//! late bytes through the late descriptor); a deferral inside a chain is
//! the second one. An attempt that installs ends the chain.
use crate::{
    check, clean, commit_through, conflict_of, del, head_tree, late_append, line1, live_conflict,
    outcome, rig, rig::root, set, Window, MERGED_LATE, RACE_FILES,
};
use std::{
    fs,
    time::{Duration, Instant},
};

const TOTAL: Duration = Duration::from_secs(80);

#[test]
#[ignore = "precondition rarely reached: two deferrals in a row came once in a separate run and not in a whole-area run; run explicitly with --ignored"]
fn two_deferrals_then_final_commit() {
    let rig = rig::Rig::built("wb4-two-deferrals", crate::base);
    let b = rig.mount(2);
    let a = rig.mount_writeback(1);
    let started = Instant::now();
    // [no fold-back pending, inside a chain]
    let mut windows = [Window::default(), Window::default()];
    let mut chain: Option<usize> = None;
    let mut attempts = Vec::new();
    let mut reached = None;
    let mut deferrals = 0;
    for k in 0..RACE_FILES {
        if started.elapsed() > TOTAL {
            break;
        }
        let w = usize::from(chain.is_some());
        let delay = windows[w].delay(k);
        fs::write(
            root(&a).join(format!("own/scratch{k:03}")),
            format!("s{k}\n"),
        )
        .unwrap();
        let (done, took, fd) = crate::race_round(&rig, &a, &b, k, delay, &line1);
        windows[w].took(took);
        attempts.push(format!(
            "{k} chain {chain:?}: {delay:?} -> {}",
            outcome(&done)
        ));
        match live_conflict(&done) {
            Some(true) => {
                deferrals += 1;
                if let Some(first) = chain {
                    reached = Some((fd, first, k));
                    break;
                }
                // The first deferral: newK.txt and late bytes over fK.
                fs::write(root(&a).join(format!("new{k:03}.txt")), b"new\n").unwrap();
                late_append(fd, b"A-late\n");
                chain = Some(k);
            }
            Some(false) => {
                windows[w].refused(delay);
                drop(fd);
            }
            None => {
                if done.is_err() || conflict_of(&done).is_some() {
                    for line in &attempts {
                        println!("WB4 s5: {line}");
                    }
                    panic!("s5 attempt {k}: unexpected answer {}", outcome(&done));
                }
                windows[w].merged(delay);
                chain = None;
                drop(fd);
            }
        }
    }
    for line in &attempts {
        println!("WB4 s5: {line}");
    }
    let Some((fd2, first, second)) = reached else {
        let _ = rig.harness.try_unmount(a.token);
        rig.harness.unmount(&b);
        rig.finish();
        panic!(
            "NOT_REACHED: no second deferral in {:?} ({} attempts, {deferrals} deferrals)",
            started.elapsed(),
            attempts.len()
        );
    };
    println!("WB4 s5: second deferral at {second}, chain from {first}");
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    // The second publication holds the first fold-back's merge.
    let f1 = format!("race/f{first:03}");
    let new = format!("new{first:03}.txt");
    if model.get(&f1).map(|e| e.1.as_slice()) != Some(MERGED_LATE) {
        problems.push(format!(
            "second publication's {f1}: {:?}",
            model
                .get(&f1)
                .map(|e| String::from_utf8_lossy(&e.1).into_owned())
        ));
    }
    if !model.contains_key(&new) {
        problems.push(format!("second publication lacks {new}"));
    }
    // After the second deferral: delete newK.txt, late bytes over f(second).
    fs::remove_file(root(&a).join(&new)).unwrap();
    del(&mut model, &new);
    late_append(fd2, b"A-late2\n");
    set(
        &mut model,
        &format!("race/f{second:03}"),
        b"L1-B\nl2\nl3\nA-late2\n",
    );
    let (done, answers) = commit_through(&rig, a.token, 3, "s5 final");
    println!(
        "WB4 s5: final answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if !clean(&done) {
        problems.push(format!(
            "final Commit: {answers:?} {:?}",
            conflict_of(&done)
        ));
    }
    problems.extend(check(&rig, Some(&a), &model, "s5"));
    let _ = rig.harness.try_unmount(a.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s5: {problems:#?}");
}
