//! The system trust roots are read when a server accepts TLS and not before:
//! a connection to a server without TLS, at the driver's default `prefer`,
//! reads none (it read them all first, 60 to 120 ms and 500 million
//! instructions of every daemon's start). Linux, where OpenSSL reads the
//! file `SSL_CERT_FILE` names: here a FIFO, which takes a writer only while
//! somebody opened it for reading.
use crate::support::Temp;
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::OpenOptionsExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const PORT: &str = "LAYERFS_TLS_ROOTS_PORT";

/// The dialling half, in a process of its own: a connector is built once per
/// process.
#[test]
fn dials_once() {
    let Ok(port) = std::env::var(PORT) else {
        return;
    };
    let url = format!("postgres://layerfs@127.0.0.1:{port}/layerfs");
    PostgresHandles::binding(&PostgresSelection::new(url, "layerfs")).unwrap_err();
}

/// Whether one dial of a server that answers the TLS request with `answer`
/// and then closes read the trust roots.
fn reads_roots(answer: u8) -> bool {
    let temp = Temp::new("tls-roots");
    let roots = temp.join("roots.pem");
    nix::unistd::mkfifo(&roots, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut request = [0; 8];
        client.read_exact(&mut request).unwrap();
        assert_eq!(request[4..], 80_877_103_u32.to_be_bytes(), "an SSLRequest");
        client.write_all(&[answer]).unwrap();
    });
    let mut dialler = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tls_roots::dials_once"])
        .env(PORT, port.to_string())
        .env("SSL_CERT_FILE", &roots)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut read = false;
    let ended = loop {
        // refused while nobody has the FIFO open for reading; opened and
        // closed again, it reads as an empty file
        read |= OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&roots)
            .is_ok();
        match dialler.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            None => {
                dialler.kill().unwrap();
                dialler.wait().unwrap();
                panic!("the dial did not end");
            }
        }
    };
    assert!(ended.success(), "{ended}");
    server.join().unwrap();
    read
}

#[test]
fn a_server_without_tls_reads_no_trust_roots() {
    assert!(!reads_roots(b'N'));
}

#[test]
fn a_server_that_accepts_tls_reads_them() {
    assert!(reads_roots(b'S'));
}
