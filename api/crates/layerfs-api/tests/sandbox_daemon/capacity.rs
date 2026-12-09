//! `sandbox.get`'s daemon fields (#540, #543, #649): the
//! `backend.daemon.connection_failures` read model, shown best-effort and
//! bounded under `--with stats` on the connection the Workspace list lent
//! from this process's pool, and the partial counts a full-pool refusal
//! carries, which its `broken` `not_answering` state's `message` says. Nothing
//! runs: a stand-in daemon answers the Sandbox's Workspace list and its
//! capacity model on the same connection, a second one answers the list and
//! then says nothing, a third refuses every connection with the
//! pre-handshake capacity notice (or a legacy bare close), and a Sandbox
//! with no runtime id is not dialed at all. The Sandbox is a native one of
//! records layout 4, whose daemon of Store `shop` the stand-in plays.
#![cfg(unix)]
use layerfs_api::home::{self, paths, write_record};
use layerfs_protocol::daemon::{
    AdmissionModel, Answer, Call, DaemonPhase, DaemonStatus, Reply, Request, RetainedModel,
    OPERATION,
};
use layerfs_protocol::duplex;
use layerfs_protocol::duplex::admission::{self, AdmissionNotice, AdmissionReason};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

/// Names the homes of one test process apart.
static HOMES: AtomicUsize = AtomicUsize::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let sequence = HOMES.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("lfs-scap-{tag}-{}-{sequence}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

/// `sandbox.get s1 --detail --with stats`.
fn get(home: &Path) -> Result<SdkValue, (String, String)> {
    let with = SdkValue::List(vec![t("stats")]);
    let args = [
        ("sandbox", t("s1")),
        ("detail", SdkValue::Bool(true)),
        ("with", with),
    ];
    call(home, "sandbox.get", &args)
}

/// The daemon capacity `got` shows under `stats`, if any.
fn capacity(got: &SdkValue) -> Option<&SdkValue> {
    let stats = got.get("stats")?;
    stats
        .get("daemon_capacity")
        .filter(|value| **value != SdkValue::Null)
}

/// `got` is `state` and shows no daemon capacity.
fn without_capacity(got: &SdkValue, state: &str) {
    assert_eq!(got.get_text("state"), Some(state), "{got:?}");
    assert!(capacity(got).is_none(), "{got:?}");
    assert!(got.get("down").is_none(), "{got:?}");
}

/// What the stand-in daemon answers `sandbox.list_workspaces` with: no
/// Workspaces, like a Sandbox nothing has mounted in.
fn no_workspaces() -> SdkValue {
    SdkValue::map([
        ("kind", t("workspaces")),
        ("version", SdkValue::Int(1)),
        ("workspaces", SdkValue::List(vec![])),
    ])
}

/// A stand-in daemon at its own loopback port, and how many connections it
/// served: it answers this Sandbox's Workspace list and its capacity model
/// with `model` on the connection it was given. With `stall` it answers the
/// Workspace list, reads the capacity query and never answers it, which is
/// what a daemon stuck behind its own slots looks like.
fn daemon(model: SdkValue, stall: bool) -> (SocketAddr, Arc<AtomicUsize>) {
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
            // one worker per connection: the pool keeps one and reuses it
            std::thread::spawn(move || serve(stream, &model, stall));
        }
    });
    (endpoint, served)
}

/// One stand-in connection: its Hello, then each call's answer until the
/// caller closes it.
fn serve(stream: std::net::TcpStream, model: &SdkValue, stall: bool) {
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
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::Sdk(sdk) if sdk.method == "sandbox.list_workspaces" => {
                Reply::Sdk(no_workspaces())
            }
            Request::Sdk(sdk) if sdk.method == OPERATION => {
                if stall {
                    // read but never answered: the read model's own fence, not
                    // a closed socket, ends its wait
                    std::thread::sleep(Duration::from_secs(6));
                    break;
                }
                Reply::Sdk(model.clone())
            }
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

/// A record from `fields`, in order.
fn map(fields: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

/// The home's machine, Store `shop` and project `api`; the machine's `worker`
/// record only while it runs (its absence is a stopped machine, #535 D11).
fn home_records(home: &Path, worker: bool) {
    write_record(
        &paths::machine_record(home, layerfs_home::names::HOST_MACHINE),
        &map(&[
            ("name", t(layerfs_home::names::HOST_MACHINE)),
            ("platform", t("host")),
            // a recorded daemon must be a file; this one never runs
            (
                "daemon",
                t(&std::env::current_exe().unwrap().display().to_string()),
            ),
        ]),
    )
    .unwrap();
    if worker {
        // the forward's machine answers: a forward with no recorded process is
        // not checked against one
        write_record(
            &paths::worker_record(home, layerfs_home::names::HOST_MACHINE),
            &map(&[("address", t("127.0.0.1:1")), ("secret", t("5e"))]),
        )
        .unwrap();
    }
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

/// Sandbox `s1` on `native` (records layout 4), recorded with its `id`
/// (`None`: gone, its create never recorded one): its environment (folders
/// only, its run folder made) and the daemon of Store `shop` in it, played
/// by this test's process listening at `endpoint`, with its records and
/// keys in the Sandbox folder's `daemon/shop/`.
fn sandbox_record(home: &Path, endpoint: SocketAddr, id: Option<&str>) {
    sandbox_daemons(home, &[("shop", endpoint)], id, None);
}

/// The host daemon `sandbox.get` locates before it reads a native Sandbox:
/// the one of the build this program sits in (one root, one build), which
/// a test binary in `deps/` has none of. Unless `LAYERFS_BUILD` names a
/// build folder or one sits beside this program, a stand-in build folder
/// with an empty `layerfs-daemon` (never run here) is named for the whole
/// process, once.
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
        let build = std::env::temp_dir().join(format!("lfs-capacity-build-{}", std::process::id()));
        for folder in [build.join("bin"), build.join("bundle").join(&arch)] {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("layerfs-daemon"), b"").unwrap();
        }
        std::env::set_var("LAYERFS_BUILD", build);
    });
}

/// [`sandbox_record`] with a daemon of each of `daemons` (a Store and the
/// stand-in that plays its daemon), each recorded with K `k` (none: 16) and
/// the Sandbox's create naming `k` as its `--workspaces`.
fn sandbox_daemons(home: &Path, daemons: &[(&str, SocketAddr)], id: Option<&str>, k: Option<u32>) {
    use layerfs_sandbox::record::{DaemonRecord, Local};
    stand_in_build();
    let home_id = home::open(home).unwrap().id;
    let name = format!("layerfs-{}-s1", &home_id[..8]);
    let env = paths::run_root(home).join(&name);
    std::fs::create_dir_all(&env).unwrap();
    let me = layerfs_os::process::LocalProcess::observe(std::process::id()).unwrap();
    let local = |directory: &Path, endpoint: SocketAddr, process: Option<(u32, u64, String)>| {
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
    let mut fields = vec![
        ("layout", SdkValue::Int(4)),
        ("name", t("s1")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ("runtime", t("process")),
    ];
    if let Some(id) = id {
        fields.push(("id", t(id)));
    }
    if let Some(k) = k {
        fields.push(("workspaces", SdkValue::Int(i64::from(k))));
    }
    let any = daemons[0].1;
    fields.push(("environment", local(&env, any, None).to_record()));
    let entries = (daemons.iter()).map(|(store, _)| {
        let mut entry = vec![("store", t(store)), ("state", t("started"))];
        if let Some(k) = k {
            entry.push(("workspaces", SdkValue::Int(i64::from(k))));
        }
        map(&entry)
    });
    fields.push(("daemons", SdkValue::List(entries.collect())));
    write_record(&paths::sandbox_record(home, "s1"), &map(&fields)).unwrap();
    for (store, endpoint) in daemons {
        let daemon = local(
            &env.join("daemon").join(store),
            *endpoint,
            Some((me.pid, me.start, format!("{:032x}", me.boot.unwrap()))),
        )
        .of_store(store, k.unwrap_or(16));
        let folder = paths::sandbox_dir(home, "s1").join("daemon").join(store);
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
}

/// A model with no vacant pool slot and one retained failure.
fn busy() -> SdkValue {
    let model = layerfs_protocol::daemon::CapacityModel {
        admission: AdmissionModel {
            pool_vacant: 0,
            pool_running: 8,
            reserved_vacant: 1,
            reserved_running: 0,
        },
        retained: RetainedModel {
            limit: 64,
            ttl_ms: 3_600_000,
            count: 1,
            dropped: 0,
            recorded: 1,
            failures: vec![layerfs_protocol::daemon::RetainedFailureModel {
                slot: 0,
                class: "pool".into(),
                generation: 6,
                owner: "daemon instance, pid 4, thread layerfs-control-0".into(),
                received_bytes: None,
                request: Some("unmount".into()),
                reply_sent: false,
                cause: "control: the kernel control did not answer".into(),
                fence_error: None,
                diagnostic_error: None,
                age_ms: 12,
                expires_in_ms: 3_599_988,
            }],
        },
    };
    model.to_sdk()
}

#[test]
fn a_running_sandbox_s_get_shows_its_daemon_capacity() {
    let (endpoint, served) = daemon(busy(), false);
    let home = tempdir("shown");
    home::open(&home).unwrap();
    home_records(&home, true);
    sandbox_record(&home, endpoint, Some("s-1"));
    let got = get(&home).unwrap();
    assert_eq!(got.get_text("state"), Some("ready"), "{got:?}");
    let capacity = capacity(&got).unwrap_or_else(|| panic!("{got:?}"));
    let admission = capacity.get("admission").unwrap();
    assert_eq!(admission.get_int("pool_vacant"), Some(0), "{capacity:?}");
    assert_eq!(admission.get_int("pool_running"), Some(8), "{capacity:?}");
    assert_eq!(
        admission.get_int("reserved_vacant"),
        Some(1),
        "{capacity:?}"
    );
    let retained = capacity.get("retained").unwrap();
    assert_eq!(retained.get_int("count"), Some(1), "{capacity:?}");
    assert_eq!(retained.get_int("limit"), Some(64), "{capacity:?}");
    let Some(SdkValue::List(failures)) = retained.get("failures") else {
        panic!("{capacity:?}")
    };
    assert_eq!(failures.len(), 1, "{capacity:?}");
    assert_eq!(
        failures[0].get_text("cause"),
        Some("control: the kernel control did not answer")
    );
    assert_eq!(failures[0].get_int("generation"), Some(6));
    assert_eq!(failures[0].get_text("request"), Some("unmount"));
    // a daemon that answered carries no down counts (#649)
    assert!(got.get("down").is_none(), "{got:?}");
    // the Workspace list and the capacity read share the one pooled
    // connection (#543): a get takes no second control slot of its own
    assert_eq!(served.load(Ordering::SeqCst), 1, "{got:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_daemon_that_does_not_answer_leaves_daemon_capacity_out() {
    let (endpoint, _served) = daemon(busy(), true);
    let home = tempdir("stalled");
    home::open(&home).unwrap();
    home_records(&home, true);
    sandbox_record(&home, endpoint, Some("s-1"));
    let at = Instant::now();
    let got = get(&home).unwrap();
    let elapsed = at.elapsed();
    // the read model's own bound ends the wait; the get still answers. Its
    // one daemon holds no Workspace, so the capacity read is how it is
    // asked: one that never answers it leaves the Sandbox `unknown`
    assert!(
        elapsed < Duration::from_secs(4),
        "sandbox.get stalled for {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(1),
        "the bounded query did not wait: {elapsed:?}"
    );
    without_capacity(&got, "unknown");
    assert!(got.get_text("message").is_some(), "{got:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_sandbox_with_no_id_is_never_dialed() {
    let (endpoint, served) = daemon(busy(), false);
    let home = tempdir("gone");
    home::open(&home).unwrap();
    home_records(&home, true);
    sandbox_record(&home, endpoint, None);
    let got = get(&home).unwrap();
    // broken, its runtime missing: removing it is the fix
    without_capacity(&got, "broken");
    assert_eq!(got.get_text("reason"), Some("missing"), "{got:?}");
    assert_eq!(got.get_text("fix"), Some("layerfs sandbox remove s1"));
    assert_eq!(served.load(Ordering::SeqCst), 0, "{got:?}");
    std::fs::remove_dir_all(home).unwrap();
}

/// A stand-in daemon that refuses every connection before its handshake:
/// with the pre-handshake capacity `notice`, or (`None`) with a bare close,
/// as a daemon of an earlier build did. Counts the connections it refused.
fn refusing(notice: Option<AdmissionNotice>) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let served = Arc::new(AtomicUsize::new(0));
    let counted = served.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
            if let Some(notice) = notice {
                if admission::write(&mut stream, &notice).is_err() {
                    continue;
                }
            }
            let mut sink = [0u8; 512];
            let _ = std::io::Read::read(&mut stream, &mut sink);
        }
    });
    (endpoint, served)
}

/// `sandbox.get` of a Sandbox whose daemon refuses every connection, as
/// `refusing(notice)` plays it, and how long it took.
fn refused_get(tag: &str, notice: Option<AdmissionNotice>) -> (SdkValue, Duration) {
    let (endpoint, served) = refusing(notice);
    let home = tempdir(tag);
    home::open(&home).unwrap();
    home_records(&home, true);
    sandbox_record(&home, endpoint, Some("s-1"));
    let at = Instant::now();
    let got = get(&home).unwrap();
    let elapsed = at.elapsed();
    assert!(served.load(Ordering::SeqCst) > 0, "{got:?}");
    std::fs::remove_dir_all(home).unwrap();
    (got, elapsed)
}

/// A full pool's notice: no pool slot, one reserved slot, 3 failures.
fn full_pool() -> Option<AdmissionNotice> {
    Some(AdmissionNotice::new(AdmissionReason::NoPoolSlot, 3, 0, 1))
}

#[test]
fn a_full_daemon_pool_shows_the_partial_down_counts() {
    // the Sandbox's one daemon holds no Workspace and is asked all the same
    // (its capacity model); a read waits the read's bound for admission,
    // not the ordinary 60 s admission wait of an operation
    let (got, elapsed) = refused_get("full-pool", full_pool());
    assert!(
        elapsed < Duration::from_secs(8),
        "sandbox.get waited {elapsed:?}"
    );
    // broken, not answering; the message carries the notice's counts, and
    // the notice is partial: it is never dressed up as the full model
    without_capacity(&got, "broken");
    assert_eq!(got.get_text("reason"), Some("not_answering"), "{got:?}");
    let said = got.get_text("message").unwrap_or_else(|| panic!("{got:?}"));
    assert!(
        said.contains(
            "(Capacity on daemon_control_slot: 0 pool and 1 reserved slots vacant, \
             3 failures retained)"
        ),
        "{said}"
    );
}

#[test]
fn a_legacy_eof_has_no_down_counts() {
    // a daemon that closes the connection without the capacity notice gave
    // no answer: busy, never gone (one-root §3.4a), so the get is `unknown`
    // with why, and no counts (#649), in the read's bound
    let (got, elapsed) = refused_get("legacy-eof", None);
    assert!(
        elapsed < Duration::from_secs(8),
        "sandbox.get waited {elapsed:?}"
    );
    without_capacity(&got, "unknown");
    let said = got.get_text("message").unwrap_or_else(|| panic!("{got:?}"));
    assert!(!said.contains("slots vacant"), "{said}");
}

/// The `daemons` rows of `got`.
fn daemon_rows(got: &SdkValue) -> Vec<SdkValue> {
    match got.get("daemons") {
        Some(SdkValue::List(rows)) => rows.clone(),
        _ => panic!("{got:?}"),
    }
}

#[test]
fn a_get_asks_every_daemon_and_shows_each_one_s_k() {
    // two Stores' daemons, neither holding a Workspace: one answers, one
    // refuses every connection. Both are asked; the Sandbox stays ready and
    // the refusing one's row says why
    let (answering, served) = daemon(busy(), false);
    let (refusing, refused) = refusing(full_pool());
    let home = tempdir("every");
    home::open(&home).unwrap();
    home_records(&home, true);
    write_record(
        &paths::store_record(&home, "ware"),
        &map(&[
            ("name", t("ware")),
            ("kind", t("sqlite")),
            ("binding", SdkValue::Bytes(vec![9; 16])),
            ("cursor", SdkValue::Bytes(vec![8; 32])),
            ("profile", t("normal")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
    let daemons = [("shop", answering), ("ware", refusing)];
    sandbox_daemons(&home, &daemons, Some("s-1"), Some(4));
    let at = Instant::now();
    let got = get(&home).unwrap();
    assert!(at.elapsed() < Duration::from_secs(8), "{:?}", at.elapsed());
    assert_eq!(got.get_text("state"), Some("ready"), "{got:?}");
    // K from the create's `--workspaces`, not the constant
    assert_eq!(got.get_int("workspace_capacity"), Some(4), "{got:?}");
    let rows = daemon_rows(&got);
    assert_eq!(rows.len(), 2, "{got:?}");
    assert_eq!(rows[0].get_text("store"), Some("shop"), "{got:?}");
    assert_eq!(rows[0].get_int("workspaces"), Some(4), "{got:?}");
    assert_eq!(rows[0].get_int("mounted"), Some(0), "{got:?}");
    assert_eq!(rows[0].get("message"), Some(&SdkValue::Null), "{got:?}");
    assert_eq!(rows[1].get_text("store"), Some("ware"), "{got:?}");
    assert_eq!(rows[1].get("mounted"), Some(&SdkValue::Null), "{got:?}");
    let said = rows[1]
        .get_text("message")
        .unwrap_or_else(|| panic!("{got:?}"));
    assert!(said.contains("no vacant control slot"), "{said}");
    assert!(served.load(Ordering::SeqCst) > 0, "{got:?}");
    assert!(refused.load(Ordering::SeqCst) > 0, "{got:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_sandbox_s_workspace_capacity_is_its_machine_s_k() {
    // a create that named no `--workspaces` takes its machine's
    let (endpoint, _served) = daemon(busy(), false);
    let home = tempdir("machine-k");
    home::open(&home).unwrap();
    home_records(&home, true);
    let machine = paths::machine_record(&home, layerfs_home::names::HOST_MACHINE);
    let mut record = layerfs_home::record::file::read_record(&machine)
        .unwrap()
        .unwrap();
    if let SdkValue::Map(fields) = &mut record {
        fields.push(("workspaces".to_owned(), SdkValue::Int(32)));
    }
    write_record(&machine, &record).unwrap();
    sandbox_record(&home, endpoint, Some("s-1"));
    let got = get(&home).unwrap();
    assert_eq!(got.get_int("workspace_capacity"), Some(32), "{got:?}");
    // the daemon's own row keeps the K it started with
    assert_eq!(
        daemon_rows(&got)[0].get_int("workspaces"),
        Some(16),
        "{got:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_collapsed_remote_refusal_has_no_down_counts() {
    // A refusal forwarded from a machine's worker is collapsed to
    // `{phase}` by `values::refusal` (#547 slice 6): it carries no counts,
    // so the get must leave the counts out rather than fill zeros.
    let refusal = SdkRefusal {
        code: "Unavailable".to_owned(),
        message: "the Sandbox's daemon ended this connection before it answered".to_owned(),
        detail: SdkValue::map([("phase", SdkValue::text("receive"))]),
    };
    assert!(layerfs_sandbox::family::Down::of(&refusal).is_none());
}
