//! One local request per connection. No reconnect or replay after loss.
use super::local::{project, read, Home, Result};
use layerfs_daemon::windows::Origin;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, TcpStream},
    sync::mpsc,
    time::Duration,
};
/// Probe the exact binary used for mounts. No Store is opened.
pub fn doctor() -> Result<String> {
    let child = layerfs_win32::child::daemon(&[layerfs_daemon::windows::PROBE])?;
    ready("probe", child, Some(Vec::new()))
}

pub fn mount(
    home: &Home,
    id: &str,
    branch: &str,
    name: &str,
    path: &str,
    options: super::MountOptions,
) -> Result<String> {
    launch(home, id, branch, name, path, Origin::Fresh, options)
}
pub(crate) fn launch(
    home: &Home,
    id: &str,
    branch: &str,
    name: &str,
    path: &str,
    origin: Origin<'_>,
    options: super::MountOptions,
) -> Result<String> {
    let mount = layerfs_daemon::windows::Mount {
        id,
        branch,
        name,
        path,
        options,
        origin,
    };
    let dir = home.directory().to_str().ok_or("non-Unicode native home")?;
    let args = mount.arguments(dir)?;
    let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    let (store, _) = project(id)?;
    if home.endpoint(name)?.try_exists()? != origin.replaces() {
        return Err("workspace name already in use or recovery registration missing".into());
    }
    let setup = super::store::setup(home, store)?.encode()?;
    ready(name, layerfs_win32::child::daemon(&refs)?, Some(setup))
}

pub(crate) fn launch_host(name: &str, args: &[&str]) -> Result<String> {
    ready(name, layerfs_win32::child::host(args)?, None)
}

fn exchange(child: layerfs_win32::child::Child, setup: Option<Vec<u8>>) -> std::io::Result<String> {
    // Close the writer before waiting. EOF terminates the single
    // setup. A stalled write shares the readiness deadline.
    let mut reader = BufReader::new(child.ready);
    match (child.setup, setup) {
        (Some(mut writer), Some(bytes)) => {
            let mut hello = String::new();
            (&mut reader).take(1024).read_line(&mut hello)?;
            if hello.starts_with("ERR ") {
                return Ok(hello.trim_end().into());
            }
            if hello != format!("{}\n", layerfs_daemon::windows::greeting()) {
                return Ok(
                    "ERR incompatible layerfs-daemon.exe, install a matching CLI and daemon".into(),
                );
            }
            writer.write_all(&bytes)?;
        }
        (None, None) => (),
        _ => return Err(std::io::Error::other("invalid daemon pipe configuration")),
    }
    reader
        .lines()
        .next()
        .ok_or_else(|| std::io::Error::other("mount process exited before readiness"))?
}

fn ready(name: &str, child: layerfs_win32::child::Child, setup: Option<Vec<u8>>) -> Result<String> {
    let pid = child.pid;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("windows-mount-ready".into())
        .spawn(move || {
            let _ = tx.send(exchange(child, setup));
        })
        .map_err(|e| format!("mount outcome unknown, inspect host:{name}: {e}"))?;
    let response = rx
        .recv_timeout(Duration::from_secs(60))
        .map_err(|_| format!("mount outcome unknown, inspect host:{name} pid={}", pid))?
        .map_err(|e| format!("mount outcome unknown, inspect host:{name} pid={pid}: {e}"))?;
    decode(response)
}
fn decode(reply: String) -> Result<String> {
    if let Some(result) = reply.strip_prefix("OK ") {
        Ok(result.to_owned())
    } else {
        Err(reply.into())
    }
}
pub fn request(
    home: &Home,
    workspace: &str,
    verb: &str,
    caller: &str,
    message: &str,
) -> Result<String> {
    let name = workspace
        .strip_prefix("host:")
        .ok_or("expected host:<name>")?;
    let record = String::from_utf8(read(&home.endpoint(name)?)?)?;
    let mut fields = record.split('\n');
    let port = fields.next().ok_or("invalid workspace record")?;
    let key = fields.next().ok_or("invalid workspace record")?;
    if [verb, caller, message]
        .iter()
        .any(|s| s.contains(['\r', '\n']))
    {
        return Err("expected single-line fields".into());
    }
    if key.len() != 128 || !key.is_ascii() {
        return Err("invalid workspace key".into());
    }
    let packet = format!("{verb}\n{caller}\n{message}");
    if packet.len() > 65536 {
        return Err("control message too long".into());
    }
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse::<u16>()?))?;
    // The second half authenticates the owner before caller data is sent.
    // A stale port reused by another process cannot fabricate a success.
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(&key.as_bytes()[..64])?;
    let mut proof = [0; 64];
    stream.read_exact(&mut proof)?;
    if proof != key.as_bytes()[64..] {
        return Err("workspace owner mismatch".into());
    }
    stream.set_read_timeout(None)?;
    let response = (|| -> std::io::Result<String> {
        stream.write_all(packet.as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        if reply.is_empty() {
            return Err(std::io::Error::other("missing owner reply"));
        }
        Ok(reply)
    })()
    .map_err(|e| format!("outcome unknown: {e}"))?;
    decode(response)
}
pub(crate) use layerfs_daemon::windows::channel::{receive, reply};
