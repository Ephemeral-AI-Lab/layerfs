//! The private helper owns only the SMB session, never the Store or Commit.
use super::store::{process, Route};
use crate::local::{write_new, Home, Result};
use layerfs_win32::private;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    process::{Child, ChildStdin, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

struct Runtime(PathBuf);
const PARTS: &[(&str, &str)] = &[
    ("bridge.py", include_str!("bridge.py")),
    ("Relay.cs", include_str!("Relay.cs")),
    ("host.ps1", include_str!("host.ps1")),
    ("mapping.ps1", include_str!("mapping.ps1")),
    ("server.py", include_str!("server.py")),
    ("idle.py", include_str!("idle.py")),
    ("serve.sh", include_str!("serve.sh")),
    ("smb.conf", include_str!("smb.conf")),
];
impl Runtime {
    fn create(home: &Home, token: &str) -> Result<Self> {
        let dir = home.directory().join(token);
        private::create(&dir)?;
        private::check(&dir)?;
        let files = Self(dir);
        for (name, source) in PARTS {
            write_new(&files.0.join(name), source.replace("\r\n", "\n").as_bytes())?;
        }
        Ok(files)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        for (name, _) in PARTS {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

pub(super) struct Driver {
    child: Child,
    out: mpsc::Receiver<std::io::Result<String>>,
    stopped: Arc<AtomicBool>,
    input: Option<ChildStdin>,
    _runtime: Runtime,
}
impl Driver {
    pub fn clear_stopped(home: &Home, token: &str) -> Result<()> {
        let dir = home.directory().join(token);
        if dir.try_exists()? {
            private::check(&dir)?;
            drop(Runtime(dir));
        }
        Ok(())
    }
    pub fn start(
        home: &Home,
        route: &Route,
        token: &str,
        path: &str,
        opts: &super::Options,
        wake: SocketAddr,
    ) -> Result<(Self, String)> {
        let files = Runtime::create(home, token)?;
        let mut command = process("pwsh")?;
        let mut child = command
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-File"])
            .arg(files.0.join("host.ps1"))
            .args([
                "-Distro",
                &route.distro,
                "-User",
                &route.user,
                "-Cli",
                &route.cli,
                "-Key",
                &route.key,
                "-Token",
                token,
                "-Drive",
                path,
                "-AclMode",
                if route.acl { "nt" } else { "share" },
                "-Fold",
                if opts.fold { "yes" } else { "no" },
                "-Reader",
                &opts.reader,
                "-Writer",
                &opts.writer,
            ])
            .stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take();
        let pipe = BufReader::new(child.stdout.take().ok_or("missing SMB pipe")?);
        let (tx, out) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let closed = stopped.clone();
        // Wake the blocked local listener on helper exit even with no
        // outstanding commands. A dead server must release the owner lease.
        std::thread::Builder::new()
            .name("smb-runtime".into())
            .spawn(move || {
                for line in pipe.lines() {
                    // No more than one reply can be outstanding. A second
                    // unsolicited line is a protocol failure, never block
                    // the EOF notification on a reader waiting at accept.
                    if tx.try_send(line).is_err() {
                        break;
                    }
                }
                closed.store(true, Ordering::Release);
                drop(tx);
                let _ = TcpStream::connect(wake);
            })?;
        let mut owner = Self {
            child,
            stopped,
            out,
            input,
            _runtime: files,
        };
        let details = owner.read()?;
        Ok((owner, details))
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn read(&mut self) -> Result<String> {
        let line = self
            .out
            .recv()
            .map_err(|_| "lost SMB runtime, inspect the WSL Workspace")??;
        let line = line.trim_end();
        line.strip_prefix("OK ")
            .map(str::to_string)
            .ok_or_else(|| format!("SMB runtime: {line}").into())
    }
    pub fn idle(&mut self) -> Result<()> {
        let input = self.input.as_mut().ok_or("SMB disconnected")?;
        writeln!(input, "idle")?;
        self.read().map(|_| ())
    }
    pub fn close(mut self) -> Result<()> {
        if let Some(mut input) = self.input.take() {
            writeln!(input, "close")?;
        }
        self.read()?;
        if !self.child.wait()?.success() {
            return Err("SMB runtime shutdown failed".into());
        }
        Ok(())
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

pub fn guest(invite: &str, path: &str, join: bool) -> Result<String> {
    super::drive_letter(path)?;
    let (owner, tag) = invite.split_once('.').ok_or("expected SMB invite")?;
    if !super::sid(owner) || tag.len() != 32 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid invite".into());
    }
    let mut cmd = process("pwsh")?;
    // The script is built in. User input never becomes PowerShell source.
    let action = if join {
        "Connect-Invite"
    } else {
        "Disconnect-Invite"
    };
    let code=format!("{}\ntry {{ {} ([Console]::ReadLine()) ([Console]::ReadLine()) }} catch {{ [Console]::Error.WriteLine($script:phase+' '+$_.Exception.GetBaseException().Message); exit 1 }}",include_str!("mapping.ps1"),action);
    let mut child = cmd
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &code,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    writeln!(
        child.stdin.take().ok_or("missing SMB invitation input")?,
        "{invite}\n{path}"
    )?;
    let result = child.wait_with_output()?;
    if !result.status.success() {
        return Err(format!(
            "SMB invitation failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(result.stdout)?.trim().to_string())
}
