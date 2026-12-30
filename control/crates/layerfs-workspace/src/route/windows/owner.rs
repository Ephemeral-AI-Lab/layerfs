//! The standalone executable's private process role. The command that
//! answers the user exits promptly. One wait on the service it launched
//! lets this owner act on an abnormal exit without a PID lookup or timer.
use super::session::{bad_path, image, unavailable, Result, WindowsNfsSession};
use layerfs_home::{disk, secret::windows::ControllerRecords};
use layerfs_store::backend::sqlite::release_cli_loss;
use std::{
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    os::windows::process::CommandExt,
    path::Path,
    process::{ChildStdout, Command, Stdio},
    sync::OnceLock,
};

// Only the entry point of the standalone binary opts in. A library
// caller must never relaunch an embedding application as a subprocess.
static STANDALONE: OnceLock<Role> = OnceLock::new();

enum Role {
    Mount,
    Unmount(fn() -> io::Result<()>),
}

impl WindowsNfsSession {
    /// Private invocation used only by the Windows executable.
    #[doc(hidden)]
    pub const CLI_OWNER: &'static str = "--windows-nfs-owner-stdin";

    /// A receiving process gets only an encrypted, single-use handoff.
    #[doc(hidden)]
    pub const CLI_DRAIN: &'static str = "--windows-nfs-drain-stdin";

    /// The one-command binary supports the private process roles.
    #[doc(hidden)]
    pub fn enable_cli_owner() {
        let _ = STANDALONE.set(Role::Mount);
    }

    /// The executable supplies its own stream boundary. Registering it
    /// does nothing to the streams of a normal unmount.
    #[doc(hidden)]
    pub fn enable_cli_unmount(isolate: fn() -> io::Result<()>) {
        let _ = STANDALONE.set(Role::Unmount(isolate));
    }

    /// Answer late Windows unmounts after both original processes were
    /// lost. This process has no service, Workspace, or mount authority.
    #[doc(hidden)]
    pub fn drain_cli_peer(id: &str) -> Result<()> {
        if io::stdin().is_terminal() || io::stdout().is_terminal() {
            return Err(bad_path());
        }
        let home = disk::root::home(None)?;
        let mut grant = Vec::new();
        io::stdin()
            .take(65537)
            .read_to_end(&mut grant)
            .map_err(|_| bad_path())?;
        if grant.is_empty() || grant.len() > 65536 {
            return Err(bad_path());
        }
        let (offer, token) = layerfs_store::backend::sqlite::consume_cli_drain(&home, id, grant)?;
        let host = layerfs_protocol::daemon::WindowsNfsEndpoint::unc_host(token);
        let root = offer.get().get_text("path").ok_or_else(bad_path)?;
        let port = offer
            .get()
            .get_int("nfs_port")
            .and_then(|n| u16::try_from(n).ok())
            .filter(|p| *p >= 1024)
            .ok_or_else(bad_path)?;
        if !root.starts_with(&format!(r"\\{host}\")) {
            return Err(bad_path());
        }
        // Bind exactly once on the old Workspace's address. Never take
        // over a listener, answer discovery or grant an NFS mount.
        let socket = std::net::TcpListener::bind((host, port))
            .map_err(|_| unavailable("retired UNC address unavailable"))?;
        layerfs_nfs::LostUnc::on_retired_socket(socket, Path::new(root))
            .and_then(|observer| observer.wait())
            .map_err(|_| unavailable("retired UNC client drain unconfirmed"))
    }

    /// Run one private owner. Its stdin is the existing setup pipe. No
    /// CLI arguments carry service configuration or control credentials.
    #[doc(hidden)]
    pub fn own_cli_service(id: &str) -> Result<()> {
        if io::stdin().is_terminal() || io::stdout().is_terminal() {
            return Err(bad_path());
        }
        let home = disk::root::home(None)?;
        let place = ControllerRecords::open(&home, id)?;
        place.check_launch()?;
        let (exe, pin) = image()?;
        let mut child = Command::new(&exe)
            .arg("--windows-nfs-stdin")
            .creation_flags(0x0800_0000)
            .current_dir(exe.parent().ok_or_else(bad_path)?)
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|_| unavailable("cannot start the installed service"))?;
        let pid = child.id();
        // Even if the launcher's reply pipe closes, keep the exact Child
        // until termination. Missing or unverifiable offers stay protected.
        let sent = child
            .stdout
            .take()
            .is_some_and(|out| relay(out, pid).is_ok());
        let status = child
            .wait()
            .map_err(|_| unavailable("Windows service exit is unknown"))?;
        if !status.success() {
            if let Some(receipt) = release_cli_loss(&home, id, Some(pid))? {
                // The redirector can serialize a new UNC drain behind
                // UMNT for the lost export. With the original Child in
                // hand there is no handoff or separate observer process.
                let root = receipt.offer().get_text("path").ok_or_else(bad_path)?;
                let port = receipt
                    .offer()
                    .get_int("nfs_port")
                    .and_then(|n| u16::try_from(n).ok())
                    .ok_or_else(bad_path)?;
                let observer = layerfs_nfs::LostUnc::after_exit(&mut child, Path::new(root), port)
                    .map_err(|_| unavailable("cannot observe the lost UNC export"))?;
                drop(pin);
                observer
                    .wait()
                    .map_err(|_| unavailable("lost UNC client drain unconfirmed"))?;
            }
            return Err(unavailable("Windows service exited abnormally"));
        }
        if !sent {
            return Err(unavailable("Windows service startup was not confirmed"));
        }
        Ok(())
    }
}

pub(super) fn standalone() -> bool {
    matches!(STANDALONE.get(), Some(Role::Mount))
}

// Only the executable can delegate an old UMNT. The conditional
// release is already final even if this optional observation fails.
pub(super) fn drain_peer(
    root: &Path,
    id: &str,
    released: layerfs_store::backend::sqlite::ReleasedCliMount,
) {
    let Some(role) = STANDALONE.get() else {
        return;
    };
    let Some(grant) = released.into_drain_grant() else {
        return;
    };
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    let Some(parent) = program.parent() else {
        return;
    };
    // Mount isolated its streams before service launch. An unavailable
    // unmount does so only here, after the release yielded a usable grant.
    if let Role::Unmount(isolate) = role {
        if isolate().is_err() {
            return;
        }
    }
    if let Ok(mut child) = Command::new(&program)
        .arg(WindowsNfsSession::CLI_DRAIN)
        .arg(id)
        .env("LAYERFS_ROOT", root)
        .creation_flags(0x0800_0000)
        .current_dir(parent)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(&grant);
        }
    }
}

pub(super) fn launcher(exe: &Path, root: &Path, id: Option<&str>) -> Result<(Command, bool)> {
    if let Some(id) = id.filter(|_| standalone()) {
        let program = std::env::current_exe().map_err(|_| bad_path())?;
        let mut command = Command::new(program);
        command
            .arg(WindowsNfsSession::CLI_OWNER)
            .arg(id)
            .env("LAYERFS_ROOT", root);
        return Ok((command, true));
    }
    let mut direct = Command::new(exe);
    direct.arg("--windows-nfs-stdin");
    Ok((direct, false))
}

// Forward only the readiness line. The caller still authenticates Hello,
// the instance and the exact installed service build before Bind.
fn relay(output: ChildStdout, pid: u32) -> io::Result<()> {
    let mut line = Vec::new();
    BufReader::new(output.take(128)).read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut out = io::stdout().lock();
    write!(out, "{pid} ")?;
    out.write_all(&line)?;
    out.flush()
}
