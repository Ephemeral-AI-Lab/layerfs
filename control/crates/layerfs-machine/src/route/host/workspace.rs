//! The host worker's Workspace client on `ws.sock`: Unix peer check and
//! `HostHello` verification, then the guest worker's framing (up to 512 MiB,
//! raw attachments, streaming `{ event }` frames) with inline worker start and
//! no direct fallback.
use super::client::{Reached, Start, READY_WAIT};
use super::endpoint::{host_check_peer, unavailable, HostPaths};
use super::hello::HostHello;
use crate::route::guest::client::{envelope, receive_frames, Unreached};
use crate::route::guest::frame::{encode, read_frame_within, receive, MAX_FRAME, MAX_HELLO};
use layerfs_home::disk;
use layerfs_home::log::trace;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::Instant;

struct Deadline<'a> {
    stream: &'a UnixStream,
    end: Instant,
}

impl std::io::Read for Deadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        layerfs_home::socket::read_before(self.stream, buffer, Some(self.end))
    }
}

impl HostPaths {
    /// Runs one host Workspace operation (`sandbox.host`) on the host worker's
    /// dedicated `ws.sock` endpoint, starting the worker inline if needed.
    /// There is no direct fallback. Errors before the request is written are
    /// [`Unreached`]; errors after writing are `Unknown` (never resent).
    pub fn call_workspace(
        &self,
        op: &str,
        args: SdkValue,
        events: &mut dyn FnMut(SdkValue),
    ) -> Result<Outcome, Unreached> {
        let secret = args.get("postgresql").is_some()
            || matches!(
                args.get("others"),
                Some(SdkValue::List(items))
                    if items.iter().any(|item| item.get("postgresql").is_some())
            );
        let value = layerfs_home::secret::wipe::Guard::new(envelope(op, args), secret);
        self.check_paths().map_err(Unreached)?;
        let build = self.build_for_call().map_err(Unreached)?;
        let began = Instant::now();
        let ready = crate::test_wait("LAYERFS_TEST_HOST_READY_MS", READY_WAIT);
        let end = began + ready;
        trace::step("route");
        let (stream, startup, started) = match self
            .acquire(&self.workspace, Start::Wait, end)
            .map_err(Unreached)?
        {
            Reached::Stream(stream, startup, started) => (stream, startup, started),
            Reached::Absent | Reached::Direct(_) => {
                return Err(Unreached(unavailable(
                    "workspace",
                    "host worker Workspace endpoint unavailable",
                )));
            }
        };
        trace::step("connect");
        let startup = startup.filter(|_| started);
        let generation = (|| -> Result<String, SdkRefusal> {
            host_check_peer(&stream)?;
            let mut hello_stream = Deadline {
                stream: &stream,
                end,
            };
            let hello = read_frame_within(&mut hello_stream, MAX_HELLO)?
                .ok_or_else(|| unavailable("hello", "endpoint closed before readiness"))?;
            HostHello::generation_of(&hello, self, &build)
        })()
        .map_err(|refusal| {
            trace::connection(&self.workspace.to_string_lossy(), op, false, began);
            Unreached(refusal)
        })?;
        drop(startup);
        trace::step("ready");
        let request = disk::with_field(value.take(), "generation", SdkValue::Text(generation));
        let request = layerfs_home::secret::wipe::Guard::new(request, secret);
        let (prefix, payload) = match encode(request.get(), true) {
            Ok(parts) => parts,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let mut stream = stream;
        let sent = stream
            .write_all(&prefix)
            .and_then(|()| stream.write_all(payload))
            .and_then(|()| stream.flush());
        if secret {
            layerfs_home::secret::wipe::bytes(prefix);
        }
        drop(request);
        if let Err(error) = sent {
            trace::connection(&self.workspace.to_string_lossy(), op, false, began);
            return Ok(Err(layerfs_home::reply::outcome::refused(
                "Unknown",
                format!(
                    "sending {op} to the host worker failed part way ({error}); it was not resent"
                ),
            )));
        }
        trace::step("request");
        let mut sink = |event| {
            events(event);
            Ok(())
        };
        let read_stream = &stream;
        let outcome = receive_frames(
            op,
            || {
                let mut reader = read_stream;
                receive(&mut reader, MAX_FRAME)
            },
            &mut sink,
            || {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            },
        )
        .map_err(|failure| failure.refusal);
        trace::connection(
            &self.workspace.to_string_lossy(),
            op,
            outcome.is_ok(),
            began,
        );
        Ok(outcome)
    }
}
