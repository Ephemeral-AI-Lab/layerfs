use layerfs_protocol::sdk::SdkValue;

pub(super) fn example() -> SdkValue {
    SdkValue::map([
        ("port", SdkValue::Int(1)),
        ("client", SdkValue::text("03".repeat(32))),
        ("server", SdkValue::text("05".repeat(32))),
        ("instance", SdkValue::text("07".repeat(32))),
        ("workspace", SdkValue::text("09".repeat(32))),
        ("store", SdkValue::text("store")),
    ])
}

use super::{fixture, json};
use layerfs_home::disk::with_field;
use layerfs_protocol::daemon::{DaemonPhase, HelloRequest, Reply, Request};
use layerfs_protocol::{duplex, sdk::hex, DaemonStore};
use layerfs_sandbox::internal::Control;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(12);
pub(super) const ANON: u32 = u32::MAX - 1;

/// The test owner selects an unused discovery range before starting the
/// test. A missing variable preserves the documented default addresses.
pub(super) fn address(slot: u8) -> Ipv4Addr {
    assert!(slot < 254);
    let column = slot + 1;
    let row = match std::env::var("LAYERFS_TEST_UNC_OCTET") {
        Err(std::env::VarError::NotPresent) => column,
        Ok(value) => value
            .parse::<u8>()
            .ok()
            .filter(|n| (1..=254).contains(n) && n.to_string() == value)
            .expect("invalid preflighted loopback address"),
        Err(_) => panic!("invalid loopback octet"),
    };
    Ipv4Addr::new(127, 0, row, column)
}

pub(super) struct Daemon<P = fixture::Process> {
    cli: PathBuf,
    pub process: P,
    pub config: SdkValue,
    pub state: PathBuf,
    pub home: PathBuf,
}

/// Supply fresh credentials through an anonymous pipe, observe the daemon's
/// authenticated instance once, then exercise independent CLI processes.
pub(super) fn start(root: &Path, phase: &str, store: &DaemonStore) -> Daemon {
    let exe = PathBuf::from(std::env::var_os("LAYERFS_TEST_DAEMON").unwrap());
    let cli = PathBuf::from(std::env::var_os("LAYERFS_TEST_CLI").unwrap());
    start_pair(root, phase, store, exe, cli)
}

pub(super) fn start_pair(
    root: &Path,
    phase: &str,
    store: &DaemonStore,
    exe: PathBuf,
    cli: PathBuf,
) -> Daemon {
    let state = root.join(phase);
    std::fs::create_dir(&state).unwrap();
    assert!(exe.is_absolute() && exe.is_file());
    let (mut setup, client, server) = fixture::setup_store(store.clone(), &state);
    setup.command_uid = ANON;
    setup.command_gid = ANON;
    let mut process = fixture::Process::start(&exe);
    let stdout = process.0.stdout.take().unwrap();
    let (sender, reader) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut line = String::new();
        if BufReader::new(stdout).read_line(&mut line).is_ok() {
            let _ = sender.send(line);
        }
    });
    process.input(&setup.encode().unwrap());
    let line = reader.recv_timeout(WAIT).expect("Windows startup");
    let addr: SocketAddr = line
        .trim_end()
        .strip_prefix("LAYERFS_DAEMON_LISTEN ")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(addr.port(), 0);
    let stream = TcpStream::connect_timeout(&addr, WAIT).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    let mut control = Control::new(duplex::initiate(stream, &client.private, server).unwrap());
    let Reply::Hello(hello) = control
        .call(Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }))
        .unwrap()
    else {
        panic!("startup has no Hello");
    };
    assert_eq!(hello.phase, DaemonPhase::ControlReady);
    assert!(matches!(
        control.call(Request::EndSession),
        Ok(Reply::SessionEnded)
    ));
    let config = SdkValue::map([
        ("port", SdkValue::Int(i64::from(addr.port()))),
        ("client", SdkValue::text(hex(&client.private))),
        ("server", SdkValue::text(hex(&server))),
        ("instance", SdkValue::text(hex(&hello.instance))),
        ("store", SdkValue::text("store")),
    ]);
    Daemon {
        cli,
        process,
        config,
        state,
        home: root.join("controller"),
    }
}

impl Daemon {
    // Reserve only the two discovery bytes for the preflighted address.
    // Never reuse a fixed Workspace identity across tests or restarts.
    pub fn fresh(&self, slot: u8) -> SdkValue {
        let mut id = layerfs_home::record::token::random().unwrap();
        let [_, _, row, column] = address(slot).octets();
        id[0] = row - 1;
        id[2] = column - 1;
        with_field(self.config.clone(), "workspace", SdkValue::text(hex(&id)))
    }
}
impl Daemon<layerfs_api::WindowsNfsSession> {
    // Only the owner controls service lifetime. Worker threads need
    // the per-call CLI inputs and paths, never the private child.
    pub fn separate(self) -> (layerfs_api::WindowsNfsSession, Daemon<()>) {
        let Self {
            process,
            cli,
            config,
            state,
            home,
        } = self;
        (
            process,
            Daemon {
                process: (),
                cli,
                config,
                state,
                home,
            },
        )
    }
    pub fn local(root: &Path, state: PathBuf, id: u8) -> Self {
        let process = layerfs_api::WindowsNfsSession::start(root, "store/windows", &state)
            .expect("public Windows NFS session");
        let config = process.controller(address(id)).unwrap();
        Self {
            cli: PathBuf::from(std::env::var_os("LAYERFS_TEST_CLI").unwrap()),
            process,
            config,
            state,
            home: root.to_owned(),
        }
    }
}
impl<P> Daemon<P> {
    pub fn run(&self, input: &SdkValue, args: &[&str], error: Option<&str>) -> SdkValue {
        self.command(&self.cli, input, args, error, WAIT)
    }

    /// A live replacement has a separate bounded wait for Windows idle.
    pub fn install(&self, input: &SdkValue, args: &[&str], error: Option<&str>) -> SdkValue {
        assert_eq!(args[0], "commit");
        assert!(input.get("flush_files").is_some());
        self.command(
            &self.cli,
            input,
            args,
            error,
            WAIT + Duration::from_secs(23),
        )
    }

    pub(super) fn reject_other(&self, cli: &Path, input: &SdkValue, args: &[&str], reason: &str) {
        let refusal = self.command(cli, input, args, Some("Unavailable"), WAIT);
        let message = refusal.get_text("message").unwrap();
        assert!(message.contains("service build"));
        assert!(message.contains(reason), "{message}");
    }

    fn command(
        &self,
        cli: &Path,
        input: &SdkValue,
        args: &[&str],
        error: Option<&str>,
        budget: Duration,
    ) -> SdkValue {
        assert!(cli.is_absolute() && cli.is_file());
        let mut child = Command::new(cli)
            .arg("workspace")
            .args(args)
            .args(["--json", "--detail", "--controller-stdin"])
            .env("LAYERFS_ROOT", &self.home)
            .env_remove("LAYERFS_TEST_POSTGRES_URL")
            .env_remove("LAYERFS_TEST_WINDOWS_UNC")
            .env_remove("LAYERFS_TEST_UNC_OCTET")
            .env_remove("LAYERFS_TEST_DAEMON")
            .env_remove("LAYERFS_TEST_CLI")
            .env_remove("LAYERFS_TEST_PREVIOUS_CLI")
            .env_remove("LAYERFS_TEST_PREVIOUS_DAEMON")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(json::print(input).as_bytes())
            .unwrap();
        let limit = Instant::now() + budget;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= limit {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("Windows CLI {} timed out", args[0]);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = child.wait_with_output().unwrap();
        let raw = if result.status.success() {
            &result.stdout
        } else {
            &result.stderr
        };
        let text = std::str::from_utf8(raw).unwrap().trim();
        assert!(!text.contains(self.config.get_text("client").unwrap()));
        let value = json::parse(text).unwrap_or_else(|_| {
            panic!(
                "{} did not answer JSON, exit {:?}",
                args[0],
                result.status.code()
            )
        });
        if let Some(code) = value.get_text("error") {
            println!("CHECK CLI {} refusal {code}", args[0]);
        }
        assert_eq!(value.get_text("error"), error, "CLI {} response", args[0]);
        assert_eq!(result.status.success(), error.is_none());
        value
    }

    pub fn check_trace(&self, private_share: &str) {
        let trace = std::fs::read_to_string(self.home.join("home/trace/calls.jsonl")).unwrap();
        assert!(trace.contains("--controller-stdin") && trace.contains(" bytes>"));
        for field in ["client", "server", "instance"] {
            assert!(!trace.contains(self.config.get_text(field).unwrap()));
        }
        assert!(!trace.contains(private_share));
    }
}
