//! Host worker entrypoint serving both the Store endpoints (`worker.sock`,
//! `writes.sock`, `worker.ctl`) via `layerfs-store` and the Workspace endpoint
//! (`ws.sock`) here with guest framing, streaming `{ event }` frames, 512 MiB
//! limits, and one detached thread per connection (#381).
use layerfs_home::reply::outcome::{refused, unavailable};
use layerfs_machine::route::{
    accept::{Limited, Served},
    host_check_peer, read_frame_within, write_frame, HostHello,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::host_worker::{HostHandle, HostWorkspace};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Deadline<'a> {
    stream: &'a UnixStream,
    end: Instant,
}

impl io::Read for Deadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        layerfs_home::socket::read_before(self.stream, buffer, Some(self.end))
    }
}

/// Runs the host worker until idle exit or `drain`, serving Store calls on
/// `worker.sock`/`writes.sock`/`worker.ctl` and Workspace calls on `ws.sock`.
pub fn serve_host(home: &std::path::Path) -> Result<Served, SdkRefusal> {
    let (mut handle, workspace) = HostHandle::bind(home)?;
    let workspace = Arc::new(workspace);
    let acceptor = workspace.clone();
    let ws_thread = std::thread::Builder::new()
        .name("host-ws-accept".to_owned())
        .spawn(move || accept_workspace(&acceptor))
        .map_err(|error| unavailable(format!("could not start ws.sock acceptor: {error}")));
    let ws_thread = match ws_thread {
        Ok(thread) => thread,
        Err(refusal) => {
            layerfs_machine::route::record_worker_start_failure(home, &refusal.message);
            let _ = handle.finish(Ok(()));
            return Err(refusal);
        }
    };
    let served = handle.serve_store();
    let ws_result = ws_thread
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("host ws.sock acceptor panicked")));
    handle.finish(served.and(ws_result))
}

fn accept_workspace(workspace: &Arc<HostWorkspace>) -> io::Result<()> {
    let mut limited = Limited {
        every: Duration::from_secs(10),
        kinds: Vec::new(),
    };
    loop {
        let (stream, guard) = match workspace.wait_next() {
            Ok(Some(pair)) => pair,
            Ok(None) => return Ok(()),
            Err(error) => {
                workspace.log(&format!("ws.sock accept failed ({error}); stopping"));
                workspace.drain();
                return Err(error);
            }
        };
        let worker = workspace.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("host-ws-request".to_owned())
            .spawn(move || serve_connection(&worker, stream, guard))
        {
            if let Some(suppressed) = limited.due("thread") {
                let extra = if suppressed > 0 {
                    format!(" ({suppressed} suppressed)")
                } else {
                    String::new()
                };
                workspace.log(&format!(
                    "no thread for a host Workspace connection ({error}){extra}; closed unanswered"
                ));
            }
        }
    }
}

fn serve_connection(
    workspace: &HostWorkspace,
    mut stream: UnixStream,
    mut guard: layerfs_store::admin::host_worker::WorkspaceGuard,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if host_check_peer(&stream).is_err() {
            return;
        }
        let _ = stream.set_write_timeout(Some(super::connection::REQUEST_WAIT));
        let hello = HostHello::to_frame(&workspace.hello);
        if write_frame(&mut stream, &hello).is_err() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
        let mut reader = Deadline {
            stream: &stream,
            end: Instant::now() + super::connection::REQUEST_WAIT,
        };
        let request = match read_frame_within(&mut reader, layerfs_machine::route::MAX_FRAME) {
            Ok(Some(request)) => request,
            _ => return,
        };
        let secret = request.get("args").is_some_and(|args| {
            args.get("postgresql").is_some()
                || matches!(
                    args.get("others"),
                    Some(SdkValue::List(items))
                        if items.iter().any(|item| item.get("postgresql").is_some())
                )
        });
        if secret {
            layerfs_store::admin::host_worker::postgresql::harden();
        }
        let request = layerfs_home::secret::wipe::Guard::new(request, secret);
        if request.get().get_text("generation") != Some(workspace.hello.generation.as_str()) {
            let refusal = refused(
                "Unavailable",
                "host worker generation changed; nothing was sent",
            );
            let _ = write_frame(&mut stream, &refusal_frame(refusal));
            return;
        }
        let stepped = request.get().get("trace_step") == Some(&SdkValue::Bool(true));
        if stepped {
            layerfs_home::log::trace::steps_begin();
        }
        let (op, args) = op_and_args(request.take());
        let args = layerfs_home::secret::wipe::Guard::new(args, secret);
        let args = args.get();
        let mut write_failed = false;
        let outcome = if op == "sandbox.host" {
            let decoded = layerfs_sandbox::route::machine::decode(args);
            let mut emit = |event: SdkValue| {
                if write_failed {
                    return;
                }
                let frame = SdkValue::map([("event", event)]);
                if write_frame(&mut stream, &frame).is_err() {
                    write_failed = true;
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            };
            match decoded {
                Ok(sent) => layerfs_store::admin::open::cache::with_one_shot(false, || {
                    layerfs_sandbox::route::machine::host_worker::in_host_worker(
                        &workspace.home,
                        sent,
                        &mut emit,
                        layerfs_workspace::route::dispatch::call,
                    )
                }),
                Err(refusal) => Err(refusal),
            }
        } else {
            Err(refused(
                "Unsupported",
                format!("operation `{op}` is not served on the host Workspace endpoint"),
            ))
        };
        if write_failed {
            if stepped {
                let _ = layerfs_home::log::trace::steps_take();
            }
            return;
        }
        let mut frame = match outcome {
            Ok(value) => SdkValue::map([("value", value)]),
            Err(refusal) => refusal_frame(refusal),
        };
        if stepped {
            layerfs_home::log::trace::step("result");
            let steps =
                layerfs_home::log::trace::steps_value(layerfs_home::log::trace::steps_take());
            frame = layerfs_home::disk::with_field(frame, "steps", steps);
        }
        if write_frame(&mut stream, &frame).is_ok() {
            guard.mark_answered();
        } else {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }));
    if result.is_err() {
        let _ = layerfs_home::log::trace::steps_take();
        workspace.log("a host Workspace connection panicked; its answer was lost");
    }
}

fn op_and_args(request: SdkValue) -> (String, SdkValue) {
    let (mut op, mut args) = (String::new(), SdkValue::Null);
    if let SdkValue::Map(fields) = request {
        for (name, value) in fields {
            match (name.as_str(), value) {
                ("op", SdkValue::Text(text)) => op = text,
                ("args", value) => args = value,
                _ => {}
            }
        }
    }
    (op, args)
}

fn refusal_frame(refusal: SdkRefusal) -> SdkValue {
    SdkValue::map([(
        "refused",
        SdkValue::map([
            ("code", SdkValue::Text(refusal.code)),
            ("message", SdkValue::Text(refusal.message)),
            ("detail", refusal.detail),
        ]),
    )])
}
