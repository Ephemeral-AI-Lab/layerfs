//! Tree (layerfs-project#227 §1, §2.1, §3.1): one level and full; `more`;
//! the 20-entry rule; `workspaces_not_listed` for a worker that does not
//! answer; an unreadable record; the dependencies of each kind. Fixture
//! homes of record files only: nothing is started, and the one worker is
//! a closed port. (`Busy` from a real worker's inspect admission is the api
//! `worker_ops` test `workspaces`.)
use layerfs_home::disk::{self, paths, write_entity, write_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_inspect::node::children::{children, locate};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::tree::build::tree;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static HOMES: AtomicUsize = AtomicUsize::new(0);

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// A new home with its layout and no records.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let n = HOMES.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!("lfs-tree-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        disk::private_dir(&home).unwrap();
        disk::ensure(&home).unwrap();
        Home(home)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// A sqlite Store on `machine`, with `projects`.
    fn sqlite(&self, name: &str, machine: &str, projects: &[&str]) {
        let record = SdkValue::map([
            ("name", t(name)),
            ("kind", t("sqlite")),
            ("machine", t(machine)),
            ("binding", SdkValue::Bytes(b"tree".to_vec())),
            ("cursor", SdkValue::Bytes(vec![9; 32])),
        ]);
        write_entity(&paths::store_record(&self.0, name), &record).unwrap();
        for project in projects {
            let folder = paths::store_dir(&self.0, name)
                .join("project")
                .join(project);
            std::fs::create_dir_all(folder).unwrap();
        }
    }

    /// A PostgreSQL Store attached to `machines`.
    fn postgresql(&self, name: &str, machines: &[&str]) {
        let record = SdkValue::map([
            ("name", t(name)),
            ("kind", t("postgresql")),
            ("url", t("postgresql://127.0.0.1:1/layerfs")),
            ("user", t("layerfs_pg")),
            ("schema", t("layerfs")),
            ("synchronous_commit", t("local")),
            (
                "attached",
                SdkValue::List(machines.iter().map(|m| t(m)).collect()),
            ),
        ]);
        write_entity(&paths::store_record(&self.0, name), &record).unwrap();
    }

    /// A running Sandbox on `machine` with a daemon of each of `stores`.
    fn sandbox(&self, name: &str, machine: &str, stores: &[&str]) {
        let daemons = (stores.iter())
            .map(|store| SdkValue::map([("store", t(store)), ("state", t("started"))]))
            .collect();
        let record = SdkValue::map([
            ("name", t(name)),
            ("machine", t(machine)),
            ("id", t("runtime-1")),
            ("image", t("rust:1.85.1")),
            ("daemons", SdkValue::List(daemons)),
        ]);
        write_entity(&paths::sandbox_record(&self.0, name), &record).unwrap();
    }

    /// Workspace `name` of Sandbox `sandbox`, of `<store>/<project>`, in
    /// the home's records.
    fn workspace(&self, sandbox: &str, name: &str, store: &str, project: &str) {
        let id = format!("{:0>64}", name.len());
        let record = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("id", t(&id)),
            ("name", t(name)),
            ("project", t(project)),
            ("store", t(store)),
            ("branch", t("main")),
            ("path", t(&format!("/layerfs/workspaces/{name}"))),
        ]);
        let folder = paths::workspace_dir(&self.0, sandbox);
        std::fs::create_dir_all(&folder).unwrap();
        write_entity(&folder.join(format!("{id}.json")), &record).unwrap();
    }

    /// Machine `name` of platform lima, recorded running (or stopped, when
    /// not `running`), its worker recorded at a port that nothing listens
    /// on: a worker that does not answer.
    fn silent_machine(&self, name: &str) {
        self.lima(name, true);
    }

    fn lima(&self, name: &str, running: bool) {
        let state = match running {
            true => t("running"),
            false => t("stopped"),
        };
        let record = SdkValue::map([
            ("name", t(name)),
            ("platform", t("lima")),
            ("vm_name", t(&format!("layerfs-00000000-{name}"))),
            ("state", state),
        ]);
        write_record(&paths::machine_record(&self.0, name), &record).unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let worker = SdkValue::map([("address", t(&address.to_string())), ("secret", t("k"))]);
        write_record(&paths::worker_record(&self.0, name), &worker).unwrap();
    }

    fn tree(&self, id: &str, full: bool) -> SdkValue {
        tree(&self.0, &Id::parse(id).unwrap(), full).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn list<'a>(value: &'a SdkValue, key: &str) -> &'a [SdkValue] {
    match value.get(key) {
        Some(SdkValue::List(items)) => items,
        other => panic!("{key} is no list: {other:?} in {value:?}"),
    }
}

fn find<'a>(items: &'a [SdkValue], key: &str, name: &str) -> &'a SdkValue {
    (items.iter())
        .find(|item| item.get_text(key) == Some(name))
        .unwrap_or_else(|| panic!("no {key} {name} in {items:?}"))
}

fn keys(value: &SdkValue) -> Vec<&str> {
    match value {
        SdkValue::Map(fields) => fields.iter().map(|(key, _)| key.as_str()).collect(),
        other => panic!("not a map: {other:?}"),
    }
}

fn ids(home: &Path, id: &str) -> Vec<String> {
    let node = locate(home, &Id::parse(id).unwrap()).unwrap();
    node.depends.iter().map(ToString::to_string).collect()
}

/// A home with a Sandbox on the host machine, its daemon of a sqlite
/// Store and one Workspace of a project of that Store.
fn small() -> Home {
    let home = Home::new();
    home.sqlite("shop", HOST_MACHINE, &["app"]);
    home.sandbox("dev", HOST_MACHINE, &["shop"]);
    home.workspace("dev", "w1", "shop", "app");
    home
}

#[test]
fn one_level_describes_the_children_and_marks_those_with_more() {
    let home = small();
    let root = home.tree("home", false);
    assert_eq!(keys(&root), ["machines", "stores", "buckets"]);
    let machines = list(&root, "machines");
    // the built-in machines are listed without a record
    let host = find(machines, "machine", HOST_MACHINE);
    let docker = find(machines, "machine", "docker");
    assert_eq!(
        host.get_text("id"),
        Some(format!("machine:{HOST_MACHINE}").as_str())
    );
    assert_eq!(host.get_text("platform"), Some("host"));
    assert_eq!(host.get_text("state"), Some("ready"));
    assert_eq!(host.get("more"), Some(&SdkValue::Bool(true)), "{host:?}");
    // a child is described, its own children are not
    assert!(host.get("sandboxes").is_none(), "{host:?}");
    // docker's worker is its child
    assert_eq!(
        docker.get("more"),
        Some(&SdkValue::Bool(true)),
        "{docker:?}"
    );
    let shop = find(list(&root, "stores"), "store", "shop");
    assert_eq!(
        keys(shop),
        ["store", "id", "machine", "engine", "state", "more"]
    );
    assert_eq!(shop.get_text("machine"), Some(HOST_MACHINE));
    assert!(list(&root, "buckets").is_empty());

    // a Sandbox: its daemon, which has a Workspace
    let dev = home.tree("sandbox:dev", false);
    assert_eq!(dev.get_text("sandbox"), Some("dev"));
    assert_eq!(dev.get_text("id"), Some("sandbox:dev"));
    assert_eq!(dev.get_text("machine"), Some(HOST_MACHINE));
    assert_eq!(dev.get_text("image"), Some("rust:1.85.1"));
    let daemons = list(&dev, "daemons");
    assert_eq!(daemons.len(), 1);
    assert_eq!(
        layerfs_home::json::print(&daemons[0]),
        r#"{"daemon":"dev/shop","id":"daemon:dev/shop","sandbox":"dev","store":"shop","more":true}"#
    );
    // a Workspace has no children: no `more`
    let daemon = home.tree("daemon:dev/shop", false);
    let w1 = &list(&daemon, "workspaces")[0];
    assert_eq!(
        layerfs_home::json::print(w1),
        r#"{"workspace":"dev:w1","id":"workspace:dev:w1","sandbox":"dev","project":"shop/app","branch":"main"}"#
    );
    // a machine whose calls run here has no worker and no reach
    let machine = home.tree(&format!("machine:{HOST_MACHINE}"), false);
    assert!(list(&machine, "workers").is_empty());
    assert!(list(&machine, "store_reaches").is_empty());
    assert_eq!(
        list(&machine, "sandboxes")[0].get_text("id"),
        Some("sandbox:dev")
    );
    // absent: NotFound
    let absent = tree(home.path(), &Id::parse("sandbox:nope").unwrap(), false).unwrap_err();
    assert_eq!(absent.code, "NotFound", "{absent:?}");
    let absent = tree(home.path(), &Id::parse("daemon:dev/other").unwrap(), true).unwrap_err();
    assert_eq!(absent.code, "NotFound", "{absent:?}");
}

#[test]
fn full_expands_every_level() {
    let home = small();
    let root = home.tree("home", true);
    let host = find(list(&root, "machines"), "machine", HOST_MACHINE);
    assert!(host.get("more").is_none(), "{host:?}");
    let dev = find(list(host, "sandboxes"), "sandbox", "dev");
    let daemon = &list(dev, "daemons")[0];
    let w1 = &list(daemon, "workspaces")[0];
    assert_eq!(w1.get_text("workspace"), Some("dev:w1"));
    let shop = find(list(&root, "stores"), "store", "shop");
    assert_eq!(
        list(shop, "projects")[0].get_text("project"),
        Some("shop/app")
    );
    // docker's worker, under it
    let docker = find(list(&root, "machines"), "machine", "docker");
    let worker = &list(docker, "workers")[0];
    assert_eq!(worker.get_text("id"), Some("worker:docker"));
    assert_eq!(worker.get("recorded"), Some(&SdkValue::Bool(false)));
    // `home get --with tree` is the full tree
    let got = layerfs_inspect::home::get::get(
        home.path(),
        layerfs_inspect::home::get::Build::default(),
        layerfs_inspect::home::get::With {
            platforms: false,
            tree: true,
        },
    )
    .unwrap();
    assert_eq!(got.get("tree"), Some(&root));
}

#[test]
fn a_list_over_twenty_shows_twenty_and_its_count() {
    let home = Home::new();
    let names: Vec<String> = (0..25).map(|n| format!("p{n:02}")).collect();
    let projects: Vec<&str> = names.iter().map(String::as_str).collect();
    home.sqlite("shop", HOST_MACHINE, &projects);
    for full in [false, true] {
        let shop = home.tree("store:shop", full);
        let shown = list(&shop, "projects");
        assert_eq!(shown.len(), 20);
        assert_eq!(shown[0].get_text("project"), Some("shop/p00"));
        assert_eq!(shown[19].get_text("project"), Some("shop/p19"));
        assert_eq!(shop.get("projects_count"), Some(&SdkValue::Int(25)));
    }
    // the rest are reached by a narrower call, and the enumerator lists all
    let node = locate(home.path(), &Id::parse("store:shop").unwrap()).unwrap();
    assert_eq!(children(home.path(), &node).nodes.len(), 25);
    let p24 = home.tree("project:shop/p24", false);
    assert_eq!(p24.get_text("store"), Some("shop"));
    // twenty or fewer: no count
    let home = small();
    assert!(home
        .tree("store:shop", false)
        .get("projects_count")
        .is_none());
}

#[test]
fn a_silent_worker_leaves_workspaces_not_listed() {
    let home = Home::new();
    // a stopped machine's worker is not asked: not listed
    home.lima("box", false);
    home.sqlite("shop", "box", &[]);
    home.sandbox("sb", "box", &["shop"]);
    let sb = home.tree("sandbox:sb", true);
    assert_eq!(sb.get_text("state"), Some("blocked"), "{sb:?}");
    let daemon = &list(&sb, "daemons")[0];
    assert_eq!(
        daemon.get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true)),
        "{daemon:?}"
    );
    // a running one whose worker does not answer: not listed either
    home.silent_machine("box");
    let sb = home.tree("sandbox:sb", false);
    assert_eq!(sb.get_text("state"), Some("ready"), "{sb:?}");
    let daemon = &list(&sb, "daemons")[0];
    assert_eq!(
        daemon.get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true)),
        "{daemon:?}"
    );
    assert!(daemon.get("more").is_none(), "{daemon:?}");
    let full = home.tree("daemon:sb/shop", true);
    assert_eq!(full.get("workspaces"), Some(&SdkValue::Null));
    assert_eq!(
        full.get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true))
    );
    // the enumerator says so, and the tree is still answered
    let node = locate(home.path(), &Id::parse("daemon:sb/shop").unwrap()).unwrap();
    let listed = children(home.path(), &node);
    assert!(listed.nodes.is_empty());
    assert_eq!(listed.not_listed, [Kind::Workspace]);
    // a Workspace there cannot be found: the worker's refusal, not NotFound
    let refused = tree(home.path(), &Id::parse("workspace:sb:w1").unwrap(), false).unwrap_err();
    assert_ne!(refused.code, "NotFound", "{refused:?}");
    // the home's full tree is answered too
    let root = home.tree("home", true);
    let machine = find(list(&root, "machines"), "machine", "box");
    let sb = find(list(machine, "sandboxes"), "sandbox", "sb");
    let daemon = &list(sb, "daemons")[0];
    assert_eq!(
        daemon.get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true))
    );
}

#[test]
fn an_unreadable_record_is_broken_failed_and_a_missing_machine_is_listed() {
    let home = Home::new();
    let bad = paths::machine_record(home.path(), "bad");
    std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, "{not json").unwrap();
    let lost = paths::store_record(home.path(), "lost");
    std::fs::create_dir_all(lost.parent().unwrap()).unwrap();
    std::fs::write(&lost, "{not json").unwrap();
    let gone = paths::sandbox_record(home.path(), "gone");
    std::fs::create_dir_all(gone.parent().unwrap()).unwrap();
    std::fs::write(&gone, "{not json").unwrap();
    // a Sandbox on a machine no record holds
    home.sandbox("orphan", "ghost", &[]);
    let root = home.tree("home", false);
    let machines = list(&root, "machines");
    let bad = find(machines, "machine", "bad");
    assert_eq!(bad.get_text("state"), Some("broken"));
    assert_eq!(bad.get_text("reason"), Some("failed"));
    let ghost = find(machines, "machine", "ghost");
    assert_eq!(ghost.get_text("state"), Some("broken"), "{ghost:?}");
    assert_eq!(ghost.get_text("reason"), Some("missing"));
    let lost = find(list(&root, "stores"), "store", "lost");
    assert_eq!(lost.get_text("state"), Some("broken"));
    assert_eq!(lost.get_text("reason"), Some("failed"));
    assert_eq!(lost.get("engine"), Some(&SdkValue::Null));
    // an unreadable Sandbox record is found by its id, under no machine
    let gone = home.tree("sandbox:gone", true);
    assert_eq!(gone.get_text("state"), Some("broken"));
    assert_eq!(gone.get_text("reason"), Some("failed"));
    let full = home.tree("home", true);
    let all = format!("{full:?}");
    assert!(!all.contains("sandbox:gone"), "{all}");
    assert!(all.contains("sandbox:orphan"), "{all}");
}

#[test]
fn each_kind_depends_on_what_section_1_2_says() {
    let home = Home::new();
    home.silent_machine("box");
    home.sqlite("shop", HOST_MACHINE, &["app"]);
    home.sqlite("far", "box", &[]);
    home.postgresql("pg", &["box", HOST_MACHINE]);
    home.sandbox("dev", HOST_MACHINE, &["shop", "pg"]);
    home.sandbox("sb", "box", &["far", "pg"]);
    home.workspace("dev", "w1", "shop", "app");
    let bucket = paths::bucket_record(home.path(), "b");
    std::fs::create_dir_all(bucket.parent().unwrap()).unwrap();
    write_entity(&bucket, &SdkValue::map([("provider", t("s3"))])).unwrap();
    let h = home.path();
    let host = format!("machine:{HOST_MACHINE}");
    assert!(ids(h, &host).is_empty());
    assert_eq!(ids(h, "worker:box"), ["machine:box"]);
    assert_eq!(ids(h, "sandbox:dev"), [host.as_str()]);
    assert_eq!(ids(h, "sandbox:sb"), ["machine:box", "worker:box"]);
    // the Store as seen from the Sandbox's machine
    assert_eq!(ids(h, "daemon:dev/shop"), ["sandbox:dev", "store:shop"]);
    assert_eq!(ids(h, "daemon:dev/pg"), ["sandbox:dev", "store:pg"]);
    assert_eq!(ids(h, "daemon:sb/far"), ["sandbox:sb", "store:far"]);
    assert_eq!(ids(h, "daemon:sb/pg"), ["sandbox:sb", "store_reach:pg@box"]);
    assert_eq!(ids(h, "workspace:dev:w1"), ["daemon:dev/shop"]);
    assert_eq!(ids(h, "store:shop"), [host.as_str()]);
    assert_eq!(ids(h, "store:far"), ["machine:box", "worker:box"]);
    assert!(ids(h, "store:pg").is_empty());
    assert_eq!(ids(h, "store_reach:pg@box"), ["machine:box", "worker:box"]);
    assert_eq!(ids(h, "project:shop/app"), ["store:shop"]);
    assert!(ids(h, "bucket:b").is_empty());
    // a reach only from a machine whose calls do not run here
    let absent = locate(
        h,
        &Id::parse(&format!("store_reach:pg@{HOST_MACHINE}")).unwrap(),
    );
    assert_eq!(absent.unwrap_err().code, "NotFound");
    assert!(locate(h, &Id::parse(&format!("worker:{HOST_MACHINE}")).unwrap()).is_err());
    // the machine lists its worker, Sandboxes and reaches, in kind order
    let node = locate(h, &Id::parse("machine:box").unwrap()).unwrap();
    let under: Vec<String> = (children(h, &node).nodes.iter())
        .map(|node| node.id.to_string())
        .collect();
    assert_eq!(under, ["worker:box", "sandbox:sb", "store_reach:pg@box"]);
    // the home: machines, Stores, buckets, each by name
    let under: Vec<String> = (children(h, &locate(h, &Id::home()).unwrap()).nodes.iter())
        .filter(|node| node.id.kind != Kind::Machine)
        .map(|node| node.id.to_string())
        .collect();
    assert_eq!(under, ["store:far", "store:pg", "store:shop", "bucket:b"]);
    let pg = home.tree("store:pg", false);
    assert_eq!(
        pg.get("machines"),
        Some(&SdkValue::List(vec![t("box"), t(HOST_MACHINE)]))
    );
}
