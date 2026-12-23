//! A PostgreSQL server that takes each login and then says nothing more (a
//! paused pooler, a stopped server behind a live port): a way to the real one
//! that stops passing what it answers.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A way to the server of `config`: where it listens. Once `silent`, it still
/// passes each new login and then nothing the server says; what a session
/// already open is answered goes nowhere too. `login` is called after each
/// login.
pub fn silent_way(
    config: &postgres::Config,
    silent: &Arc<AtomicBool>,
    login: impl Fn() + Send + Sync + 'static,
) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let here = listener.local_addr().unwrap();
    let host = match &config.get_hosts()[0] {
        postgres::config::Host::Tcp(host) => host.clone(),
        other => panic!("a TCP server: {other:?}"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let (silent, login) = (Arc::clone(silent), Arc::new(login));
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let mut server = TcpStream::connect((host.as_str(), port)).unwrap();
            let (mut from, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(std::net::Shutdown::Both);
            });
            let (silent, login, mut client) = (Arc::clone(&silent), Arc::clone(&login), client);
            std::thread::spawn(move || {
                let mut bytes = [0; 65536];
                let mut said = false;
                while let Ok(read @ 1..) = server.read(&mut bytes) {
                    if said && silent.load(Ordering::SeqCst) {
                        continue;
                    }
                    if client.write_all(&bytes[..read]).is_err() {
                        return;
                    }
                    // `ReadyForQuery`, idle: the login is done
                    if !said && bytes[..read].ends_with(b"Z\0\0\0\x05I") {
                        said = true;
                        login();
                    }
                }
                let _ = client.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    here
}
