//! An exec's events on their way to its caller, on the side that runs it
//! (moved out of `send`): [`reporting`] runs the exec on a thread of its
//! own and relays what it sends while it runs (its start, and a live
//! exec's output, #1193), and [`drain`] sends a spilled stream once the
//! exec answered, before its reply, when the exec did not send it live.
use super::send::Local;
use crate::exec::live;
use crate::route::machine::{Call, Host};
use layerfs_home::disk;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::mpsc::{Receiver, SyncSender};

/// Runs `call` (an exec whose record its caller keeps, or a live one) with
/// `runner` on a thread of its own, passing each event its exec sends
/// through `started` (bounded at `live::DEPTH`) to `events` as it comes,
/// until it returns. The wait for events ends when the runner does:
/// nothing here times it.
pub(super) fn reporting(
    mut host: Host,
    call: Call,
    runner: Local,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    let (sender, received) = std::sync::mpsc::sync_channel(live::DEPTH);
    host.started = Some(sender.clone());
    // the runner serves the same request: it keeps the home id the request
    // carried (`disk::guest`), which is this thread's
    let home_id = layerfs_home::disk::guest::current_id();
    std::thread::scope(|scope| {
        let ran = std::thread::Builder::new()
            .name("layerfs-exec-report".into())
            .spawn_scoped(scope, move || {
                let _home = layerfs_home::disk::guest::sent(home_id.as_deref());
                // its end is told even when the runner panics
                let _ended = Ended(sender);
                runner(host, call)
            })
            // both senders went with the closure, so nothing is received
            // and the runner never ran
            .map_err(|error| {
                refused(
                    "Unavailable",
                    format!("the exec could not start: its thread did not start ({error})"),
                )
            })?;
        // the relay owns the receiving end: if `events` panics, it is
        // dropped as that unwinds, so a runner waiting on the bounded
        // channel is told the caller is gone instead of waiting forever
        relayed(received, events);
        ran.join()
            .unwrap_or_else(|_| Err(refused("Failed", "the exec stopped before it answered")))
    })
}

/// The stream and bytes of an output event, `{ stream, bytes }`.
fn piece(event: &SdkValue) -> Option<(&str, &[u8])> {
    match (event.get_text("stream"), event.get("bytes")) {
        (Some(stream), Some(SdkValue::Bytes(bytes))) => Some((stream, bytes)),
        _ => None,
    }
}

/// Passes each event `received` brings to `events`, in order, until the
/// runner's end (or every sender is gone); `received` is dropped when it
/// returns or unwinds, which ends every send still waiting on it. Output of one stream already
/// waiting behind a piece goes on with it as one event of at most 1 MiB,
/// so a command that writes fast sends fewer, larger events.
fn relayed(received: Receiver<SdkValue>, events: &mut dyn FnMut(SdkValue)) {
    let mut next = received.recv().ok();
    while let Some(event) = next.take() {
        if event == SdkValue::Null {
            break;
        }
        let Some((stream, bytes)) = piece(&event) else {
            events(event);
            next = received.recv().ok();
            continue;
        };
        let (stream, mut bytes) = (stream.to_owned(), bytes.to_vec());
        while let Ok(more) = received.try_recv() {
            match piece(&more) {
                Some((same, added))
                    if same == stream
                        && bytes.len() + added.len() <= crate::exec::output::INLINE =>
                {
                    bytes.extend_from_slice(added)
                }
                _ => {
                    next = Some(more);
                    break;
                }
            }
        }
        events(live::event(&stream, &bytes));
        if next.is_none() {
            next = received.recv().ok();
        }
    }
}

/// Tells [`reporting`] that its runner ended, when dropped.
struct Ended(SyncSender<SdkValue>);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.send(SdkValue::Null);
    }
}

/// An exec result whose output the host spooled (a stream over 1 MiB):
/// each spooled stream goes to the caller as output events (`{ stream,
/// bytes }`), one page at a time and in order, then the spool is closed.
/// A live exec (`live: true` in its result) already sent all of its output
/// while it ran and after (`crate::exec::live`): its spool is only closed.
/// The reply keeps the stream null with its byte count and says
/// `streamed`; the CLI's `--stream` and the front ends' sinks receive it.
/// Any other result passes through.
pub(super) fn drain(out: SdkValue, emit: &mut dyn FnMut(SdkValue)) -> Outcome {
    let Some(id) = out.get_text("output").map(str::to_owned) else {
        return Ok(out);
    };
    let sent = match out.get_bool("live") {
        true => Ok(()),
        false => pages(&out, &id, emit),
    };
    crate::exec::output::release(&id)?;
    sent?;
    let out = match out {
        SdkValue::Map(fields) => {
            SdkValue::Map(fields.into_iter().filter(|(n, _)| n != "output").collect())
        }
        other => other,
    };
    Ok(disk::with_field(out, "streamed", SdkValue::Bool(true)))
}

/// Sends each spooled stream of result `out` (spilled output `id`) to
/// `emit`, one page of at most 1 MiB at a time, stdout then stderr.
fn pages(out: &SdkValue, id: &str, emit: &mut dyn FnMut(SdkValue)) -> Result<(), SdkRefusal> {
    let mut buffer = vec![0u8; crate::exec::output::INLINE];
    for (stream, size) in [("stdout", "stdoutBytes"), ("stderr", "stderrBytes")] {
        if !matches!(out.get(stream), Some(SdkValue::Null)) || out.get_int(size) == Some(0) {
            continue;
        }
        let mut offset = 0u64;
        loop {
            let (length, end) = crate::exec::output::page(id, stream, offset, &mut buffer)?;
            if length > 0 {
                emit(live::event(stream, &buffer[..length]));
            }
            offset += length as u64;
            if end || length == 0 {
                break;
            }
        }
    }
    Ok(())
}
