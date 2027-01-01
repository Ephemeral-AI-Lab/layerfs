//! A missing name is answered as a negative entry (#359 R4), which the kernel
//! keeps. Every namespace change through the mount makes the name visible at
//! once, and a merged install makes a name another Workspace added visible
//! after its Commit returns. How often the kernel asks again is not tested: it
//! drops kept names whenever anything on the machine makes it free memory.
#![cfg(target_os = "linux")]
use crate::mounted;
use crate::rig;
use layerfs_protocol::daemon::Reply;
use mounted::COMMAND;
use rig::{bash_in, passed, root, Rig};

#[test]
fn every_namespace_change_shows_at_once_after_a_missing_name() {
    let rig = Rig::new("issue359-negative-entries");
    let a = rig.mount(1);
    // Each kind of change that binds a name the kernel holds as missing; each
    // must be visible immediately.
    let script = "set -e
        ! stat new-file 2>/dev/null; printf one > new-file; test \"$(cat new-file)\" = one
        ! stat new-dir 2>/dev/null; mkdir new-dir; test -d new-dir
        ! stat new-dir/inner 2>/dev/null; printf two > new-dir/inner; test -f new-dir/inner
        ! stat new-link 2>/dev/null; ln -s new-file new-link; test \"$(cat new-link)\" = one
        ! stat new-hard 2>/dev/null; ln new-file new-hard; test \"$(stat -c %h new-file)\" = 2
        ! stat moved 2>/dev/null; mv new-hard moved; test -f moved; ! stat new-hard 2>/dev/null
        ! stat via-rename-dir 2>/dev/null; mkdir -p elsewhere; printf three > elsewhere/via-rename-dir
        mv elsewhere/via-rename-dir .; test \"$(cat via-rename-dir)\" = three
        rm new-file; ! stat new-file 2>/dev/null; printf four > new-file; test \"$(cat new-file)\" = four
        ! stat absent-name 2>/dev/null";
    passed(&bash_in(COMMAND, root(&a), script), "probes and changes");
    rig.unmount(&a);
    rig.finish();
}

#[test]
fn a_name_another_workspace_added_shows_after_the_merged_install() {
    let rig = Rig::new("issue359-negative-merge");
    let a = rig.mount(1);
    let b = rig.mount(2);
    // A caches the name as missing; B adds it and publishes first.
    passed(
        &bash_in(
            COMMAND,
            root(&a),
            "! stat from-b 2>/dev/null && ! stat from-b 2>/dev/null",
        ),
        "A sees from-b missing",
    );
    passed(
        &bash_in(COMMAND, root(&b), "printf bravo > from-b"),
        "B creates",
    );
    rig.committed(b.token, "B publishes from-b");
    // A has its own change, so its Commit merges with B's and installs the
    // merged root; the kernel's negative entry must not outlive that.
    passed(
        &bash_in(COMMAND, root(&a), "printf alpha > from-a"),
        "A creates",
    );
    let done = rig.commit(a.token).expect("A commits");
    assert!(
        matches!(
            done.reply,
            Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            }
        ),
        "A's Commit merges: {:?}",
        done.reply
    );
    passed(
        &bash_in(
            COMMAND,
            root(&a),
            "test \"$(cat from-b)\" = bravo && test \"$(cat from-a)\" = alpha",
        ),
        "A sees from-b after the merged install",
    );
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
}
