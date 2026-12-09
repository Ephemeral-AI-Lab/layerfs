//! A namespaces Sandbox started again in the run folder it had
//! (`relaunch_with_binds`, a `machine start`'s revive over a worker of
//! another build): its root's writable layer and home are what it left,
//! and a start again that is refused (its private root still holds
//! something, or a folder it would reuse is a link) changes none of it.
//! It needs root, `/dev/fuse` and cgroup v2 (not `lifecycle`'s
//! `user.max_user_namespaces=0`, which only its isolation checks read, so
//! it also runs in a machine's worker container); without them it says why
//! and returns, and the run is not proof.
#![cfg(target_os = "linux")]
use crate::lifecycle::{run, Fixture};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

/// Why these checks cannot run here, if they cannot.
fn unavailable() -> Option<String> {
    if !nix::unistd::Uid::effective().is_root() {
        return Some("not root".into());
    }
    if !Path::new("/dev/fuse").exists() {
        return Some("no /dev/fuse".into());
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return Some("no cgroup v2".into());
    }
    None
}

#[test]
fn a_sandbox_starts_again_over_the_root_and_home_it_kept() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED namespaces revive: {reason}");
        return;
    }
    let fixture = Fixture::new("revive");
    let provider = fixture.provider().unwrap();
    let mut first = fixture.launch(&provider, "sandbox-1").unwrap();
    let (code, _, err) = run(&first, &["/bin/sh", "-c", "echo home > kept"], &[]);
    assert_eq!(code, 0, "{err}");
    first.stop(1).unwrap();
    // its cgroup goes, its folder stays
    first.release().unwrap();
    drop(first);
    let directory = fixture.directory("sandbox-1");
    fs::write(directory.join("rootfs/upper/upper-kept"), "upper\n").unwrap();

    let bind = || vec![fixture.store_bind()];
    let mut again = provider
        .relaunch_with_binds(fixture.request("sandbox-1"), bind())
        .unwrap();
    let (code, out, err) = run(&again, &["/bin/cat", "kept"], &[]);
    assert_eq!((code, out.as_str()), (0, "home\n"), "{err}");
    let (code, out, err) = run(&again, &["/bin/cat", "/upper-kept"], &[]);
    assert_eq!((code, out.as_str()), (0, "upper\n"), "{err}");
    again.stop(1).unwrap();
    again.delete().unwrap();
    assert!(!directory.exists());
}

#[test]
fn a_refused_start_again_keeps_what_the_sandbox_had() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED namespaces revive: {reason}");
        return;
    }
    let fixture = Fixture::new("revive-refused");
    let provider = fixture.provider().unwrap();
    let mut first = fixture.launch(&provider, "sandbox-1").unwrap();
    let (code, _, err) = run(&first, &["/bin/sh", "-c", "echo home > kept"], &[]);
    assert_eq!(code, 0, "{err}");
    first.stop(1).unwrap();
    first.release().unwrap();
    drop(first);
    let directory = fixture.directory("sandbox-1");
    let upper = directory.join("rootfs/upper/upper-kept");
    fs::write(&upper, "upper\n").unwrap();
    let home = directory.join("tmp/kept");
    assert_eq!(fs::read_to_string(&home).unwrap(), "home\n");
    let bind = || vec![fixture.store_bind()];

    // its private root holds something: something may still hold it
    let mut root = directory.clone().into_os_string();
    root.push(".root");
    let stray = Path::new(&root).to_owned().join("stray");
    fs::write(&stray, "").unwrap();
    let refused = provider
        .relaunch_with_binds(fixture.request("sandbox-1"), bind())
        .expect_err("started again over a root that is not empty");
    assert!(
        format!("{:?}", refused.cause).contains("not empty"),
        "{refused:?}"
    );
    fs::remove_file(&stray).unwrap();
    assert_eq!(fs::read_to_string(&upper).unwrap(), "upper\n");
    assert_eq!(fs::read_to_string(&home).unwrap(), "home\n");

    // a folder it would reuse is a link out of its directory: refused, and
    // nothing is written through it
    let work = directory.join("rootfs/work");
    let outside = fixture.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::remove_dir_all(&work).unwrap();
    symlink(&outside, &work).unwrap();
    let refused = provider
        .relaunch_with_binds(fixture.request("sandbox-1"), bind())
        .expect_err("started again through a link");
    assert!(
        format!("{:?}", refused.cause).contains("no directory"),
        "{refused:?}"
    );
    // what it made before the refusal never ran: nothing to stop
    drop(refused);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(fs::read_to_string(&upper).unwrap(), "upper\n");
    assert_eq!(fs::read_to_string(&home).unwrap(), "home\n");

    // put right, it starts again over the same root and home
    fs::remove_file(&work).unwrap();
    fs::create_dir(&work).unwrap();
    let mut again = provider
        .relaunch_with_binds(fixture.request("sandbox-1"), bind())
        .unwrap();
    let (code, out, err) = run(&again, &["/bin/cat", "kept", "/upper-kept"], &[]);
    assert_eq!((code, out.as_str()), (0, "home\nupper\n"), "{err}");
    again.stop(1).unwrap();
    again.delete().unwrap();
}
