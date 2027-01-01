//! A create of a name no machine has takes the machine's `start.lock`
//! before it records anything, so it makes the machine's folder first: a
//! new name must reach the provider, not fail on a lock file whose folder
//! does not exist. A folder holding only `start.lock` (what a create left
//! before it recorded the machine) is no machine: it neither shows in a
//! list nor makes the name `Exists`. Every failure leaves no folder, and a
//! name removed after a kept VM can be created again. A stand-in `limactl`
//! logs every command; no VM is used. One test, because it sets the
//! process's environment.
#![cfg(all(feature = "machine", target_os = "macos"))]
use layerfs_home::disk::{self, paths};
use layerfs_home::names::MachineName;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::state::Reason;
use layerfs_machine::{create, ensure_built_ins, list, record::machine::MachineRecord, remove};
use layerfs_machine::{MachineCreate, Related};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

fn none(_: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
    Ok(Vec::new())
}

fn free(_: &Path, _: &str) -> Result<(), SdkRefusal> {
    Ok(())
}

const RELATED: Related = Related {
    stores_on: none,
    sandboxes_on: none,
    hosted_on: none,
    can_remove: free,
    close_on: |_, _, _, _| Ok(layerfs_machine::Closed::default()),
    can_change: free,
};

fn listed(home: &Path) -> Vec<String> {
    let answer = list(home, false, RELATED).unwrap();
    let Some(SdkValue::List(items)) = answer.get("items") else {
        panic!("no items: {answer:?}");
    };
    items
        .iter()
        .filter_map(|item| item.get_text("machine").map(str::to_owned))
        .collect()
}

fn creates(root: &Path) -> usize {
    let calls = fs::read_to_string(root.join("calls")).unwrap_or_default();
    calls.lines().filter(|l| l.starts_with("create ")).count()
}

#[test]
fn a_new_name_is_created_and_a_failed_create_leaves_no_machine() {
    let root = std::env::temp_dir().join(format!("lfs-new-name-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("bin")).unwrap();
    // a stand-in limactl: `create` fails, and makes the instance (stopped)
    // first only while `keep` exists; `delete` removes it
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> '{root}/calls'
case "$1" in
  --version) echo 'limactl version 0.0-stand-in' ;;
  list) [ -f '{root}/made' ] && printf 'Stopped\t{root}/vm\n' ;;
  disk) ;;
  create) cat > /dev/null; stat -f %i '{root}/home/machine/dev/start.lock' > '{root}/inode'
    [ -e '{root}/home/machine/dev/retained.log' ] && touch '{root}/retained-kept'
    [ -f '{root}/keep' ] && touch '{root}/made'; echo 'stand-in create' >&2; exit 1 ;;
  delete) rm -f '{root}/made' ;;
  start) echo 'stand-in start' >&2; exit 1 ;;
esac
exit 0
"#,
        root = root.display()
    );
    let limactl = root.join("bin/limactl");
    fs::write(&limactl, script).unwrap();
    fs::set_permissions(&limactl, fs::Permissions::from_mode(0o755)).unwrap();
    // a build folder: its bundle is `bundle/linux-<arch>/`
    let build = root.join("build");
    let bundle = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
    fs::create_dir_all(&bundle).unwrap();
    for name in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
        fs::write(bundle.join(name), b"").unwrap();
    }
    fs::write(
        bundle.join("bundle.json"),
        r#"{"hash":"abcd","protocol":3}"#,
    )
    .unwrap();
    std::env::set_var("LAYERFS_BUILD", &build);
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var(
        "PATH",
        format!("{}:{}", root.join("bin").display(), path.to_string_lossy()),
    );
    let h = root.join("home");
    let id = disk::ensure(&h).unwrap().id;
    ensure_built_ins(&h, &id).unwrap();
    let folder = paths::machine_dir(&h, "dev");

    let request = MachineCreate {
        name: "dev".to_owned(),
        platform: "lima".to_owned(),
        cpus: None,
        memory: None,
        disk: None,
        image: None,
        os_image: Some("stock".to_owned()),
    };
    let mut sink = |_| {};
    let mut attempt = || create(&h, &mut Events::new(&mut sink), &request, RELATED).unwrap_err();

    // a new name reaches the provider; its failure before the VM existed
    // leaves no folder and no machine
    let failed = attempt();
    assert_eq!(failed.code, "Failed", "{failed:?}");
    assert!(
        failed.message.contains("limactl create failed"),
        "the create did not reach the provider: {failed:?}"
    );
    let made = failed.detail.get("vm_exists");
    assert_eq!(made, Some(&SdkValue::Bool(false)), "{failed:?}");
    assert_eq!(creates(&root), 1);
    assert!(!folder.exists(), "a failed create left its folder");
    assert!(!listed(&h).contains(&"dev".to_owned()));

    // a folder holding only `start.lock` is no machine: not listed, and
    // the name is not taken
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("start.lock"), b"").unwrap();
    assert!(!listed(&h).contains(&"dev".to_owned()));
    let failed = attempt();
    assert_ne!(failed.code, "Exists", "{failed:?}");
    assert!(
        failed.message.contains("limactl create failed"),
        "{failed:?}"
    );
    assert_eq!(creates(&root), 2);
    assert!(!folder.exists(), "a failed create left the folder it found");

    // a create waiting on the lock of a create that fails and removes the
    // folder with its lock goes on: it makes the folder again, takes the
    // new lock and reaches the provider (no ENOENT)
    fs::create_dir_all(&folder).unwrap();
    let first = layerfs_home::lock::entity::take(
        &folder.join("start.lock"),
        std::time::Duration::from_secs(5),
        "the first create",
    )
    .unwrap();
    let second = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let mut sink = |_| {};
            create(&h, &mut Events::new(&mut sink), &request, RELATED).unwrap_err()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!waiting.is_finished(), "the second create did not wait");
        assert_eq!(creates(&root), 2, "the second create did not wait");
        fs::remove_dir_all(&folder).unwrap();
        drop(first);
        waiting.join().unwrap()
    });
    assert!(
        second.message.contains("limactl create failed"),
        "the second create did not go on: {second:?}"
    );
    assert_eq!(creates(&root), 3);
    assert!(!folder.exists());

    // a create whose VM was made keeps it as broken `failed`; the machine
    // is removed, and its name created again
    fs::write(root.join("keep"), b"").unwrap();
    let kept = attempt();
    assert_eq!(kept.detail.get("vm_exists"), Some(&SdkValue::Bool(true)));
    let record = MachineRecord::of(&h, "dev").unwrap();
    assert_eq!(record.reason(), Some(Reason::Failed), "{record:?}");
    assert!(listed(&h).contains(&"dev".to_owned()));
    let name = MachineName::parse("dev").unwrap();
    remove(&h, &name, RELATED, &mut Events::new(&mut |_| {})).unwrap();
    assert!(!folder.exists(), "a removed machine kept its folder");
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    assert!(
        calls.lines().any(|l| l.starts_with("delete --force")),
        "{calls}"
    );
    fs::remove_file(root.join("keep")).unwrap();
    let mut sink = |_| {};
    let again = create(&h, &mut Events::new(&mut sink), &request, RELATED).unwrap_err();
    assert!(again.message.contains("limactl create failed"), "{again:?}");
    assert_eq!(creates(&root), 5);
    assert!(!folder.exists());

    // a dead create whose VM the provider does not hold is taken over: the
    // folder is cleared but for the lock the create holds, and the create
    // runs again
    let dead = |made: bool| {
        if made {
            fs::write(root.join("made"), b"").unwrap();
        }
        let op = SdkValue::map([
            ("id", SdkValue::text("op-00000000000000bb")),
            ("name", SdkValue::text("machine.create")),
            ("phase", SdkValue::text("boot")),
            ("args", SdkValue::Null),
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(true)),
        ]);
        let lasting = SdkValue::map([("port", SdkValue::Int(45678))]);
        let fields = [
            ("v", SdkValue::Int(disk::RECORD_VERSION)),
            ("name", SdkValue::text("dev")),
            ("platform", SdkValue::text("lima")),
            (
                "vm_name",
                SdkValue::text(layerfs_machine::vm_name(&id, "dev")),
            ),
            ("lasting", lasting),
            ("op", op),
        ];
        disk::write_record(&paths::machine_record(&h, "dev"), &SdkValue::map(fields)).unwrap();
        fs::write(folder.join("retained.log"), b"old").unwrap();
    };
    dead(false);
    fs::write(folder.join("start.lock"), b"").unwrap();
    let lock_file = fs::metadata(folder.join("start.lock")).unwrap().ino();
    let mut sink = |_| {};
    let taken = create(&h, &mut Events::new(&mut sink), &request, RELATED).unwrap_err();
    assert!(taken.message.contains("limactl create failed"), "{taken:?}");
    assert_eq!(creates(&root), 6);
    // the takeover cleared the old folder but its lock: a waiter on it
    // stays on the file the create holds
    let during = fs::read_to_string(root.join("inode")).unwrap();
    assert_eq!(
        during.trim(),
        lock_file.to_string(),
        "the lock file was replaced"
    );
    assert!(
        !root.join("retained-kept").exists(),
        "the takeover kept the old folder's files"
    );
    assert!(!folder.exists(), "a failed takeover left the folder");

    // a dead create whose VM the provider holds is started again, with the
    // same settings only
    dead(true);
    let mut sink = |_| {};
    let wider = MachineCreate {
        cpus: Some(7),
        ..request
    };
    let differs = create(&h, &mut Events::new(&mut sink), &wider, RELATED).unwrap_err();
    assert_eq!(differs.code, "Exists", "{differs:?}");
    assert!(differs.message.contains("cpus"), "{differs:?}");
    let mut sink = |_| {};
    let request = MachineCreate {
        cpus: None,
        ..wider
    };
    let retried = create(&h, &mut Events::new(&mut sink), &request, RELATED).unwrap_err();
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    assert!(
        calls.lines().any(|l| l.starts_with("start")),
        "{retried:?} {calls}"
    );
    assert_eq!(creates(&root), 6, "a retry makes no VM");
    assert!(paths::machine_record(&h, "dev").exists());

    std::env::set_var("PATH", path);
    std::env::remove_var("LAYERFS_BUILD");
    fs::remove_dir_all(root).unwrap();
}
