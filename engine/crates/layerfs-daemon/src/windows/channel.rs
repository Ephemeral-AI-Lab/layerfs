//! Server half of the one-request loopback channel.
use super::Result;
use std::{
    io::{Read, Write},
    net::TcpStream,
    time::Duration,
};
pub fn receive(mut stream: &TcpStream, key: &str) -> Result<String> {
    if key.len() != 128 || !key.is_ascii() {
        return Err("invalid local key".into());
    }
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
pub fn reply(mut client: TcpStream, result: Result<String>) {
    // A lost reply cannot undo publication or trigger a second operation.
    let line = match result {
        Ok(s) => format!("OK {s}"),
        Err(e) => format!("ERR {e}"),
    };
    let _ = client.write_all(line.as_bytes());
}
