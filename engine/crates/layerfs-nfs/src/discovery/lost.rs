//! The late UMNT and UMNTALL at the former TCP address of a lost UNC
//! export. No mapper, Workspace, NFS operations or new grants.
use super::{Query, IDLE, LIFETIME, QUERY_BYTES};
use crate::{
    procedures::mount,
    protocol::rpc::{self, Accept, Records},
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    path::Path,
    process::Child,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// An optional, bounded cleanup observation for the trusted Windows controller.
/// Receiving the matching UMNT is neither a flush nor proof of client identity.
/// Always retain the lost overlay and discard its control authority.
#[must_use = "wait for the late unmounts or drop to cancel and join"]
pub struct LostUnc {
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl LostUnc {
    /// Supply the original process handle and **that child's** private UNC
    /// offer after an abnormal exit. The controller owns this association.
    /// A broken channel or a PID alone does not authorize recovery. Never
    /// recover from a user-supplied network path or logged endpoint.
    pub fn after_exit(child: &mut Child, root: &Path, port: u16) -> io::Result<Self> {
        let (addr, path) = endpoint(root, port)?;
        match child.try_wait()? {
            Some(code) if !code.success() => {}
            _ => return Err(io::Error::other("no abnormal daemon exit")),
        }
        let listener = TcpListener::bind(addr)?;
        Self::start(listener, path)
    }

    /// Observe a socket already owned by the standalone Windows controller.
    /// The caller verifies the one-shot settlement grant and reserves the
    /// original socket. This entry point cannot bind any address.
    #[doc(hidden)]
    pub fn on_retired_socket(listener: TcpListener, root: &Path) -> io::Result<Self> {
        let addr = listener.local_addr()?;
        let (expected, path) = endpoint(root, addr.port())?;
        if addr != std::net::SocketAddr::V4(expected) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Self::start(listener, path)
    }

    fn start(listener: TcpListener, path: String) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let until = Instant::now() + Duration::from_secs(23);
        let worker = thread::Builder::new()
            .name("layerfs-lost-unc".into())
            .spawn(move || serve(listener, &path, &stop, until))?;
        Ok(Self {
            cancel,
            worker: Some(worker),
        })
    }

    /// Join within the original observation window. Report success only
    /// after replying to the exact UMNT and then to UMNTALL from that peer.
    /// A missing second call is inconclusive. Drain the next export separately.
    pub fn wait(mut self) -> io::Result<()> {
        self.worker
            .take()
            .expect("owned worker")
            .join()
            .map_err(|_| io::Error::other("lost UNC observer panicked"))?
    }
}

impl Drop for LostUnc {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.cancel.store(true, Ordering::Release);
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn endpoint(root: &Path, port: u16) -> io::Result<(SocketAddrV4, String)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid lost UNC offer");
    let (addr, name) = root
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\"))
        .and_then(|s| s.split_once('\\'))
        .ok_or_else(invalid)?;
    // The redirector unmounts the fixed parent. Validate the private
    // child on the original controller receipt before selecting it.
    let child = name.strip_prefix(r"layerfs\");
    let name = child.unwrap_or(name);
    let host: Ipv4Addr = addr.parse().map_err(|_| invalid())?;
    if !matches!(host.octets(), [127, 0, 1..=254, 1..=254])
        || port < 1024
        || name.len() != 32
        || !name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid());
    }
    let path = if child.is_some() {
        crate::procedures::unc::SHARE.to_owned()
    } else {
        format!("/{name}")
    };
    Ok((SocketAddrV4::new(host, port), path))
}

fn serve(listener: TcpListener, path: &str, stop: &AtomicBool, until: Instant) -> io::Result<()> {
    let mut unmounted = None;
    while !stop.load(Ordering::Acquire) && Instant::now() < until {
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => {
                if observe(stream, peer.ip(), path, &mut unmounted, stop, until)? {
                    return Ok(());
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::park_timeout(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "incomplete lost UNC unmount sequence",
    ))
}

// Windows can use a separate connection for every procedure. The second
// request has no name and must never qualify the first. This endpoint
// has no mounts to revoke, including in another process.
fn observe(
    stream: TcpStream,
    peer: IpAddr,
    path: &str,
    unmounted: &mut Option<IpAddr>,
    stop: &AtomicBool,
    until: Instant,
) -> io::Result<bool> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(IDLE))?;
    let mut records = Records::new();
    let end = (Instant::now() + LIFETIME).min(until);
    let mut input = Query {
        socket: &stream,
        cancel: stop,
        end,
    };
    while !stop.load(Ordering::Acquire) && Instant::now() < end {
        let Ok(Some(record)) = records.read_limited(&mut input, QUERY_BYTES) else {
            break;
        };
        let Ok((call, mut args)) = rpc::parse_call(&record) else {
            break;
        };
        let status = match (call.program, call.version, call.procedure) {
            (mount::PROGRAM, mount::VERSION, 3)
                if args.opaque(1024).is_ok_and(|p| p == path.as_bytes())
                    && args.remaining() == 0 =>
            {
                Accept::Success
            }
            (mount::PROGRAM, mount::VERSION, 3) => Accept::GarbageArguments,
            (mount::PROGRAM, mount::VERSION, 4) if args.remaining() != 0 => {
                Accept::GarbageArguments
            }
            (mount::PROGRAM, mount::VERSION, 4) if *unmounted == Some(peer) => Accept::Success,
            (mount::PROGRAM, mount::VERSION, _) => Accept::ProcedureUnavailable,
            _ => Accept::ProgramUnavailable,
        };
        if stop.load(Ordering::Acquire) || Instant::now() >= end {
            break;
        }
        let reply = rpc::accepted(call.xid, status);
        rpc::write_record(&mut &stream, reply.as_bytes())?;
        if status == Accept::Success {
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "late lost UNC reply",
                ));
            }
            if call.procedure == 4 {
                return Ok(true);
            }
            *unmounted = Some(peer);
        }
    }
    Ok(false)
}
