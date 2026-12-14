//! Live exec event relay ([`reporting`]) and post-exit output draining
//! ([`drain`]), shared by both the local host route (`Executor::Local`) and
//! the machine worker route (`in_worker`).
use super::send::Local;
use super::{Call, Host};
use crate::exec::live::LiveChannel;
use layerfs_home::disk;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// Runs `call` (a live-streaming exec, or a worker exec whose record its
/// caller keeps) with `runner` on a scoped thread of its own, passing each
/// event sent through `host.relay` to `events` on the calling thread as it
/// arrives. Thread-local guest home id, trace steps and call facts are
/// propagated across the thread boundary.
pub(super) fn reporting(
    mut host: Host,
    call: Call,
    runner: Local,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    let channel = Arc::new(LiveChannel::new());
    host.relay = Some(Arc::clone(&channel));
    // the runner serves the same request: keep the home id (`disk::guest`)
    // and step-trace state from this thread
    let home_id = layerfs_home::disk::guest::current_id();
    let stepped = layerfs_home::log::trace::stepping();
    let (outcome, steps, facts) = std::thread::scope(|scope| {
        let runner_channel = Arc::clone(&channel);
        let ran = std::thread::Builder::new()
            .name("layerfs-exec-report".into())
            .spawn_scoped(scope, move || {
                let _home = layerfs_home::disk::guest::sent(home_id.as_deref());
                if stepped {
                    layerfs_home::log::trace::steps_begin();
                }
                // its end is told even when the runner panics
                let _ended = Ended(runner_channel);
                let outcome = runner(host, call);
                let steps = if stepped {
                    layerfs_home::log::trace::steps_take()
                } else {
                    Vec::new()
                };
                let facts = layerfs_home::log::calls::take_call_facts();
                (outcome, steps, facts)
            })
            // the channel stayed local, so the runner never ran
            .map_err(|error| {
                refused(
                    "Unavailable",
                    format!("the exec could not start: its thread did not start ({error})"),
                )
            })?;
        // if `events` unwinds, abandon the channel so the runner stops
        // enqueuing chunks and finishes cleanly; still join the runner so any
        // registered spilled-output spool entry is released before resuming
        let consumed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _abandon = Abandon(&channel);
            while let Some(event) = channel.recv() {
                events(event);
            }
        }));
        let joined = ran.join().unwrap_or_else(|_| {
            (
                Err(refused("Failed", "the exec stopped before it answered")),
                Vec::new(),
                layerfs_home::log::calls::take_call_facts(),
            )
        });
        if let Err(payload) = consumed {
            if let Ok(out) = &joined.0 {
                if let Some(id) = out.get_text("output") {
                    let _ = crate::exec::output::release(id);
                }
            }
            std::panic::resume_unwind(payload);
        }
        Ok(joined)
    })?;
    for (name, took) in steps {
        layerfs_home::log::trace::step_of(name, took);
    }
    if let Some(id) = facts.workspace_id {
        layerfs_home::log::calls::note_workspace_id(&id);
    }
    outcome
}

/// Closes [`LiveChannel`] when the runner finishes or unwinds.
struct Ended(Arc<LiveChannel>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Abandons [`LiveChannel`] if the calling thread exits early (e.g. unwinds).
struct Abandon<'a>(&'a LiveChannel);

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// Releases a registered spilled-output spool entry if [`drain`] unwinds
/// (for instance when the caller's `emit` callback panics) before the normal
/// `output::release` call.
struct Release<'a>(Option<&'a str>);

impl<'a> Release<'a> {
    fn disarm(&mut self) -> Option<&'a str> {
        self.0.take()
    }
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            let _ = crate::exec::output::release(id);
        }
    }
}

/// Emits any exec output not yet sent live as `{ stream, bytes }` events,
/// then releases any open spool handles.
///
/// - Without live streaming: unchanged — only spilled streams (> 1 MiB) are
///   paged out from offset 0 (`streamed: true`), leaving inline streams for
///   `exec/call.rs`.
/// - With live streaming: bytes already delivered live (`stdoutLiveSent` /
///   `stderrLiveSent`) are never replayed. If a stream fell back to post-exit
///   delivery when the 512 KiB live queue filled up, only the unsent remainder
///   `[live_sent..total]` is emitted (from the spool file when spilled, or
///   from the inline bytes when `<= 1 MiB`), and `live_streamed: true` tells
///   `exec/call.rs` not to re-emit inline streams.
pub(super) fn drain(out: SdkValue, emit: &mut dyn FnMut(SdkValue)) -> Outcome {
    let id = out.get_text("output").map(str::to_owned);
    let live = out.get("stdoutLiveSent").is_some() || out.get("stderrLiveSent").is_some();
    if id.is_none() && !live {
        return Ok(out);
    }
    let mut release = Release(id.as_deref());
    let mut buffer: Option<Vec<u8>> = None;
    let sent = (|| {
        for (stream, size_key, sent_key) in [
            ("stdout", "stdoutBytes", "stdoutLiveSent"),
            ("stderr", "stderrBytes", "stderrLiveSent"),
        ] {
            let live_sent = out
                .get_int(sent_key)
                .and_then(|n| u64::try_from(n).ok())
                .unwrap_or(0);
            let total = out
                .get_int(size_key)
                .and_then(|n| u64::try_from(n).ok())
                .unwrap_or(0);
            if matches!(out.get(stream), Some(SdkValue::Null)) {
                if total == 0 || live_sent >= total {
                    continue;
                }
                let Some(id) = id.as_deref() else {
                    continue;
                };
                let page = buffer.get_or_insert_with(|| vec![0u8; crate::exec::output::INLINE]);
                let mut offset = live_sent;
                loop {
                    let (length, end) = crate::exec::output::page(id, stream, offset, page)?;
                    if length > 0 {
                        emit(SdkValue::map([
                            ("stream", SdkValue::text(stream)),
                            ("bytes", SdkValue::Bytes(page[..length].to_vec())),
                        ]));
                    }
                    offset += length as u64;
                    if end || length == 0 {
                        break;
                    }
                }
            } else if live {
                let raw = match out.get(stream) {
                    Some(SdkValue::Text(text)) => text.as_bytes(),
                    Some(SdkValue::Bytes(bytes)) => bytes.as_slice(),
                    _ => continue,
                };
                let start = usize::try_from(live_sent)
                    .unwrap_or(raw.len())
                    .min(raw.len());
                if start < raw.len() {
                    emit(SdkValue::map([
                        ("stream", SdkValue::text(stream)),
                        ("bytes", SdkValue::Bytes(raw[start..].to_vec())),
                    ]));
                }
            }
        }
        Ok::<(), SdkRefusal>(())
    })();
    if let Some(id) = release.disarm() {
        crate::exec::output::release(id)?;
    }
    sent?;
    let had_spool = id.is_some();
    let mut out = match out {
        SdkValue::Map(fields) => SdkValue::Map(
            fields
                .into_iter()
                .filter(|(n, _)| {
                    !matches!(n.as_str(), "output" | "stdoutLiveSent" | "stderrLiveSent")
                })
                .collect(),
        ),
        other => other,
    };
    if had_spool {
        out = disk::with_field(out, "streamed", SdkValue::Bool(true));
    }
    if live {
        out = disk::with_field(out, "live_streamed", SdkValue::Bool(true));
    }
    Ok(out)
}
