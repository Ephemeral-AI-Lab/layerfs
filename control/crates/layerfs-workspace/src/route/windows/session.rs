//! Public owner of a single foreground Windows process. No daemon
//! configuration or controller key is written to disk. The install
//! directory and the caller's runtime parent must both be trusted.
use layerfs_home::{disk, names::ProjectRef, record::token::random, reply::outcome::refused};
use layerfs_protocol::{
    daemon::{DaemonPhase, HelloRequest, Reply, Request},
    duplex,
    provision::daemon_setup::{DaemonLimits, DaemonSetup, IdleExit, IDLE_EXIT_MARKER},
    sdk::{hex, SdkRefusal, SdkValue},
    KernelRoute,
};
use layerfs_sandbox::internal::{installed_service, wait_service, Control};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::{Child, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

pub(super) type Result<T> = std::result::Result<T, SdkRefusal>;
const STARTUP: Duration = Duration::from_secs(10);
const ANON: u32 = u32::MAX - 1;

pub(super) fn unavailable(why: &str) -> SdkRefusal {
    refused("Unavailable", why)
}
pub(super) fn bad_path() -> SdkRefusal {
    refused("InvalidInput","provide a fresh directory name below an existing private NTFS runtime, separate from the home")
}

/// Own a local Windows NFS service. Keep the session alive for all
/// Workspace calls. Close all clients and unmount every Workspace before
/// waiting for idle exit. Dropping the session never kills a service,
/// unmounts a Workspace, publishes changes or removes a backing file.
pub struct WindowsNfsSession {
    child: Child,
    service_pid: u32,
    mounts: Option<layerfs_store::backend::sqlite::MountCustody>,
    guard: Option<File>,
    marker: Receiver<bool>,
    endpoint: SocketAddr,
    client: [u8; 32],
    server: [u8; 32],
    instance: [u8; 32],
    store: String,
    parents: Vec<File>,
}

impl WindowsNfsSession {
    /// Start the adjacent layerfs-service.exe once, using the supplied
    /// LayerFS root and a project made by the public Windows calls. The
    /// caller owns the private runtime parent. The state directory and
    /// its sibling .guard must not exist. Retain them on every outcome.
    pub fn start(root: &Path, project: &str, state: &Path) -> Result<Self> {
        Self::start_with(root, project, None, |_| Ok((state.to_owned(), ())))
            .map(|(session, ())| session)
    }

    // Refuse a missing installation, project or companion before a CLI-owned
    // directory is created. Keep the verified Store and image pinned across
    // allocation and launch, exactly as for a caller-supplied runtime.
    pub(super) fn start_with<T>(
        root: &Path,
        project: &str,
        cli_id: Option<&str>,
        allocate: impl FnOnce(&Path) -> Result<(PathBuf, T)>,
    ) -> Result<(Self, T)> {
        let project = ProjectRef::parse(project)?;
        let home = disk::root::home(Some(root))?;
        disk::opened(&home)?;
        let (exe, _pin) = image()?;
        let (store, mounts) =
            layerfs_store::backend::sqlite::installed_with_custody(&home, &project)?;
        let (state, owner) = allocate(&home)?;
        let state = state.as_path();
        let mut parents = runtime(state, &home)?;
        let guard_path = format!("{}.guard", state.to_str().ok_or_else(bad_path)?);
        let client = duplex::generate_keypair().map_err(|_| unavailable("controller key"))?;
        let server = duplex::generate_keypair().map_err(|_| unavailable("service key"))?;
        let setup = DaemonSetup {
            listen: "127.0.0.1:0".into(),
            private_key: server.private,
            control_peer: client.public,
            route: KernelRoute::Nfs,
            overlay: state
                .join("template.sqlite")
                .to_str()
                .ok_or_else(bad_path)?
                .into(),
            mounts: state
                .with_file_name("unused-mounts")
                .to_str()
                .ok_or_else(bad_path)?
                .into(),
            command_uid: ANON,
            command_gid: ANON,
            limits: DaemonLimits {
                connections: 8,
                handshake_ms: 5000,
                idle_ttl_ms: 16000,
                request_deadline_ms: 20000,
                cache_bytes: 16 * 1024 * 1024,
                namespaces: 8,
                pager_kib: 512,
                serial_low_water: 0,
            },
            store,
            idle_exit: Some(IdleExit {
                after_ms: 1000,
                guard: guard_path.clone(),
            }),
        };
        let record = setup.encode().map_err(|_| bad_path())?;
        if record.len() > 8192 {
            return Err(bad_path());
        }
        fs::create_dir(state).map_err(|_| bad_path())?;
        let guard = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(1)
            .open(guard_path)
            .map_err(|_| bad_path())?;
        parents.push(
            disk::pin_runtime_parents(&state.join("template.sqlite"))
                .map_err(|_| bad_path())?
                .pop()
                .ok_or_else(bad_path)?,
        );
        let (mut launcher, supervised) = super::owner::launcher(&exe, root, cli_id)?;
        let mut child = launcher
            .creation_flags(0x0800_0000)
            .current_dir(exe.parent().ok_or_else(bad_path)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| unavailable("cannot launch the installed Windows service"))?;
        // Before this function returns the caller has no authority to bind
        // anything. On a setup failure, release only this owner's guard.
        let startup = connect(
            &mut child,
            record,
            &client.private,
            server.public,
            supervised,
        );
        match startup {
            Ok(Ready {
                endpoint,
                instance,
                marker,
                service_pid,
            }) => Ok((
                Self {
                    child,
                    service_pid,
                    mounts: Some(mounts),
                    guard: Some(guard),
                    marker,
                    endpoint,
                    client: client.private,
                    server: server.public,
                    instance,
                    store: project.store.as_str().to_owned(),
                    parents,
                },
                owner,
            )),
            Err(error) => {
                drop(guard);
                if wait_service(&mut child, Duration::from_secs(6)).is_none() {
                    return Err(refused("Unresolved","Windows startup failed and process exit is unconfirmed. Retain the runtime"));
                }
                Err(error)
            }
        }
    }

    // A CLI launch has exactly one successful offer. Capture its admission
    // operation before letting go of the startup writer or the Store pins.
    pub(super) fn registration<'a>(
        &'a self,
        place: &layerfs_home::secret::windows::ControllerRecords,
        branch: &'a str,
        workspace: [u8; 32],
    ) -> Result<layerfs_store::backend::sqlite::CliRegistration<'a>> {
        self.mounts
            .as_ref()
            .ok_or_else(|| unavailable("service owner is closing"))?
            .cli_registration(place, branch, workspace, self.service_pid, &self.instance)
    }

    /// The specific process this caller started, for diagnostics only.
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    /// Create the private controller input for one mount at a caller-
    /// reserved 127.0.x.y address (both final octets from 1 through 254).
    /// Give its JSON only to the controller argument or a private CLI
    /// stdin pipe. Keep the result and add namespace and mount from the
    /// one successful offer before issuing follow-up calls.
    pub fn controller(&self, address: Ipv4Addr) -> Result<SdkValue> {
        let [127, 0, row @ 1..=254, col @ 1..=254] = address.octets() else {
            return Err(refused(
                "InvalidInput",
                "use a reserved 127.0.x.y discovery address",
            ));
        };
        if self.guard.is_none() {
            return Err(unavailable("service owner is closing"));
        }
        let mut id = random()?;
        id[0] = row - 1;
        id[2] = col - 1;
        Ok(self.authority(id))
    }

    pub(super) fn authority(&self, id: [u8; 32]) -> SdkValue {
        SdkValue::map([
            ("port", SdkValue::Int(i64::from(self.endpoint.port()))),
            ("client", SdkValue::text(hex(&self.client))),
            ("server", SdkValue::text(hex(&self.server))),
            ("instance", SdkValue::text(hex(&self.instance))),
            ("store", SdkValue::text(&self.store)),
            ("workspace", SdkValue::text(hex(&id))),
        ])
    }

    /// After an abnormal exit, settle one exact mount registration from
    /// the original private answer. Stop all calls first. No client drain,
    /// unmount, Commit, discard or file deletion is implied. Do this before
    /// transferring the original child for late unmount observation.
    pub fn release_lost_mount(&mut self, branch: &str, workspace: &str) -> Result<()> {
        self.mounts
            .as_ref()
            .ok_or_else(|| refused("InvalidInput", "session already closed"))?
            .release_after_exit(&mut self.child, &self.instance, branch, workspace)
    }

    /// Transfer the original child to this controller's loss observer.
    /// Stop issuing calls first. Keep the runtime private and stable and
    /// retain each original UNC offer. This consumes the session, releasing
    /// its guard and directory pins. It neither kills the process nor proves
    /// that it exited. Use the same child to verify an abnormal exit before
    /// observing late unmounts. For ordinary idle shutdown use [Self::finish].
    #[must_use]
    pub fn into_service_process(self) -> Child {
        self.child
    }

    /// Release the controller guard once. Success requires this process
    /// to exit zero with its idle marker. No client close or replay is
    /// implied by a timeout. Retain all runtime files.
    pub fn finish(&mut self) -> Result<()> {
        let guard = self
            .guard
            .take()
            .ok_or_else(|| refused("InvalidInput", "guard already released"))?;
        drop(guard);
        if wait_service(&mut self.child, Duration::from_secs(6))
            .is_some_and(|status| status.success())
            && self.marker.recv_timeout(Duration::from_secs(1)) == Ok(true)
        {
            self.mounts = None;
            self.parents.clear();
            Ok(())
        } else {
            Err(refused(
                "Unresolved",
                "clean Windows service exit unconfirmed. Keep the runtime and controller receipts",
            ))
        }
    }
}

fn runtime(state: &Path, home: &Path) -> Result<Vec<File>> {
    let parent = state.parent().ok_or_else(bad_path)?;
    if !matches!(state.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || !state.is_absolute()
        || parent.parent().is_none()
        || state.components().collect::<PathBuf>().as_os_str() != state.as_os_str()
        || state.to_str().is_none()
    {
        return Err(bad_path());
    }
    let held = disk::pin_runtime_parents(state).map_err(|_| bad_path())?;
    let actual = fs::canonicalize(parent).map_err(|_| bad_path())?;
    let main = fs::canonicalize(home).map_err(|_| bad_path())?;
    if actual.starts_with(&main) || main.starts_with(&actual) {
        return Err(bad_path());
    }
    let guard = PathBuf::from(format!("{}.guard", state.to_str().ok_or_else(bad_path)?));
    let mounts = state.with_file_name("unused-mounts");
    if state
        .file_name()
        .is_none_or(|s| s.eq_ignore_ascii_case(std::ffi::OsStr::new("unused-mounts")))
        || [state, &guard, &mounts]
            .iter()
            .any(|p| !matches!(fs::symlink_metadata(p),Err(e) if e.kind()==io::ErrorKind::NotFound))
    {
        return Err(bad_path());
    }
    Ok(held)
}

/// Admit only the installed sibling and hold it against writers and
/// replacement. The build marker detects packaging mistakes before setup.
/// The authenticated Hello later checks the digest against this package.
pub(super) fn image() -> Result<(PathBuf, File)> {
    let missing = || unavailable("unverified Windows service build companion");
    let path = std::env::current_exe()
        .map_err(|_| missing())?
        .with_file_name("layerfs-service.exe");
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(&path)
        .map_err(|_| missing())?;
    let meta = file.metadata().map_err(|_| missing())?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err(missing());
    }
    let commit = option_env!("LAYERFS_BUILD_COMMIT").ok_or_else(missing)?;
    let state = match option_env!("LAYERFS_BUILD_DIRTY") {
        Some("true") => "dirty",
        Some("false") => "clean",
        _ => return Err(missing()),
    };
    let stamp = format!("{commit}:{state}");
    if layerfs_protocol::daemon::DaemonBuild::commit_of(&stamp).is_none() {
        return Err(missing());
    }
    let expected = format!("layerfs-build-identity:{stamp}");
    let mut buffer = [0u8; 32768];
    let mut carry = 0;
    loop {
        let n = file.read(&mut buffer[carry..]).map_err(|_| missing())?;
        if n == 0 {
            return Err(missing());
        }
        let end = carry + n;
        if buffer[..end]
            .windows(expected.len())
            .any(|w| w == expected.as_bytes())
        {
            return Ok((path, file));
        }
        carry = end.min(expected.len() - 1);
        buffer.copy_within(end - carry..end, 0);
    }
}

// Drain without retaining messages. Only a complete line on stderr and
// exit zero from the same child together establish the clean idle exit.
fn idle_marker(input: impl Read) -> io::Result<bool> {
    let marker = IDLE_EXIT_MARKER.as_bytes();
    let mut reader = BufReader::new(input);
    let mut line = Vec::with_capacity(marker.len() + 2);
    let mut first = true;
    let mut confirmed = false;
    loop {
        line.clear();
        let n = Read::by_ref(&mut reader)
            .take((marker.len() + 2) as u64)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(confirmed);
        }
        if first {
            if let Some(text) = line.strip_suffix(b"\n") {
                confirmed |= text.strip_suffix(b"\r").unwrap_or(text) == marker;
            }
        }
        first = line.ends_with(b"\n");
    }
}

struct Ready {
    endpoint: SocketAddr,
    instance: [u8; 32],
    marker: Receiver<bool>,
    service_pid: u32,
}

fn connect(
    child: &mut Child,
    record: Vec<u8>,
    client: &[u8; 32],
    server: [u8; 32],
    supervised: bool,
) -> Result<Ready> {
    let failed = || unavailable("Windows service setup did not confirm readiness");
    let mut input = child.stdin.take().ok_or_else(failed)?;
    let out = child.stdout.take().ok_or_else(failed)?;
    let err = child.stderr.take().ok_or_else(failed)?;
    let (end, marker) = mpsc::sync_channel(1);
    thread::Builder::new()
        .spawn(move || {
            let _ = end.send(idle_marker(err).unwrap_or(false));
        })
        .map_err(|_| failed())?;
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .spawn(move || {
            if input.write_all(&record).is_err() {
                return;
            }
            drop(input);
            let mut line = String::new();
            if BufReader::new(out.take(128)).read_line(&mut line).is_ok() {
                let _ = sender.send(line);
            }
        })
        .map_err(|_| failed())?;
    let line = receiver.recv_timeout(STARTUP).map_err(|_| failed())?;
    let (service_pid, line) = if supervised {
        let (source, rest) = line.split_once(' ').ok_or_else(failed)?;
        let pid = source
            .parse::<u32>()
            .ok()
            .filter(|p| *p != 0 && *p != child.id() && source == p.to_string())
            .ok_or_else(failed)?;
        (pid, rest)
    } else {
        (child.id(), line.as_str())
    };
    let addr: SocketAddr = line
        .strip_prefix("LAYERFS_DAEMON_LISTEN ")
        .and_then(|s| s.strip_suffix('\n'))
        .and_then(|s| s.parse().ok())
        .ok_or_else(failed)?;
    if addr.ip() != Ipv4Addr::LOCALHOST
        || addr.port() == 0
        || line != format!("LAYERFS_DAEMON_LISTEN {addr}\n")
    {
        return Err(failed());
    }
    let stream = TcpStream::connect_timeout(&addr, STARTUP).map_err(|_| failed())?;
    stream
        .set_read_timeout(Some(STARTUP))
        .map_err(|_| failed())?;
    stream
        .set_write_timeout(Some(STARTUP))
        .map_err(|_| failed())?;
    let mut control = Control::new(duplex::initiate(stream, client, server).map_err(|_| failed())?);
    let Ok(Reply::Hello(hello)) = control.call(Request::Hello(HelloRequest {
        expected_instance: None,
        wait_for_store: false,
    })) else {
        return Err(failed());
    };
    if hello.phase != DaemonPhase::ControlReady
        || hello.store_sqlite.is_none()
        || hello.store_session != layerfs_protocol::daemon::StoreSession::Open
        || hello.instance == [0; 32]
    {
        return Err(failed());
    }
    installed_service(&hello.build).map_err(unavailable)?;
    if !matches!(control.call(Request::EndSession), Ok(Reply::SessionEnded)) {
        return Err(failed());
    }
    Ok(Ready {
        endpoint: addr,
        instance: hello.instance,
        marker,
        service_pid,
    })
}
