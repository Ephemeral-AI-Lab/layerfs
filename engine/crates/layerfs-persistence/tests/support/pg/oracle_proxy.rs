//! Independent wire-byte oracle for malformed-payload extraction. It listens
//! on 127.0.0.1 and forwards to the fixture server, wherever that runs.
use std::{
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
pub struct Proxy {
    pub port: u16,
    pub received: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Proxy {
    /// Listens on 127.0.0.1 and forwards every connection to `upstream`.
    pub fn new(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let own_port = listener.local_addr().unwrap().port();
        let done = Arc::new(AtomicBool::new(false));
        let received = Arc::new(AtomicUsize::new(0));
        let ended = done.clone();
        let bytes = received.clone();
        let thread = std::thread::spawn(move || {
            std::thread::scope(|scope| {
                let first_deadline = Instant::now() + Duration::from_secs(5);
                let mut accepted = false;
                while !ended.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            accepted = true;
                            let ended = ended.clone();
                            let received = bytes.clone();
                            scope.spawn(move || forward(client, upstream, ended, received));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if !accepted && Instant::now() >= first_deadline {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => panic!("owned proxy accept: {e}"),
                    }
                }
            });
        });
        Self {
            port: own_port,
            received,
            done,
            thread: Some(thread),
        }
    }
    pub fn bytes(&self) -> usize {
        self.received.load(Ordering::Relaxed)
    }
}
fn forward(
    client: TcpStream,
    upstream: SocketAddr,
    ended: Arc<AtomicBool>,
    bytes: Arc<AtomicUsize>,
) {
    client.set_nonblocking(false).unwrap();
    let server = TcpStream::connect_timeout(&upstream, Duration::from_secs(2)).unwrap();
    for socket in [&client, &server] {
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
    }
    let source = client.try_clone().unwrap();
    let target = server.try_clone().unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| copy(source, target, &ended, &done, None));
        copy(server, client, &ended, &done, Some(&bytes));
    });
}

fn copy(
    mut source: TcpStream,
    mut target: TcpStream,
    ended: &AtomicBool,
    done: &AtomicBool,
    count: Option<&AtomicUsize>,
) {
    let mut buf = [0; 16384];
    while !ended.load(Ordering::Relaxed) && !done.load(Ordering::Relaxed) {
        match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(count) = count {
                    count.fetch_add(n, Ordering::Relaxed);
                }
                if target.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    done.store(true, Ordering::Relaxed);
    let _ = source.shutdown(Shutdown::Both);
    let _ = target.shutdown(Shutdown::Both);
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
