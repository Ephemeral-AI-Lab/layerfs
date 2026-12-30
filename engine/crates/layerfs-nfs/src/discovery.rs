//! Optional IPv4 loopback Portmapper v2 for a single unlisted NFS export.
//! The two sockets publish only the export's TCP port. The mapper cannot
//! register services, forward calls, access a Store or learn the export name.
pub(crate) mod lost;

use crate::{
    procedures::{mount, program as nfs},
    protocol::{
        rpc::{self, Accept, Records, Refused},
        xdr::Reader,
    },
};
use std::{
    io::{self, Read},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const PORTMAP: u32 = 100_000;
const TCP: u32 = 6;
// Even two maximum AUTH bodies and a mapping fit in one KiB.
const QUERY_BYTES: usize = 1024;
const PEERS: usize = 8;
const IDLE: Duration = Duration::from_millis(300);
const LIFETIME: Duration = Duration::from_secs(3);

/// One export owns both discovery sockets until detach or shutdown.
pub(crate) struct Mapper {
    address: SocketAddr,
    done: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl Mapper {
    pub(crate) fn start(data: SocketAddr, port: u16) -> io::Result<Self> {
        if !data.is_ipv4() || !data.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an IPv4 loopback export",
            ));
        }
        let tcp = TcpListener::bind((data.ip(), port))?;
        let address = tcp.local_addr()?;
        let udp = UdpSocket::bind(address)?;
        tcp.set_nonblocking(true)?;
        udp.set_nonblocking(true)?;
        let done = Arc::new(AtomicBool::new(false));
        let cancel = done.clone();
        let worker = thread::Builder::new()
            .name("layerfs-nfs-portmap".into())
            .spawn(move || serve(tcp, udp, data.port(), cancel))?;
        Ok(Self {
            address,
            done,
            worker: Some(worker),
        })
    }

    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        if self.done.load(Ordering::Acquire)
            || self.worker.as_ref().is_none_or(JoinHandle::is_finished)
        {
            return Err(io::Error::other("NFS discovery or export stopped"));
        }
        Ok(())
    }

    pub(crate) fn shutdown(&mut self) -> io::Result<()> {
        if let Some(worker) = self.worker.take() {
            self.done.store(true, Ordering::Release);
            worker.thread().unpark();
            worker
                .join()
                .map_err(|_| io::Error::other("NFS discovery thread panicked"))??;
        }
        Ok(())
    }
}
impl Drop for Mapper {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

// Winsock can report a departing UDP client's unreachable port on a
// later receive. These errors apply to one datagram or pending connection.
fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::Interrupted
    )
}

fn serve(tcp: TcpListener, udp: UdpSocket, port: u16, done: Arc<AtomicBool>) -> io::Result<()> {
    let mut clients: Vec<JoinHandle<()>> = Vec::new();
    let result = (|| {
        // Receive even oversized datagrams in full so a truncated prefix
        // can never be treated as a valid request.
        let mut buffer = [0u8; 65535];
        while !done.load(Ordering::Acquire) {
            let mut active = false;
            match udp.recv_from(&mut buffer) {
                Ok((n, peer)) => {
                    active = true;
                    if peer.ip().is_loopback() && n <= QUERY_BYTES {
                        if let Some(reply) = answer(&buffer[..n], port) {
                            // One reply attempt. A client can already be
                            // gone or the nonblocking send queue full.
                            if let Err(error) = udp.send_to(&reply, peer) {
                                if !transient(&error) {
                                    return Err(error);
                                }
                            }
                        }
                    }
                }
                Err(e) if transient(&e) => {}
                Err(e) => return Err(e),
            }
            while let Some(i) = clients.iter().position(JoinHandle::is_finished) {
                join(clients.swap_remove(i))?;
            }
            match tcp.accept() {
                Ok((stream, peer)) => {
                    active = true;
                    if peer.ip().is_loopback() && clients.len() < PEERS {
                        let cancel = done.clone();
                        clients.push(
                            thread::Builder::new()
                                .name("layerfs-nfs-query".into())
                                .spawn(move || {
                                    let _ = connection(stream, port, &cancel);
                                })?,
                        );
                    }
                }
                // WSAEMFILE and WSAENOBUFS describe a temporary
                // inability to accept, not a closed discovery socket.
                Err(e) if transient(&e) || matches!(e.raw_os_error(), Some(10024 | 10055)) => {}
                Err(e) => return Err(e),
            }
            if !active {
                thread::park_timeout(Duration::from_millis(4));
            }
        }
        Ok(())
    })();
    done.store(true, Ordering::Release);
    drop((tcp, udp));
    // A listener or peer failure must not detach the remaining workers.
    clients
        .into_iter()
        .fold(result, |status, client| status.and(join(client)))
}

fn join(client: JoinHandle<()>) -> io::Result<()> {
    client
        .join()
        .map_err(|_| io::Error::other("NFS discovery query panicked"))
}

struct Query<'a> {
    socket: &'a TcpStream,
    cancel: &'a AtomicBool,
    end: Instant,
}
impl Read for Query<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Acquire) || Instant::now() >= self.end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.socket.read(bytes)
    }
}

fn connection(stream: TcpStream, port: u16, done: &AtomicBool) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(IDLE))?;
    let mut records = Records::new();
    let end = Instant::now() + LIFETIME;
    let mut input = Query {
        socket: &stream,
        cancel: done,
        end,
    };
    while !done.load(Ordering::Acquire) && Instant::now() < end {
        let Some(record) = records.read_limited(&mut input, QUERY_BYTES)? else {
            break;
        };
        let Some(reply) = answer(&record, port) else {
            break;
        };
        rpc::write_record(&mut &stream, &reply)?;
    }
    Ok(())
}

fn mapping(args: &mut Reader<'_>, port: u16) -> Option<u32> {
    let program = args.u32().ok()?;
    let version = args.u32().ok()?;
    let protocol = args.u32().ok()?;
    let _requested = args.u32().ok()?;
    if args.remaining() != 0 {
        return None;
    }
    Some(
        if matches!(program, nfs::PROGRAM | mount::PROGRAM) && version == 3 && protocol == TCP {
            u32::from(port)
        } else {
            0
        },
    )
}

fn answer(record: &[u8], port: u16) -> Option<Vec<u8>> {
    let (call, mut args) = match rpc::parse_call(record) {
        Ok(parsed) => parsed,
        Err(Refused::Reply(reply)) => return Some(reply),
        Err(Refused::Undecodable) => return None,
    };
    let reject = |why| Some(rpc::accepted(call.xid, why).into_bytes());
    if call.program != PORTMAP {
        return reject(Accept::ProgramUnavailable);
    }
    if call.version != 2 {
        return reject(Accept::ProgramMismatch { low: 2, high: 2 });
    }
    let mut out = rpc::accepted(call.xid, Accept::Success);
    match call.procedure {
        0 | 4 if args.remaining() != 0 => return reject(Accept::GarbageArguments),
        0 => {}
        3 => {
            let Some(value) = mapping(&mut args, port) else {
                return reject(Accept::GarbageArguments);
            };
            out.u32(value);
        }
        4 => {
            for program in [mount::PROGRAM, nfs::PROGRAM] {
                out.bool(true)
                    .u32(program)
                    .u32(3)
                    .u32(TCP)
                    .u32(u32::from(port));
            }
            out.bool(false);
        }
        _ => return reject(Accept::ProcedureUnavailable),
    }
    Some(out.into_bytes())
}
