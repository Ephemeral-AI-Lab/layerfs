//! Child ownership and the line protocol to the trusted companion.
use std::{
    fs,
    io::{self, BufRead, BufReader, Read},
    os::windows::fs::MetadataExt,
    path::{Component, Path, Prefix},
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc::{sync_channel, Receiver},
    thread,
    time::{Duration, Instant},
};

pub(crate) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid Windows Shell directory input",
    )
}

pub(crate) fn uncertain() -> io::Error {
    io::Error::other("Windows Shell result unconfirmed; check the directory before further edits")
}

// Only caller-owned deployment and scratch directories. No network or
// verbatim path, symlink or junction may select the foreground binaries.
pub(crate) fn directory(path: &Path) -> io::Result<()> {
    let mut parts = path.components();
    if !matches!(parts.next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || !matches!(parts.next(), Some(Component::RootDir))
        || parts.any(|p| !matches!(p, Component::Normal(_)))
    {
        return Err(invalid());
    }
    let mut current = std::path::PathBuf::new();
    for part in path.components() {
        current.push(part);
        if matches!(part, Component::Prefix(_)) {
            continue;
        }
        let meta = fs::symlink_metadata(&current)?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(crate) fn command(bin: &Path) -> io::Result<Command> {
    directory(bin)?;
    for name in ["layerfs-shell.exe", "layerfsview.dll"] {
        check_file(bin, name)?;
    }
    Ok(companion(bin, "layerfs-shell.exe"))
}

fn check_file(bin: &Path, name: &str) -> io::Result<()> {
    let meta = fs::symlink_metadata(bin.join(name))?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err(invalid());
    }
    Ok(())
}

fn companion(bin: &Path, name: &str) -> Command {
    let mut cmd = Command::new(bin.join(name));
    cmd.current_dir(bin)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for k in [
        "SYSTEMROOT",
        "WINDIR",
        "SYSTEMDRIVE",
        "USERPROFILE",
        "APPDATA",
        "PROGRAMDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "PROCESSOR_ARCHITECTURE",
    ] {
        if let Some(value) = std::env::var_os(k) {
            cmd.env(k, value);
        }
    }
    cmd
}

pub(crate) fn explorer(bin: &Path, marker: Option<&Path>) -> io::Result<()> {
    use std::io::Write;

    let name = "layerfs-explorer.exe";
    directory(bin)?;
    check_file(bin, name)?;
    let action = if marker.is_some() {
        "--open"
    } else {
        "--check"
    };
    let mut opener = Owned(companion(bin, name).arg(action).spawn()?);
    if let Some(path) = marker {
        let mut pipe = opener.0.stdin.take().ok_or_else(invalid)?;
        writeln!(pipe, "{}", path.to_str().ok_or_else(invalid)?)?;
    }
    // Only the private opener belongs to us. Even a successful open
    // requires separate confirmation from the broker.
    let code = opener
        .status_within(Duration::from_secs(8))?
        .and_then(|status| status.code());
    let message = match code {
        Some(0) => return Ok(()),
        Some(11) => "File Explorer requires an ordinary interactive desktop in this logon",
        Some(12) => "LayerFS Shell folder registration absent or mismatched",
        Some(13) => "Windows did not bind the marker to the LayerFS Shell folder",
        Some(14) => "Shell or registration changed before open",
        Some(15) => "Windows declined the folder open request",
        _ if marker.is_none() => return Err(io::Error::other("File Explorer check unconfirmed")),
        _ => return Err(io::Error::other("File Explorer open unconfirmed")),
    };
    Err(io::Error::new(io::ErrorKind::Unsupported, message))
}

pub(crate) struct Owned(pub Child);
impl Owned {
    pub(crate) fn status_within(
        &mut self,
        duration: Duration,
    ) -> io::Result<Option<std::process::ExitStatus>> {
        layerfs_os::process::wait(Instant::now() + duration, Duration::from_millis(10), || {
            self.0.try_wait()
        })
    }

    pub(crate) fn finish(&mut self, normal: i32) -> io::Result<()> {
        match self.status_within(Duration::from_secs(2))? {
            Some(status) if status.code() == Some(normal) => Ok(()),
            _ => Err(uncertain()),
        }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) && self.0.kill().is_ok() {
            let _ = self.0.wait();
        }
    }
}

pub(crate) enum Record {
    Ready(String),
    Activated,
    Rename(String, String),
    Closed,
}

pub(crate) fn opened(stdout: ChildStdout) -> io::Result<()> {
    let (sender, receiver) = sync_channel(1);
    thread::Builder::new()
        .name("layerfs-shell-view".into())
        .spawn(move || {
            let mut stream = BufReader::new(stdout);
            if matches!(line(&mut stream), Ok(Some(s)) if s == "opened") {
                let _ = sender.send(());
            }
        })?;
    receiver
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| uncertain())
}

fn line(stream: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut word = String::new();
    let size = stream.take(257).read_line(&mut word)?;
    if size == 0 {
        return Ok(None);
    }
    if word.pop() != Some('\n') || word.is_empty() || !word.bytes().all(|c| (32..=126).contains(&c))
    {
        return Err(uncertain());
    }
    Ok(Some(word))
}

fn record(stream: &mut impl BufRead) -> io::Result<Record> {
    let Some(first) = line(stream)? else {
        return Ok(Record::Closed);
    };
    if let Some(id) = first.strip_prefix("ready ") {
        if id.len() == 38
            && id.bytes().enumerate().all(|(i, b)| match i {
                0 => b == b'{',
                37 => b == b'}',
                9 | 14 | 19 | 24 => b == b'-',
                _ => b.is_ascii_digit() || matches!(b, b'A'..=b'F'),
            })
        {
            return Ok(Record::Ready(id.to_owned()));
        }
    }
    if first == "activated" {
        return Ok(Record::Activated);
    }
    if first != "rename" {
        return Err(uncertain());
    }
    let from = line(stream)?.ok_or_else(uncertain)?;
    let to = line(stream)?.ok_or_else(uncertain)?;
    Ok(Record::Rename(from, to))
}

pub(crate) fn reader(stdout: ChildStdout) -> io::Result<Receiver<Record>> {
    let (sender, rx) = sync_channel(1);
    thread::Builder::new()
        .name("layerfs-shell-owner".into())
        .spawn(move || {
            let mut stream = BufReader::new(stdout);
            while let Ok(item) = record(&mut stream) {
                let closed = matches!(item, Record::Closed);
                if sender.send(item).is_err() || closed {
                    break;
                }
            }
        })?;
    Ok(rx)
}
