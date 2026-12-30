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
    sync::atomic::{AtomicBool, Ordering},
};

// Only the entry point of the standalone binary opts in. A library
// caller must never relaunch an embedding application as a subprocess.
static STANDALONE: AtomicBool = AtomicBool::new(false);

impl WindowsNfsSession {
    /// Private invocation used only by the Windows executable.
    #[doc(hidden)]
    pub const CLI_OWNER: &'static str = "--windows-nfs-owner-stdin";

    /// The one-command binary supports the private owner entry point.
    #[doc(hidden)]
    pub fn enable_cli_owner() {
        STANDALONE.store(true, Ordering::Relaxed);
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
            if let Some(offer) = release_cli_loss(&home, id, Some(pid))? {
                // The redirector can serialize a new UNC drain behind
                // UMNT for the lost export. Only this exact Child can
                // authorize the old address. Never serve discovery or file requests.
                let root = offer.get().get_text("path").ok_or_else(bad_path)?;
                let port = offer
                    .get()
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

pub(super) fn launcher(exe: &Path, root: &Path, id: Option<&str>) -> Result<(Command, bool)> {
    if let Some(id) = id.filter(|_| STANDALONE.load(Ordering::Relaxed)) {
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
