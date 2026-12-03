//! Inspect kind `workspaces` (layerfs-project#227 §1.3) through a real
//! worker (this build's server on a scratch root, in this process): the
//! worker reads one Sandbox's Workspace records under its root, and under
//! the inspect admission a worker whose permits are all taken answers
//! `Busy`, which `tree` shows as `workspaces_not_listed`, never an error.
//! Nothing is started: the Sandbox and its Workspace are record files, and
//! no Store is made (a sqlite Store needs a filesystem the kernel guard
//! admits, which a Sandbox's build folder is not).
use crate::worker_store::{until, SECRET};
use layerfs_home::disk::{paths, write_entity, write_record};
use layerfs_inspect::node::kind::Id;
use layerfs_inspect::tree::build::tree;
use layerfs_inspect::tree::workspaces::{ask, Listed};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// Sandbox `sb` on machine `box`, with a daemon of Store `shop`.
fn sandbox(home: &Path) {
    let record = SdkValue::map([
        ("name", t("sb")),
        ("machine", t("box")),
        ("id", t("runtime-1")),
        (
            "daemons",
            SdkValue::List(vec![SdkValue::map([
                ("store", t("shop")),
                ("state", t("started")),
            ])]),
        ),
    ]);
    write_entity(&paths::sandbox_record(home, "sb"), &record).unwrap();
}

/// Workspace `w1` of `shop/app` in Sandbox `sb`'s folder under the
/// worker's `root`.
fn workspace(root: &Path) {
    let id = "a".repeat(64);
    let record = SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("id", t(&id)),
        ("name", t("w1")),
        ("project", t("app")),
        ("store", t("shop")),
        ("branch", t("main")),
        ("path", t("/layerfs/workspaces/w1")),
    ]);
    let folder = paths::workspace_dir(root, "sb");
    std::fs::create_dir_all(&folder).unwrap();
    write_entity(&folder.join(format!("{id}.json")), &record).unwrap();
}

fn listed(daemon: &SdkValue) -> Vec<String> {
    match daemon.get("workspaces") {
        Some(SdkValue::List(rows)) => (rows.iter())
            .filter_map(|row| row.get_text("workspace").map(str::to_owned))
            .collect(),
        other => panic!("no workspaces: {other:?} in {daemon:?}"),
    }
}

#[test]
fn the_worker_lists_a_sandbox_s_workspaces_and_a_busy_one_leaves_them_not_listed() {
    let scratch =
        std::env::temp_dir().join(format!("layerfs-tree-workspaces-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let (home, root) = (scratch.join("home"), scratch.join("data"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    // machine `box`, recorded running (so its Sandbox is not blocked), and
    // its worker: this build's server on `root`, in this process
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let record = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-00000000-box")),
        ("state", t("running")),
    ]);
    write_record(&paths::machine_record(&home, "box"), &record).unwrap();
    let worker = SdkValue::map([("address", t(&address.to_string())), ("secret", t(SECRET))]);
    write_record(&paths::worker_record(&home, "box"), &worker).unwrap();
    let served = root.clone();
    std::thread::spawn(move || {
        layerfs_api::worker::serve::serve(listener, SECRET.to_owned(), served)
    });
    sandbox(&home);
    workspace(&root);
    // the worker reads them under its root; the home holds none
    assert!(!paths::workspace_dir(&home, "sb").exists());
    let found = ask(&home, "box", "sb").unwrap();
    assert_eq!(
        found,
        [Listed {
            name: "w1".to_owned(),
            store: Some("shop".to_owned()),
            project: Some("shop/app".to_owned()),
            branch: Some("main".to_owned()),
        }]
    );
    let daemon = Id::parse("daemon:sb/shop").unwrap();
    let full = tree(&home, &daemon, true).unwrap();
    assert_eq!(listed(&full), ["sb:w1"]);
    // a Sandbox the worker holds no folder of has none
    assert!(ask(&home, "box", "other").unwrap().is_empty());

    // every permit of this process (the worker's too) held: `Busy` at once
    let mut holders = Vec::new();
    let mut releases = Vec::new();
    for _ in 0..layerfs_inspect::PERMITS {
        let (release, wait) = mpsc::channel::<()>();
        releases.push(release);
        holders.push(std::thread::spawn(move || {
            layerfs_inspect::admit(move |_| {
                let _ = wait.recv_timeout(Duration::from_secs(5));
                Ok(SdkValue::Null)
            })
        }));
    }
    until(Duration::from_secs(2), "every permit taken", || {
        layerfs_inspect::running() == layerfs_inspect::PERMITS
    });
    let busy = ask(&home, "box", "sb").unwrap_err();
    assert_eq!(busy.code, "Busy", "{busy:?}");
    let full = tree(&home, &daemon, true).unwrap();
    assert_eq!(full.get("workspaces"), Some(&SdkValue::Null), "{full:?}");
    assert_eq!(
        full.get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true))
    );
    let sb = tree(&home, &Id::parse("sandbox:sb").unwrap(), false).unwrap();
    let SdkValue::List(daemons) = sb.get("daemons").unwrap() else {
        panic!("{sb:?}")
    };
    assert_eq!(
        daemons[0].get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true))
    );
    // once a permit is free, the next read is admitted
    drop(releases);
    for holder in holders {
        holder.join().unwrap().unwrap();
    }
    until(Duration::from_secs(2), "the permits' release", || {
        layerfs_inspect::running() == 0
    });
    assert_eq!(listed(&tree(&home, &daemon, true).unwrap()), ["sb:w1"]);
    let _ = std::fs::remove_dir_all(&scratch);
}
