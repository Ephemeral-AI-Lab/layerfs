//! The daemon probe: every check code (`daemon.ended`, `daemon.answer`,
//! `daemon.phase`, `daemon.store_session` for each `StoreSession` value),
//! and a session that does not complete is `not_checked`, never `ok`. A fake daemon
//! answers Hello and `sandbox.doctor_workspaces` on a loopback port; the
//! Workspace and Sandbox probe tests share it ([`fake`]).
use fake::{home, probe_of, serve, Fake};
use layerfs_inspect::doctor::probe::daemon;
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use layerfs_protocol::daemon::{DaemonPhase, StoreSession};
use layerfs_protocol::sdk::SdkValue;
use std::time::Duration;

/// Fixture homes, records and a fake daemon.
pub(crate) mod fake {
    use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
    use layerfs_home::record::process;
    use layerfs_inspect::doctor::probe::{budget, Options, Probe};
    use layerfs_inspect::doctor::verdict::Verdict;
    use layerfs_inspect::node::kind::{Id, Kind};
    use layerfs_inspect::node::Node;
    use layerfs_protocol::daemon::{
        Answer, Call, DaemonPhase, DaemonStatus, Reply, Request, StoreSession,
    };
    use layerfs_protocol::duplex;
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    pub fn t(text: &str) -> SdkValue {
        SdkValue::text(text)
    }

    /// A home to drop when done.
    pub struct Home(pub PathBuf);
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for Home {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    /// A home with Store `s` (sqlite, on the host machine) and project
    /// `s/p`, and Sandbox `sb` on the host machine whose runtime is this
    /// process, with one daemon, of Store `s`.
    pub fn home() -> Home {
        let home = Home(std::env::temp_dir().join(format!(
            "doctor-probe-e-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        private_dir(&home).unwrap();
        write_record(
            &home.join("layerfs.json"),
            &SdkValue::map([
                ("layout", SdkValue::Int(3)),
                ("id", t("0123456789abcdef0123456789abcdef")),
            ]),
        )
        .unwrap();
        write_entity(
            &paths::store_record(&home, "s"),
            &SdkValue::map([
                ("kind", t("sqlite")),
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ]),
        )
        .unwrap();
        write_entity(&paths::project_record(&home, "s", "p"), &SdkValue::map([])).unwrap();
        sandbox(&home, layerfs_home::names::HOST_MACHINE, local_record());
        home
    }

    /// Sandbox `sb`'s record: on `machine`, its environment `environment`,
    /// one daemon of Store `s`.
    pub fn sandbox(home: &Path, machine: &str, environment: SdkValue) {
        sandbox_with(home, machine, environment, true);
    }

    /// [`sandbox`], with a runtime id only when `id`.
    pub fn sandbox_with(home: &Path, machine: &str, environment: SdkValue, id: bool) {
        let mut fields = vec![
            ("layout", SdkValue::Int(4)),
            ("machine", t(machine)),
            ("environment", environment),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("s")),
                    ("state", t("started")),
                ])]),
            ),
        ];
        if id {
            fields.push(("id", t("sb")));
        }
        let record = SdkValue::Map(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
        write_entity(&paths::sandbox_record(home, "sb"), &record).unwrap();
    }

    /// A runtime that is this process.
    pub fn local_record() -> SdkValue {
        let (start, boot) = process::me().unwrap();
        SdkValue::map([
            ("runtime", t("process")),
            ("pid", SdkValue::Int(std::process::id().into())),
            ("start", t(&start.to_string())),
            ("boot", t(&format!("{boot:032x}"))),
        ])
    }

    /// The 64-hex id of the `n`th Workspace.
    pub fn id(n: i64) -> String {
        format!("{n:064x}")
    }

    /// Workspace record `name` of Sandbox `sb`, of Store `s`, with id `id`.
    pub fn recorded(home: &Path, id: &str, name: &str) {
        write_entity(
            &paths::workspace_dir(home, "sb").join(format!("{id}.json")),
            &SdkValue::map([
                ("id", t(id)),
                ("name", t(name)),
                ("project", t("p")),
                ("store", t("s")),
                ("branch", t("main")),
                ("path", t(&format!("/w/{name}"))),
                ("namespace", SdkValue::Int(1)),
            ]),
        )
        .unwrap();
    }

    /// Where Sandbox `sb`'s daemon of Store `s` keeps its keys, the folders
    /// made.
    pub fn keys_file(home: &Path) -> PathBuf {
        let folder = paths::sandbox_dir(home, "sb").join("daemon").join("s");
        private_dir(folder.parent().unwrap()).unwrap();
        private_dir(&folder).unwrap();
        folder.join("control.json")
    }

    /// Saves daemon keys: `endpoint`, the caller's `secret` and instance
    /// `[9; 32]`, the daemon's public key of `[52; 32]`.
    pub fn keys(home: &Path, endpoint: &str, secret: Vec<u8>) {
        let keys = SdkValue::map([
            ("endpoint", t(endpoint)),
            ("secret", SdkValue::Bytes(secret)),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&[52; 32]).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(vec![9; 32])),
        ]);
        write_record(&keys_file(home), &keys).unwrap();
    }

    /// A node of `kind` named `name`, probed with its kind's budget (or
    /// `within`).
    pub fn probe_of(
        home: &Path,
        kind: Kind,
        name: &str,
        within: Option<Duration>,
        run: fn(&Probe<'_>) -> Verdict,
    ) -> Verdict {
        let node = Node::new(Id::new(kind, name));
        let options = Options::default();
        run(&Probe {
            home,
            node: &node,
            options: &options,
            deadline: Instant::now() + within.unwrap_or(budget(kind)),
        })
    }

    /// How the fake daemon answers `sandbox.doctor_workspaces`.
    #[derive(Clone)]
    pub enum List {
        /// One page of `(n, activity, mounted)` rows.
        Rows(Vec<(i64, &'static str, bool)>),
        /// One idle, mounted Workspace whose mount a failed request stopped.
        Stopped(i64),
        /// 33 idle, mounted Workspaces `1..=33` over two pages.
        Pages,
        /// `Busy`: the registry is held.
        Busy,
        /// The reply never comes: the connection ends.
        Lost,
        /// The second page never comes.
        LostPage,
        /// `Changed` on the second page.
        Changed,
        /// `UnknownMethod`: a daemon without the diagnostic list.
        Unsupported,
        /// No answer before the caller's deadline.
        Stalled,
    }

    /// What the fake daemon answers.
    #[derive(Clone)]
    pub struct Fake {
        /// Its instance's byte (`9` is the saved one).
        pub instance: u8,
        /// Its phase.
        pub phase: DaemonPhase,
        /// Its Store session.
        pub session: StoreSession,
        /// Its list.
        pub list: List,
        /// How many sessions it serves, one after another.
        pub sessions: usize,
        /// Its Hello answer waits this long.
        pub hello_delay: Duration,
    }

    impl Default for Fake {
        fn default() -> Self {
            Fake {
                instance: 9,
                phase: DaemonPhase::ControlReady,
                session: StoreSession::Unknown,
                list: List::Rows(Vec::new()),
                sessions: 1,
                hello_delay: Duration::ZERO,
            }
        }
    }

    fn row(n: i64, activity: &str, mounted: bool) -> SdkValue {
        SdkValue::map([
            ("workspace", t(&id(n))),
            ("activity", t(activity)),
            ("mounted", SdkValue::Bool(mounted)),
        ])
    }

    fn page(total: i64, next: Option<i64>, rows: Vec<SdkValue>) -> Reply {
        Reply::Sdk(SdkValue::map([
            ("generation", t("0000000000000001")),
            ("total", SdkValue::Int(total)),
            ("next_offset", next.map_or(SdkValue::Null, SdkValue::Int)),
            ("workspaces", SdkValue::List(rows)),
        ]))
    }

    fn refusal(code: &str) -> Reply {
        Reply::SdkRefused(SdkRefusal {
            code: code.into(),
            message: "not echoed".into(),
            detail: SdkValue::Null,
        })
    }

    /// Serves `fake` for Sandbox `sb`'s daemon of Store `s` in `home` (its
    /// keys saved there) on a loopback port: its address, and a handle
    /// that answers how many list calls it took.
    pub fn serve(home: &Path, fake: Fake) -> (String, JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        keys(home, &address, vec![51; 32]);
        let handle = std::thread::spawn(move || {
            let mut calls = 0;
            for _ in 0..fake.sessions {
                let until = Instant::now() + Duration::from_secs(3);
                let socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < until =>
                        {
                            std::thread::sleep(Duration::from_millis(2))
                        }
                        Err(_) => return calls,
                    }
                };
                calls += session(socket, &fake);
            }
            calls
        });
        (address, handle)
    }

    /// One session: Hello, then list pages until the caller ends it.
    fn session(socket: std::net::TcpStream, fake: &Fake) -> usize {
        socket.set_nonblocking(false).unwrap();
        let timeout = Some(Duration::from_secs(2));
        socket.set_read_timeout(timeout).unwrap();
        socket.set_write_timeout(timeout).unwrap();
        let Ok(mut channel) =
            duplex::accept(socket, &[52; 32], duplex::public_key(&[51; 32]).unwrap())
        else {
            return 0;
        };
        let Ok(bytes) = channel.receive.receive() else {
            return 0;
        };
        let call = Call::decode(bytes).unwrap();
        assert!(matches!(call.request, Request::Hello(_)), "Hello first");
        std::thread::sleep(fake.hello_delay);
        let reply = Reply::Hello(DaemonStatus {
            instance: [fake.instance; 32],
            phase: fake.phase,
            overlay_sqlite: Some("fixture-sqlite".into()),
            store_sqlite: Some("fixture-sqlite".into()),
            store_session: fake.session,
            build: layerfs_protocol::daemon::DaemonBuild {
                stamp: "unknown".to_owned(),
                sha256: [0; 32],
            },
        });
        let sent = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&sent).is_err() {
            return 0;
        }
        let mut calls = 0;
        while let Ok(bytes) = channel.receive.receive() {
            let call = Call::decode(bytes).unwrap();
            if matches!(call.request, Request::EndSession) {
                let answer = Answer {
                    id: call.id,
                    reply: Reply::SessionEnded,
                };
                let _ = channel.send.send(&answer.encode().unwrap());
                // the caller closes its side after the end
                let _ = channel.receive.receive();
                break;
            }
            let Request::Sdk(sdk) = &call.request else {
                panic!("only the read-only list is asked")
            };
            assert_eq!(sdk.method, "sandbox.doctor_workspaces");
            calls += 1;
            let offset = sdk.args.get_int("offset").unwrap();
            let reply = match &fake.list {
                List::Rows(rows) => page(
                    rows.len() as i64,
                    None,
                    rows.iter().map(|(n, a, m)| row(*n, a, *m)).collect(),
                ),
                List::Stopped(n) => {
                    let SdkValue::Map(mut stopped) = row(*n, "idle", true) else {
                        unreachable!()
                    };
                    stopped.push(("stopped".into(), t("disk I/O error")));
                    page(1, None, vec![SdkValue::Map(stopped)])
                }
                List::Pages | List::LostPage | List::Changed => {
                    if offset > 0 {
                        assert_eq!(sdk.args.get_text("generation"), Some("0000000000000001"));
                        match fake.list {
                            List::LostPage => break,
                            List::Changed => refusal("Changed"),
                            _ => page(33, None, vec![row(33, "idle", true)]),
                        }
                    } else {
                        page(
                            33,
                            Some(32),
                            (1..=32).map(|n| row(n, "idle", true)).collect(),
                        )
                    }
                }
                List::Busy => refusal("Busy"),
                List::Unsupported => refusal("UnknownMethod"),
                List::Lost => break,
                List::Stalled => {
                    std::thread::sleep(Duration::from_millis(400));
                    break;
                }
            };
            let sent = Answer { id: call.id, reply }.encode().unwrap();
            if channel.send.send(&sent).is_err() {
                break;
            }
        }
        calls
    }
}

fn daemon_probe(home: &std::path::Path) -> Verdict {
    probe_of(home, Kind::Daemon, "sb/s", None, daemon::probe)
}

fn evidence(verdict: &Verdict, key: &str) -> SdkValue {
    (verdict.evidence.get(key).cloned()).unwrap_or_else(|| panic!("no {key}: {verdict:?}"))
}

/// An error or warning: its check, a message, and no remedy with its reason.
fn finding(verdict: &Verdict, status: Status, check: &str) {
    assert_eq!(verdict.status, status, "{verdict:?}");
    assert_eq!(verdict.check, Some(check), "{verdict:?}");
    assert!(verdict.message.is_some(), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    assert!(verdict.no_fix_reason.is_some(), "{verdict:?}");
}

#[test]
fn a_ready_daemon_with_an_open_or_unknown_session_is_ok() {
    for session in [
        StoreSession::Unknown,
        StoreSession::NotOpen,
        StoreSession::Open,
    ] {
        let home = home();
        let fake = Fake {
            session,
            ..Fake::default()
        };
        let (_, server) = serve(&home, fake);
        let verdict = daemon_probe(&home);
        assert_eq!(verdict, Verdict::ok(), "{session:?}");
        // the probe asks for no list
        assert_eq!(server.join().unwrap(), 0);
    }
}

#[test]
fn a_quarantined_uncertain_or_stale_session_is_daemon_store_session() {
    for (session, word) in [
        (StoreSession::Quarantined, "quarantined"),
        (StoreSession::Uncertain, "uncertain"),
        (StoreSession::Stale, "stale"),
    ] {
        let home = home();
        let fake = Fake {
            session,
            ..Fake::default()
        };
        let (_, server) = serve(&home, fake);
        let verdict = daemon_probe(&home);
        finding(&verdict, Status::Error, "daemon.store_session");
        assert_eq!(evidence(&verdict, "session"), SdkValue::text(word));
        assert_eq!(evidence(&verdict, "store"), SdkValue::text("s"));
        assert!(
            verdict.no_fix_reason.as_deref().unwrap().contains("#748"),
            "{verdict:?}"
        );
        server.join().unwrap();
    }
}

#[test]
fn a_starting_daemon_is_a_warning_and_a_retained_startup_an_error() {
    for (phase, status, word) in [
        (
            DaemonPhase::InstallPending,
            Status::Warning,
            "not_installed",
        ),
        (DaemonPhase::Installing, Status::Warning, "installing"),
        (DaemonPhase::Retained, Status::Error, "retained"),
    ] {
        let home = home();
        // the phase is the first finding, before a failed session
        let fake = Fake {
            phase,
            session: StoreSession::Quarantined,
            ..Fake::default()
        };
        let (_, server) = serve(&home, fake);
        let verdict = daemon_probe(&home);
        finding(&verdict, status, "daemon.phase");
        assert_eq!(evidence(&verdict, "phase"), SdkValue::text(word));
        server.join().unwrap();
    }
}

#[test]
fn another_instance_is_daemon_answer() {
    let home = home();
    let fake = Fake {
        instance: 8,
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    let verdict = daemon_probe(&home);
    finding(&verdict, Status::Error, "daemon.answer");
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("instance_mismatch")
    );
    server.join().unwrap();
}

#[test]
fn missing_or_malformed_keys_are_daemon_answer() {
    let home = home();
    // its home records it, its Sandbox's folder none: nothing to dial
    let verdict = daemon_probe(&home);
    assert_eq!(verdict.status, Status::Notice, "{verdict:?}");
    assert_eq!(verdict.check, Some("daemon.ended"), "{verdict:?}");
    assert_eq!(evidence(&verdict, "cause"), SdkValue::text("none_recorded"));
    // its folder there, its keys not
    let keys = fake::keys_file(&home);
    assert!(!keys.exists());
    let verdict = daemon_probe(&home);
    finding(&verdict, Status::Error, "daemon.answer");
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("missing_or_unreadable")
    );
    // a good endpoint and a secret of the wrong length
    fake::keys(&home, "127.0.0.1:9", vec![1; 5]);
    let verdict = daemon_probe(&home);
    finding(&verdict, Status::Error, "daemon.answer");
    assert_eq!(evidence(&verdict, "endpoint_ok"), SdkValue::Bool(true));
    assert_eq!(evidence(&verdict, "secret_ok"), SdkValue::Bool(false));
    assert_eq!(evidence(&verdict, "peer_ok"), SdkValue::Bool(true));
    // nothing of a key is in the evidence
    let printed = layerfs_home::json::print(&verdict.evidence);
    assert!(!printed.contains("[1,1"), "{printed}");
}

/// The host environment's daemon is alive only while it answers on its
/// recorded endpoint (one-root §3.4a): one whose keys are gone, or that
/// nothing answers for, has ended, a notice (its Workspaces are closed and
/// it is replaced at the next mount), never `daemon.answer`.
#[test]
fn a_host_daemon_that_does_not_answer_is_daemon_ended() {
    use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
    let host = layerfs_home::names::HOST_ENVIRONMENT;
    let home = home();
    write_entity(
        &paths::sandbox_record(&home, host),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("machine", fake::t(layerfs_home::names::HOST_MACHINE)),
            ("environment", fake::local_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", fake::t("s")),
                    ("state", fake::t("started")),
                ])]),
            ),
            ("id", fake::t(host)),
        ]),
    )
    .unwrap();
    let probe = |home: &std::path::Path| {
        probe_of(
            home,
            Kind::Daemon,
            &format!("{host}/s"),
            None,
            daemon::probe,
        )
    };
    let folder = paths::sandbox_dir(&home, host).join("daemon").join("s");
    private_dir(folder.parent().unwrap()).unwrap();
    private_dir(&folder).unwrap();
    // no keys
    let verdict = probe(&home);
    assert_eq!(verdict.status, Status::Notice, "{verdict:?}");
    assert_eq!(verdict.check, Some("daemon.ended"), "{verdict:?}");
    assert!(
        (verdict.message.as_deref().unwrap())
            .contains("ended: its Workspaces are closed and it is replaced at the next mount"),
        "{verdict:?}"
    );
    assert!(verdict.no_fix_reason.is_some(), "{verdict:?}");
    // nothing listens on its endpoint
    let address = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    };
    let keys = SdkValue::map([
        ("endpoint", fake::t(&address)),
        ("secret", SdkValue::Bytes(vec![51; 32])),
        (
            "peer",
            SdkValue::Bytes(
                layerfs_protocol::duplex::public_key(&[52; 32])
                    .unwrap()
                    .to_vec(),
            ),
        ),
        ("instance", SdkValue::Bytes(vec![9; 32])),
    ]);
    write_record(&folder.join("control.json"), &keys).unwrap();
    let verdict = probe(&home);
    assert_eq!(verdict.check, Some("daemon.ended"), "{verdict:?}");
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("connection_refused")
    );
    assert_eq!(verdict.status, Status::Notice, "{verdict:?}");
}

#[test]
fn nothing_listening_is_daemon_answer() {
    let home = home();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    fake::keys(&home, &address, vec![51; 32]);
    let verdict = daemon_probe(&home);
    finding(&verdict, Status::Error, "daemon.answer");
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("connection_refused")
    );
}

#[test]
fn a_handshake_or_hello_that_does_not_complete_is_not_checked() {
    // the daemon closes on a peer it does not know: lost, never ok
    let home = home();
    let (_, server) = serve(&home, Fake::default());
    let file = fake::keys_file(&home);
    let saved = layerfs_home::disk::read_record(&file).unwrap().unwrap();
    let other = layerfs_protocol::duplex::public_key(&[53; 32])
        .unwrap()
        .to_vec();
    let saved = layerfs_home::disk::with_field(saved, "peer", SdkValue::Bytes(other));
    layerfs_home::disk::write_record(&file, &saved).unwrap();
    let verdict = daemon_probe(&home);
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.check, Some("daemon.answer"));
    assert_eq!(verdict.reason, Some(Reason::Lost));
    assert_eq!(server.join().unwrap(), 0);
    // a Hello answered after the deadline: timeout
    let home = fake::home();
    let fake = Fake {
        hello_delay: Duration::from_millis(400),
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    let within = Some(Duration::from_millis(150));
    let verdict = probe_of(&home, Kind::Daemon, "sb/s", within, daemon::probe);
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.reason, Some(Reason::Timeout), "{verdict:?}");
    server.join().unwrap();
}

#[test]
fn a_forwarded_daemon_whose_keys_are_not_its_forwards_is_daemon_answer() {
    let home = home();
    fake::sandbox(
        &home,
        "vm1",
        SdkValue::map([(
            "forward",
            SdkValue::map([
                ("address", fake::t("127.0.0.1:4001")),
                ("machine", fake::t("vm1")),
            ]),
        )]),
    );
    fake::keys(&home, "127.0.0.1:4002", vec![51; 32]);
    let verdict = daemon_probe(&home);
    finding(&verdict, Status::Error, "daemon.answer");
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("endpoint_not_forwards")
    );
}

/// Ephemeral-AI-Lab/layerfs#1277: a daemon that answers and was started
/// before `store connect` last changed its Store is a warning, told from the
/// home's records.
#[test]
fn a_daemon_started_before_its_store_was_changed_is_daemon_login() {
    let home = home();
    let id = layerfs_inspect::node::kind::Id::new(Kind::Daemon, "sb/s");
    let store = |revision: Option<&str>| {
        let record = layerfs_home::disk::paths::store_record(&home, "s");
        let mut fields = vec![
            ("kind", fake::t("postgresql")),
            ("url", fake::t("postgresql://db.test/app")),
            ("user", fake::t("alice")),
        ];
        fields.extend(revision.map(|revision| ("dial_revision", fake::t(revision))));
        let fields = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        layerfs_home::disk::write_entity(&record, &SdkValue::Map(fields)).unwrap();
    };
    let dials = |revision: Option<&str>| {
        let record = layerfs_sandbox::record::SandboxRecord::read(&home, "sb");
        let record = record.unwrap().unwrap();
        let entry = record.daemon_of("s").unwrap().dialling(revision);
        record.with_daemon_entry(entry).write(&home).unwrap();
    };
    let judged = |verdict| daemon::login(&home, &id, verdict);
    // never changed
    store(None);
    assert_eq!(judged(Verdict::ok()), Verdict::ok());
    // changed since the daemon started
    store(Some("r1"));
    let found = judged(Verdict::ok());
    finding(&found, Status::Warning, daemon::LOGIN);
    let shown = format!("{found:?}");
    assert!(
        !shown.contains("db.test") && !shown.contains("alice"),
        "{shown}"
    );
    // a mount placed one that dials it, then it changed again
    dials(Some("r1"));
    assert_eq!(judged(Verdict::ok()), Verdict::ok());
    store(Some("r2"));
    finding(&judged(Verdict::ok()), Status::Warning, daemon::LOGIN);
    // what the daemon itself answers comes first
    let silent = Verdict::unchecked(Reason::Timeout, Some(daemon::ANSWER));
    assert_eq!(judged(silent.clone()), silent);
}

/// The Store's and the Sandbox's record as layerfs 2.0.0 wrote them (commit
/// 27de62e3c, on a docker machine, after a mount), neither naming what the
/// daemon dials. The server's address and login are made up here.
const STORE_2_0_0: &str = r#"{"v":1,"name":"shop","kind":"postgresql","url":"postgresql://db.test:5432/app","user":"alice","schema":"layerfs","synchronous_commit":"local","created":1798001351869,"binding":{"hex":"e6bb1ced20d85cd4dfb12260e33539e8b6a717f7412073b13e5212230441c12c"},"cursor":{"hex":"37720233c754f62b9fdb553345481541ccd3ee16227fea10390b1f61ef303f3b"},"login_revision":"50b459ade0d3fe6a07ad00180288e86e","attached":["docker"]}"#;
const SANDBOX_2_0_0: &str = r#"{"v":1,"layout":4,"name":"work","machine":"docker","created":1798001352379,"generation":"p1:169fe89844b40a0592e7e04f7d6ac6f7.sandbox:0001798001352379:b4099ac4e6015f49","id":"work","platform":"docker","runtime":"namespaces","image":"sha256:e78155017c96eb5e3427cde6346b0a739c792f1a689a8fdfb0f8a7661f2dd2c4","backend":"namespaces","route":"fuse","runtime_id":"9f8d85cd0cf8682d166f003f292223a0082c2b58d40796330c97bed257a25abf","network":"lfs9f8d85cd0cf8 10.213.0.5/31","daemons":[{"store":"shop","workspaces":16,"state":"started"}]}"#;

/// Ephemeral-AI-Lab/layerfs#1277: records of an earlier 2.x build read as
/// they are and warn of nothing. Once this build's `store connect` changes
/// the login, the daemon they name is one of the earlier login, until a
/// mount settles it.
#[test]
fn records_of_an_earlier_build_warn_only_once_the_login_changes() {
    use layerfs_home::disk::{paths, write_entity};
    use layerfs_home::json::parse;
    use layerfs_sandbox::record::SandboxRecord;
    use layerfs_store::admin::record::store::StoreRecord;
    let home = home();
    for (path, text) in [
        (paths::store_record(&home, "shop"), STORE_2_0_0),
        (paths::sandbox_record(&home, "work"), SANDBOX_2_0_0),
    ] {
        // its private folder and file, then the bytes as they were
        write_entity(&path, &parse(text).unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
    }
    let store = || StoreRecord::read(&home, "shop").unwrap().unwrap();
    let sandbox = || SandboxRecord::read(&home, "work").unwrap().unwrap();
    let written = |path| layerfs_home::disk::read_record(path).unwrap().unwrap();
    let paths = [
        paths::store_record(&home, "shop"),
        paths::sandbox_record(&home, "work"),
    ];
    assert_eq!(*store().to_record(), written(&paths[0]));
    assert_eq!(sandbox().to_record(), written(&paths[1]));
    assert_eq!(store().dial_revision(), None);
    assert_eq!(sandbox().daemon_of("shop").unwrap().dials(), None);

    let id = layerfs_inspect::node::kind::Id::new(Kind::Daemon, "work/shop");
    let judged = || daemon::login(&home, &id, Verdict::ok());
    assert_eq!(judged(), Verdict::ok());
    let changed = store().with_new_dial_revision().unwrap();
    changed.write(&home).unwrap();
    finding(&judged(), Status::Warning, daemon::LOGIN);
    let dials = changed.dial_revision();
    let settled = sandbox().after_mount("shop", 16, (Some(true), false), dials);
    settled.unwrap().write(&home).unwrap();
    assert_eq!(judged(), Verdict::ok());
}

#[test]
fn confirmed_dead_local_daemon_emits_reclaim_remedy_but_live_or_worker_emits_none() {
    use layerfs_home::disk::{paths, write_record};
    use layerfs_inspect::doctor::probe::remote;
    use layerfs_os::process::LocalProcess;
    use layerfs_sandbox::record::{DaemonRecord, Local};
    use std::time::Instant;

    let home = home();
    fake::recorded(&home, &fake::id(1), "agent");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    fake::keys(&home, &address, vec![51; 32]);

    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let dead = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let daemon_dir = paths::sandbox_dir(&home, "sb").join("daemon").join("s");
    let write_daemon = |proc: LocalProcess| {
        let rec = DaemonRecord::local(Local {
            platform: "mac".to_owned(),
            name: "layerfs-0123456789abcdef-sb".to_owned(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: layerfs_home::lock::flock::euid(),
            gid: layerfs_home::lock::flock::egid(),
            directory: daemon_dir.display().to_string(),
            port: Some(9),
            process: Some((proc.pid, proc.start, format!("{:032x}", proc.boot.unwrap()))),
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        })
        .of_store("s", 4);
        write_record(&daemon_dir.join("record.json"), &rec.to_record()).unwrap();
    };

    // Confirmed dead locally: emits proven remedy.
    write_daemon(dead);
    let verdict = daemon_probe(&home);
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some(daemon::ANSWER));
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("daemon_stopped")
    );
    let remedy = verdict.remedy.expect("proven dead-daemon remedy");
    assert_eq!(remedy.id, daemon::RECLAIM_WORKSPACES);
    assert_eq!(remedy.steps.len(), 1);
    assert_eq!(remedy.steps[0].args.get_text("workspace"), Some("sb:agent"));

    // Worker subtree path must never carry a remedy over the wire.
    let nodes = remote::subtree(&home, "sb", Instant::now() + remote::WINDOW);
    assert!(nodes[1].1.remedy.is_none(), "{nodes:?}");
    let encoded = remote::encode(&nodes);
    remote::decode("sb", &encoded).unwrap();

    // Live process on the record: never emits dead-daemon remedy.
    let me = LocalProcess::observe(std::process::id()).unwrap();
    write_daemon(me);
    let verdict = daemon_probe(&home);
    finding(&verdict, Status::Error, daemon::ANSWER);
    assert_eq!(
        evidence(&verdict, "cause"),
        SdkValue::text("connection_refused")
    );
}
