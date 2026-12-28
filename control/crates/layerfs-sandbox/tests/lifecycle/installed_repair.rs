//! The Store open that starts a Store's daemon (`serve::opened`, at the
//! first mount from that Store; records layout 4) repairs an incomplete
//! SQLite project record (missing `manifest`/`installed`, no `op`) from the
//! local Store file before the daemon is launched (#749).
use layerfs_home::disk::{paths, private_dir};
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::lifecycle::serve;
use layerfs_sandbox::route::machine::{Deploy, Host, Message};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use layerfs_store::data::project::record::discovery;
use layerfs_store::data::project::record::project::ProjectRecord;
use layerfs_store::data::project::record::restored;

#[test]
fn the_store_open_repairs_an_incomplete_sqlite_project_record() {
    let home = std::env::temp_dir().join(format!("lfs-installed-repair-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private_dir(&home).unwrap();
    let store_record = match create(&home, "shop", None) {
        Ok(_) => StoreRecord::read(&home, "shop").unwrap().unwrap(),
        Err(refusal) if refusal.code == "Unsupported" => {
            eprintln!("NOT_RUN: unsupported Store filesystem: {refusal:?}");
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        Err(refusal) => panic!("create: {refusal:?}"),
    };
    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"hello\n").unwrap();
    let added = add_project(&ProjectAdd {
        home: home.clone(),
        store: StoreName::parse("shop").unwrap(),
        name: "api".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);

    let stack = added.get_text("stack").unwrap().to_owned();
    ProjectRecord::from_record(
        "shop",
        "api",
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text("api")),
            ("stack", SdkValue::text(&stack)),
            ("created", SdkValue::Int(55)),
        ]),
    )
    .write(&home)
    .unwrap();
    let refusal = discovery::project(Some(&home), Some("shop"), Some("api"))
        .err()
        .expect("the incomplete project record is refused");
    assert_eq!(refusal.code, "Failed");
    assert_eq!(refusal.message, "no complete project manifest");

    let sandbox = if cfg!(target_os = "linux") {
        "namespaces"
    } else {
        "process"
    };
    let host = Host {
        home: home.clone(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("s1".to_owned()),
        store_record: Some(store_record),
        store_path: Some(paths::store_file(&home, "shop").display().to_string()),
        deploy: Some(Deploy {
            sandbox: Some(sandbox.to_owned()),
            ..Deploy::default()
        }),
        postgresql: None,
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    };
    // A different Stack under this name prevents repair. Even when the
    // original refusal reaches the caller it must not suggest deletion.
    let incomplete = ProjectRecord::read(&home, "shop", "api").unwrap().unwrap();
    let old = layerfs_history::LayerStackId::from_authority([0xab; 16]);
    incomplete
        .clone()
        .with(
            "stack",
            SdkValue::text(layerfs_protocol::sdk::hex(&old.to_bytes())),
        )
        .write(&home)
        .unwrap();
    let refused = serve::opened(&host).err().expect("Stack mismatch");
    assert_eq!(refused.code, "Failed");
    assert_eq!(refused.message, "no complete project manifest");
    assert_eq!(refused.detail.get("fix"), None);
    incomplete.write(&home).unwrap();

    // the repair happens in the open, before any launch
    let opened = serve::opened(&host).expect("Store open repairs the project record");
    assert!(matches!(opened, serve::OpenedStore::File(_)));
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    let repaired = ProjectRecord::read(&home, "shop", "api").unwrap().unwrap();
    assert_eq!(repaired.created(), Some(&SdkValue::Int(55)));
    assert!(restored::complete(&repaired));
    discovery::project(Some(&home), Some("shop"), Some("api"))
        .expect("repaired project opens cleanly");
    let _ = std::fs::remove_dir_all(&home);
}
