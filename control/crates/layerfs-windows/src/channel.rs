//! One local request per connection. No reconnect or replay after loss.
use super::local::{component, project, read, Home, Result};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, TcpStream},
    sync::mpsc,
    time::Duration,
};
pub fn mount(
    home: &Home,
    id: &str,
    branch: &str,
    name: &str,
    path: &str,
    options: super::MountOptions,
) -> Result<String> {
    launch(home, id, branch, name, path, None, options)
}
pub(crate) fn launch(
    home: &Home,
    id: &str,
    branch: &str,
    name: &str,
    path: &str,
    resume: Option<&str>,
    options: super::MountOptions,
) -> Result<String> {
    options.validate(path)?;
    project(id)?;
    component(branch)?;
    if home.endpoint(name)?.try_exists()? != resume.is_some() {
        return Err("workspace name already in use".into());
    }
    let mut args = vec!["__winfsp-host", options.tag(), id, branch, name, path];
    let seconds;
    if let Some(interval) = options.auto_checkpoint {
        if resume.is_some() {
            return Err("automatic checkpoints require a fresh mount".into());
        }
        seconds = interval.to_string();
        args.extend(["--auto-checkpoint", &seconds]);
    } else if let Some(nonce) = resume {
        args.push(nonce)
    }
    launch_host(name, &args)
}

pub(crate) fn launch_host(name: &str, args: &[&str]) -> Result<String> {
    let (pid, output) = layerfs_win32::child::host(args)?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("windows-mount-ready".into())
        .spawn(move || {
            let _ = tx.send(BufReader::new(output).lines().next());
        })
        .map_err(|e| format!("mount outcome unknown, inspect host:{name}: {e}"))?;
    let response = rx
        .recv_timeout(Duration::from_secs(60))
        .map_err(|_| format!("mount outcome unknown, inspect host:{name} pid={}", pid))?
        .ok_or("mount process exited before readiness")??;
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
pub(crate) fn receive(mut stream: &TcpStream, key: &str) -> Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut proof = [0; 64];
    let mut received = 0;
    while received < proof.len() {
        stream.set_read_timeout(Some(
            deadline.saturating_duration_since(std::time::Instant::now()),
        ))?;
        let n = stream.read(&mut proof[received..])?;
        if n == 0 {
            return Err("truncated handshake".into());
        }
        received += n;
    }
    if proof != key.as_bytes()[..64] {
        return Err("invalid local request".into());
    }
    stream.write_all(&key.as_bytes()[64..])?;
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        stream.set_read_timeout(Some(
            deadline.saturating_duration_since(std::time::Instant::now()),
        ))?;
        let n = stream.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        if request.len() + n > 65536 {
            return Err("control message too long".into());
        }
        request.extend_from_slice(&buffer[..n]);
    }
    Ok(String::from_utf8(request)?)
}
pub(crate) fn reply(mut client: TcpStream, result: Result<String>) {
    // A lost reply cannot undo publication or trigger a second operation.
    let line = match result {
        Ok(s) => format!("OK {s}"),
        Err(e) => format!("ERR {e}"),
    };
    let _ = client.write_all(line.as_bytes());
}
