//! A real standalone launcher has already exited. Check the actual GC rows
//! independently, including their operation identities, after losing its
//! service. This test never uses a process name alone to choose a victim.
use super::{cli, new_root, provision, stdin_command, wait_for_idle, View, PROJECT};
use crate::live::{interrupt_test_service, registrations};
use layerfs_history::GcIntent;
use layerfs_protocol::sdk::hex;
use std::{fs, os::windows::fs::OpenOptionsExt};

fn entry(view: &View<'_>) -> GcIntent {
    let mut rows = registrations(view.root).into_iter().filter(|row| {
        row.workspace
            .is_some_and(|ws| view.id == format!("host:{}", hex(&ws)))
    });
    let row = rows.next().expect("expected CLI-owned mount");
    assert!(rows.next().is_none());
    assert!(!row.uncertain);
    assert_eq!(
        row.owner_boot,
        Some(format!("boot:unknown:ws:{}", &view.id[5..]))
    );
    row
}

fn stop(view: &View<'_>) -> GcIntent {
    let row = entry(view);
    let (pid, instance) = row
        .owner_runtime
        .as_deref()
        .unwrap()
        .strip_prefix("pid:")
        .unwrap()
        .split_once("@windows-nfs:")
        .unwrap();
    let pid = pid.parse::<u32>().unwrap();
    assert_ne!(pid, 0);
    assert_eq!(instance.len(), 64);
    let home = layerfs_home::disk::root::home(Some(view.root)).unwrap();
    let place =
        layerfs_home::secret::windows::ControllerRecords::open(&home, &view.id[5..]).unwrap();
    let (client, binding) = place.open_binding().unwrap();
    let proof = binding
        .get()
        .get("registration")
        .expect("this test needs a current CLI binding");
    assert!(binding.get().get_text("path") == view.share.to_str());
    assert!(matches!(
        binding.get().get_int("nfs_port"),
        Some(1024..=65535)
    ));
    assert!(binding.get().get_bool("late_umnt"));
    for field in ["registration", "path", "nfs_port", "late_umnt"] {
        assert!(client.get(field).is_none());
    }
    assert!(client.get_text("instance") == Some(instance));
    assert_eq!(proof.get_int("pid"), Some(i64::from(pid)));
    assert!(proof.get_text("operation") == Some(hex(&row.op_id).as_str()));
    layerfs_home::secret::wipe::value(client);
    interrupt_test_service(pid, || {
        view.run("status", &[], None);
        assert_eq!(entry(view), row);
        assert_eq!(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(view.records.join("runtime.guard"))
                .unwrap_err()
                .raw_os_error(),
            Some(32)
        );
    });
    row
}

fn kept(view: &View<'_>) -> [Vec<u8>; 3] {
    [
        view.records.join("client.dpapi"),
        view.records.join("binding.dpapi"),
        view.records
            .join("runtime")
            .join(format!("{}.sqlite", view.namespace)),
    ]
    .map(|p| {
        let bytes = fs::read(p).unwrap();
        assert!(!bytes.is_empty());
        bytes
    })
}

#[test]
#[ignore = "private NTFS, two native NFS services and test-only PowerShell"]
fn remount_releases_only_the_dead_registration() {
    let (root, initial) = provision(&new_root());
    let dead = View::mount(&root, true);
    dead.write("saved.txt", b"published");
    let attempt = "3246b3007e59435eabc15a4c945a49c7";
    let saved = stdin_command(
        &root,
        &[
            "workspace",
            "commit",
            &dead.id,
            "--attempt",
            attempt,
            "--flush-files-stdin",
        ],
        br#"["saved.txt"]"#,
        None,
    );
    let head = saved.get_text("commit").unwrap();
    assert_ne!(head, initial);
    dead.write("pending.txt", b"only in the lost overlay");
    dead.drain("pending.txt");
    let live = View::mount(&root, true);
    assert_eq!(live.head, head);
    let peer = entry(&live);
    assert_eq!(registrations(&root).len(), 2);
    live.write("peer.txt", b"still active");
    // Hold a separate reader through the owner's exit. A later standalone
    // mount has to establish loss using the original guard and receipt.
    let blocker = fs::File::open(dead.records.join("runtime.guard")).unwrap();
    let lost = stop(&dead);
    let retained = kept(&dead);
    dead.run("status", &[], Some("Unavailable"));
    let lookup = cli(
        &root,
        &["commit", "get", PROJECT, "--attempt", attempt],
        None,
    );
    assert_eq!(lookup.get_text("commit"), Some(head));
    assert_eq!(entry(&dead), lost);
    assert_eq!(entry(&live), peer);
    assert!(!dead.records.join("release.dpapi").try_exists().unwrap());
    println!("CHECK status and Commit lookup preserved both registrations after service loss");
    drop(blocker);
    let fresh = View::mount(&root, false);
    assert_eq!(fresh.head, head);
    assert_eq!(registrations(&root).len(), 2);
    assert_eq!(entry(&live), peer);
    assert_ne!(entry(&fresh).op_id, lost.op_id);
    assert!(dead.records.join("release.dpapi").is_file());
    assert!(!live.records.join("release.dpapi").try_exists().unwrap());
    assert!(kept(&dead) == retained);
    assert_eq!(
        fs::read(fresh.share.join("saved.txt")).unwrap(),
        b"published"
    );
    assert!(!fresh.share.join("pending.txt").try_exists().unwrap());
    assert!(!fresh.share.join("peer.txt").try_exists().unwrap());
    assert_eq!(
        fs::read(live.share.join("peer.txt")).unwrap(),
        b"still active"
    );
    println!("CHECK remount released exactly the lost operation and kept peer, Commit and overlay");
    fresh.drain("saved.txt");
    fresh.unmount();
    assert_eq!(registrations(&root), [peer]);
    live.drain("peer.txt");
    live.unmount();
    wait_for_idle();
    assert!(registrations(&root).is_empty());
    assert!(kept(&dead) == retained);
    println!("CHECK fresh and surviving mounts closed independently, zero registrations left");
}

#[test]
#[ignore = "private NTFS, active native NFS client and test-only PowerShell"]
fn peer_release_unblocks_a_fresh_client_after_losing_the_owner() {
    check_lost_client(false);
}

#[test]
#[ignore = "private NTFS, active native NFS client and test-only PowerShell"]
fn unavailable_unmount_hands_off_the_lost_client_before_a_new_mount() {
    check_lost_client(true);
}

fn check_lost_client(unmount_first: bool) {
    let (root, base) = provision(&new_root());
    let old = View::mount(&root, true);
    old.write("pending", b"no publication");
    // The original observer cannot settle the held registration. Do
    // not confirm client closure. The next command must verify the loss.
    let held = fs::File::open(old.records.join("runtime.guard")).unwrap();
    let lost = stop(&old);
    wait_for_idle();
    assert_eq!(entry(&old), lost);
    let saved = kept(&old);
    assert!(!old.records.join("release.dpapi").try_exists().unwrap());
    assert!(!old.records.join("drain.dpapi").try_exists().unwrap());
    drop(held);

    if unmount_first {
        // The CLI helper bounds both process exit and output EOF. The
        // observer must stay independent of the failed call's pipes.
        let refusal = old.run("unmount", &[], Some("Unavailable"));
        assert!(refusal.get("unmounted").is_none());
        assert!(registrations(&root).is_empty());
        assert!(old.records.join("release.dpapi").is_file());
        assert!(kept(&old) == saved);
    }
    let fresh = View::mount(&root, true);
    assert_eq!(fresh.head, base);
    assert_eq!(registrations(&root), [entry(&fresh)]);
    assert!(old.records.join("release.dpapi").is_file());
    assert!(!fresh.share.join("pending").try_exists().unwrap());
    fresh.write("new", b"another client");
    fresh.drain("new");
    assert!(old.records.join("drain.dpapi").is_file());
    assert!(!fresh.records.join("drain.dpapi").try_exists().unwrap());
    fresh.unmount();
    wait_for_idle();
    assert!(registrations(&root).is_empty());
    assert!(kept(&old) == saved);
    println!(
        "CHECK fresh client drained independently after a one-shot handoff, lost bytes retained"
    );
}

fn closed(root: &std::path::Path) -> View<'_> {
    let dead = View::mount(root, true);
    dead.write("data.txt", b"client no longer owns this export");
    dead.drain("data.txt");
    dead
}

#[test]
#[ignore = "private NTFS, Windows NFS and test-only PowerShell"]
fn unavailable_unmount_needs_sole_access() {
    let (root, _) = provision(&new_root());
    let dead = closed(&root);
    let busy = fs::File::open(dead.records.join("runtime.guard")).unwrap();
    let lost = stop(&dead);
    wait_for_idle();
    let retained = kept(&dead);
    dead.run("unmount", &[], Some("Unavailable"));
    assert_eq!(registrations(&root), [lost]);
    assert!(!dead.records.join("release.dpapi").try_exists().unwrap());
    assert!(!dead.records.join("drain.dpapi").try_exists().unwrap());
    drop(busy);
    println!("CHECK an unavailable endpoint with a held guard was insufficient");
    let failure = dead.run("unmount", &[], Some("Unavailable"));
    assert!(failure.get("unmounted").is_none());
    assert!(registrations(&root).is_empty());
    let claim = fs::read(dead.records.join("release.dpapi")).unwrap();
    assert!(!claim.is_empty());
    assert!(kept(&dead) == retained);
    assert_eq!(fs::read_dir(root.join("windows-nfs")).unwrap().count(), 1);
    wait_for_idle();
    println!("CHECK lost registration settled without reporting unmount or replacing the service");
}

#[test]
#[ignore = "private NTFS, Windows NFS and test-only PowerShell"]
fn replaced_empty_guard_is_not_exit_evidence() {
    let (root, _) = provision(&new_root());
    let dead = closed(&root);
    let path = dead.records.join("runtime.guard");
    let blocker = fs::File::open(&path).unwrap();
    let lost = stop(&dead);
    wait_for_idle();
    drop(blocker);
    let retained = kept(&dead);
    let original = dead.records.join("original.guard");
    assert!(!original.try_exists().unwrap());
    fs::rename(&path, &original).unwrap();
    drop(fs::File::create_new(&path).unwrap());
    assert_eq!(fs::read(&path).unwrap(), fs::read(&original).unwrap());
    dead.run("unmount", &[], Some("Unavailable"));
    assert_eq!(registrations(&root), [lost]);
    assert!(!dead.records.join("release.dpapi").try_exists().unwrap());
    assert!(kept(&dead) == retained);
    wait_for_idle();
    println!("CHECK byte-identical replacement guard left the original registration protected");
}

#[test]
#[ignore = "private NTFS, active native NFS client and test-only PowerShell"]
fn exact_child_exit_needs_no_further_command() {
    let (root, base) = provision(&new_root());
    let view = View::mount(&root, true);
    view.write("only-here.bin", b"not committed");
    assert_eq!(
        fs::read(view.share.join("only-here.bin")).unwrap(),
        b"not committed"
    );
    assert_eq!(registrations(&root).len(), 1);
    assert!(!view.records.join("release.dpapi").try_exists().unwrap());
    stop(&view);
    let retained = kept(&view);
    // The service and its private owner both pin the service executable.
    // Nothing below issues a CLI call before the independent catalog read.
    wait_for_idle();
    assert!(registrations(&root).is_empty());
    assert!(view.records.join("release.dpapi").is_file());
    assert!(kept(&view) == retained);
    println!("CHECK owner released the lost registration without a second CLI invocation");
    view.run("status", &[], Some("Unavailable"));
    let fresh = View::mount(&root, true);
    assert_eq!(fresh.head, base);
    assert!(!fresh.share.join("only-here.bin").try_exists().unwrap());
    assert!(kept(&view) == retained);
    assert_eq!(registrations(&root), [entry(&fresh)]);
    fresh.write("witness", b"fresh");
    fresh.drain("witness");
    fresh.unmount();
    wait_for_idle();
    assert!(registrations(&root).is_empty());
    println!("CHECK live loss left the initial head intact and uncommitted bytes private");
}

#[test]
#[ignore = "private NTFS, two Windows NFS services and test-only PowerShell"]
fn cold_start_settles_two_abandoned_entries() {
    let (root, base) = provision(&new_root());
    let one = closed(&root);
    let two = closed(&root);
    let holds =
        [&one, &two].map(|view| fs::File::open(view.records.join("runtime.guard")).unwrap());
    let a = stop(&one);
    let b = stop(&two);
    wait_for_idle();
    let snapshots = [kept(&one), kept(&two)];
    assert_eq!(registrations(&root).len(), 2);
    assert_eq!(entry(&one), a);
    assert_eq!(entry(&two), b);
    assert_ne!(a.op_id, b.op_id);
    drop(holds);
    let next = View::mount(&root, true);
    assert_eq!(next.head, base);
    assert_eq!(registrations(&root), [entry(&next)]);
    for (view, before) in [&one, &two].into_iter().zip(snapshots) {
        assert!(view.records.join("release.dpapi").is_file());
        assert!(kept(view) == before);
    }
    println!(
        "CHECK a fresh command settled two dead service registrations and preserved both overlays"
    );
    next.write("other.bin", b"fresh");
    next.drain("other.bin");
    next.unmount();
    wait_for_idle();
    assert!(registrations(&root).is_empty());
}

#[test]
#[ignore = "private NTFS, Windows NFS and test-only PowerShell"]
fn changed_or_uncertain_registration_cannot_be_released() {
    use layerfs_history::HistoryCatalog;
    use layerfs_home::{disk, names::ProjectRef};
    use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
    use layerfs_protocol::DaemonStore;
    use layerfs_store::backend::sqlite::installed;
    let (root, _) = provision(&new_root());
    let view = closed(&root);
    let hold = fs::File::open(view.records.join("runtime.guard")).unwrap();
    let original = stop(&view);
    wait_for_idle();
    let retained = kept(&view);
    let home = disk::root::home(Some(&root)).unwrap();
    let project = ProjectRef::parse(PROJECT).unwrap();
    let DaemonStore::Sqlite {
        locator,
        install: Some(manifest),
    } = installed(&home, &project).unwrap()
    else {
        panic!("test Store")
    };
    let handles = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(std::path::Path::new(&locator))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &manifest.binding,
        manifest.cursor_key,
    )
    .unwrap();
    // This handle can see the original row. Change one expected predicate
    // at a time while keeping the operation id and both owner tokens intact.
    for i in 0..4 {
        let mut wrong = original.clone();
        match i {
            0 => wrong.workspace.as_mut().unwrap()[0] ^= 1,
            1 => wrong.scope_id[1] ^= 1,
            2 => wrong.branch = Some("other".into()),
            _ => wrong.project = Some("other".into()),
        }
        assert!(!handles.release_lost_windows_mount(wrong).unwrap());
        assert_eq!(entry(&view), original);
    }
    assert!(handles.history.gc_mark_uncertain(&original.op_id).unwrap());
    // Simulate the old read reaching the write after the row changed.
    assert!(!handles
        .release_lost_windows_mount(original.clone())
        .unwrap());
    drop(handles);
    drop(hold);
    let mut uncertain = original;
    uncertain.uncertain = true;
    assert_eq!(registrations(&root), [uncertain.clone()]);
    view.run("unmount", &[], Some("Unavailable"));
    assert_eq!(registrations(&root), [uncertain]);
    assert!(!view.records.join("release.dpapi").try_exists().unwrap());
    assert!(kept(&view) == retained);
    println!(
        "CHECK wrong Workspace, scope, names and state change at write all kept the registration"
    );
}

#[test]
#[ignore = "private NTFS, Windows NFS client and test-only PowerShell"]
fn legacy_offer_and_unanswered_claim_stay_protected() {
    use layerfs_home::{disk, secret::windows::ControllerRecords};
    use layerfs_protocol::sdk::SdkValue;

    let (root, base) = provision(&new_root());
    let legacy = closed(&root);
    let claimed = closed(&root);
    let home = disk::root::home(Some(&root)).unwrap();
    let holds =
        [&legacy, &claimed].map(|view| fs::File::open(view.records.join("runtime.guard")).unwrap());
    let a = stop(&legacy);
    let b = stop(&claimed);
    wait_for_idle();
    drop(holds);

    // Preserve the current offer. Seal the same namespace and mount in
    // the earlier two-field format, using the original Home and user.
    let place = ControllerRecords::open(&home, &legacy.id[5..]).unwrap();
    let (client, binding) = place.open_binding().unwrap();
    let original = legacy.records.join("original.dpapi");
    let binding_path = legacy.records.join("binding.dpapi");
    let bytes = fs::read(&binding_path).unwrap();
    let old = SdkValue::map(
        ["namespace", "mount"].map(|field| (field, binding.get().get(field).unwrap().clone())),
    );
    assert!(!original.try_exists().unwrap());
    fs::rename(&binding_path, &original).unwrap();
    place.save_binding(&old).unwrap();
    let loaded = place.load().unwrap();
    assert!(loaded == client);
    layerfs_home::secret::wipe::value(client);
    layerfs_home::secret::wipe::value(loaded);

    // The claim could have lost its reply on either side of COMMIT.
    // An intact row gives no other controller permission to repeat it.
    let place = ControllerRecords::open(&home, &claimed.id[5..]).unwrap();
    place.claim_release(&hex(&b.op_id)).unwrap();
    let claim = claimed.records.join("release.dpapi");
    let existing = fs::read(&claim).unwrap();
    // Even a valid binding and the original operation cannot recreate
    // the one live claim that could authorize a later observer.
    assert!(place.claim_release(&hex(&b.op_id)).is_err());
    let before = [kept(&legacy), kept(&claimed)];
    legacy.run("unmount", &[], Some("Unavailable"));
    claimed.run("unmount", &[], Some("Unavailable"));
    let fresh = View::mount(&root, true);
    assert_eq!(fresh.head, base);
    assert_eq!(registrations(&root).len(), 3);
    assert_eq!(entry(&legacy), a);
    assert_eq!(entry(&claimed), b);
    assert!(!legacy.records.join("release.dpapi").try_exists().unwrap());
    assert!(fs::read(&original).unwrap() == bytes);
    assert!(fs::read(&claim).unwrap() == existing);
    assert!(!legacy.records.join("drain.dpapi").try_exists().unwrap());
    assert!(!claimed.records.join("drain.dpapi").try_exists().unwrap());
    assert!([kept(&legacy), kept(&claimed)] == before);
    println!("CHECK old binding stayed readable and an unanswered claim was not replayed");
    fresh.write("independent", b"fresh writes");
    fresh.drain("independent");
    fresh.unmount();
    wait_for_idle();
    assert_eq!(registrations(&root).len(), 2);
    assert_eq!(entry(&legacy), a);
    assert_eq!(entry(&claimed), b);
}
