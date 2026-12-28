//! Independent acceptance check for `sandbox.get --with stats` daemon capacity.
#![cfg(unix)]

#[path = "support/root.rs"]
mod root;

use layerfs_api::home::{self, paths, write_record};
use layerfs_protocol::daemon::{
    Answer, Call, DaemonBuild, DaemonPhase, DaemonStatus, Reply, Request, StoreSession, OPERATION,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkValue;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

static HOMES: AtomicUsize = AtomicUsize::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let sequence = HOMES.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "lfs-acc-cap-{tag}-{}-{sequence}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn map(fields: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

fn get(home: &Path) -> Result<SdkValue, (String, String)> {
    let args = map(&[
        ("sandbox", t("s1")),
        ("detail", SdkValue::Bool(true)),
        ("with", SdkValue::List(vec![t("stats")])),
    ]);
    layerfs_api::call(Some(root::root_of(home)), "sandbox.get", args, &mut |_| {})
        .map_err(|refusal| (refusal.code, refusal.message))
}

fn no_workspaces() -> SdkValue {
    SdkValue::map([
        ("kind", t("workspaces")),
        ("version", SdkValue::Int(1)),
        ("workspaces", SdkValue::List(vec![])),
    ])
}

fn daemon(model: SdkValue) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let model = Arc::new(model);
    let served = Arc::new(AtomicUsize::new(0));
    let counted = served.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            counted.fetch_add(1, Ordering::SeqCst);
            let model = model.clone();
            std::thread::spawn(move || serve(stream, &model));
        }
    });
    (endpoint, served)
}

fn serve(stream: TcpStream, model: &SdkValue) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = Call::decode(bytes) else { break };
        let id = call.id;
        let reply = match call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                overlay_sqlite: Some("3.51.0".into()),
                store_sqlite: Some("3.51.0".into()),
                store_session: StoreSession::Unknown,
                build: DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::Sdk(sdk) if sdk.method == "sandbox.list_workspaces" => {
                Reply::Sdk(no_workspaces())
            }
            Request::Sdk(sdk) if sdk.method == OPERATION => Reply::Sdk(model.clone()),
            Request::EndSession => Reply::SessionEnded,
            _ => continue,
        };
        if channel
            .send
            .send(&Answer { id, reply }.encode().unwrap())
            .is_err()
        {
            break;
        }
    }
}

fn home_records(home: &Path) {
    write_record(
        &paths::machine_record(home, layerfs_home::names::HOST_MACHINE),
        &map(&[
            ("name", t(layerfs_home::names::HOST_MACHINE)),
            ("platform", t("host")),
            (
                "daemon",
                t(&std::env::current_exe().unwrap().display().to_string()),
            ),
        ]),
    )
    .unwrap();
    write_record(
        &paths::worker_record(home, layerfs_home::names::HOST_MACHINE),
        &map(&[("address", t("127.0.0.1:1")), ("secret", t("5e"))]),
    )
    .unwrap();
    write_record(
        &paths::store_record(home, "shop"),
        &map(&[
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("binding", SdkValue::Bytes(vec![7; 16])),
            ("cursor", SdkValue::Bytes(vec![8; 32])),
            ("profile", t("normal")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
    write_record(
        &paths::project_record(home, "shop", "api"),
        &map(&[("name", t("api"))]),
    )
    .unwrap();
}

fn stand_in_build() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("LAYERFS_BUILD").is_some() {
            return;
        }
        let arch = format!("linux-{}", std::env::consts::ARCH);
        let bin = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let bin = bin.parent().unwrap();
        let beside = match cfg!(target_os = "linux") {
            true => bin.parent().unwrap().join("bundle").join(&arch),
            false => bin.to_path_buf(),
        };
        if beside.join("layerfs-daemon").is_file() {
            return;
        }
        let build = std::env::temp_dir().join(format!("lfs-acc-cap-build-{}", std::process::id()));
        for folder in [build.join("bin"), build.join("bundle").join(&arch)] {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("layerfs-daemon"), b"").unwrap();
        }
        std::env::set_var("LAYERFS_BUILD", build);
    });
}

fn sandbox_record(home: &Path, endpoint: SocketAddr) {
    use layerfs_sandbox::record::{DaemonRecord, Local};
    stand_in_build();
    let home_id = home::open(home).unwrap().id;
    let name = format!("layerfs-{}-s1", &home_id[..8]);
    let env = paths::run_root(home).join(&name);
    std::fs::create_dir_all(&env).unwrap();
    let me = layerfs_os::process::LocalProcess::observe(std::process::id()).unwrap();
    let local = |directory: &Path, process: Option<(u32, u64, String)>| {
        DaemonRecord::local(Local {
            platform: "macos".to_owned(),
            name: name.clone(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: home::flock::euid(),
            gid: home::flock::egid(),
            directory: directory.display().to_string(),
            port: process.as_ref().map(|_| endpoint.port()),
            process,
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        })
    };
    let fields = vec![
        ("layout", SdkValue::Int(5)),
        ("name", t("s1")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ("runtime", t("process")),
        ("id", t("s-1")),
        ("environment", local(&env, None).to_record()),
        (
            "daemons",
            SdkValue::List(vec![map(&[("store", t("shop")), ("state", t("started"))])]),
        ),
    ];
    write_record(&paths::sandbox_record(home, "s1"), &map(&fields)).unwrap();
    let daemon = local(
        &env.join("daemon").join("shop"),
        Some((me.pid, me.start, format!("{:032x}", me.boot.unwrap()))),
    )
    .of_store("shop", 16);
    let folder = paths::sandbox_dir(home, "s1").join("daemon").join("shop");
    home::private_dir(folder.parent().unwrap()).unwrap();
    home::private_dir(&folder).unwrap();
    write_record(&folder.join("record.json"), &daemon.to_record()).unwrap();
    write_record(
        &folder.join("control.json"),
        &map(&[
            ("endpoint", t(&endpoint.to_string())),
            ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&DAEMON_PRIVATE).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
        ]),
    )
    .unwrap();
}

#[test]
fn sandbox_get_stats_shows_only_open_and_limit_daemon_capacity() {
    let model = SdkValue::map([("open", SdkValue::Int(3)), ("limit", SdkValue::Int(32))]);
    let (endpoint, served) = daemon(model);
    let home = tempdir("stats");
    home::open(&home).unwrap();
    home_records(&home);
    sandbox_record(&home, endpoint);
    let got = get(&home).unwrap();
    assert_eq!(got.get_text("state"), Some("ready"), "{got:?}");
    let stats = got.get("stats").unwrap_or_else(|| panic!("{got:?}"));
    let capacity = stats
        .get("daemon_capacity")
        .filter(|value| **value != SdkValue::Null)
        .unwrap_or_else(|| panic!("{got:?}"));
    let SdkValue::Map(fields) = capacity else {
        panic!("capacity is not a map: {capacity:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{capacity:?}");
    assert_eq!(capacity.get_int("open"), Some(3), "{capacity:?}");
    assert_eq!(capacity.get_int("limit"), Some(32), "{capacity:?}");
    for gone in [
        "admission",
        "retained",
        "pool_vacant",
        "pool_running",
        "reserved_vacant",
        "reserved_running",
    ] {
        assert!(
            capacity.get(gone).is_none(),
            "{gone} still present in {capacity:?}"
        );
    }
    assert!(served.load(Ordering::SeqCst) > 0, "{got:?}");
    std::fs::remove_dir_all(home).unwrap();
}
