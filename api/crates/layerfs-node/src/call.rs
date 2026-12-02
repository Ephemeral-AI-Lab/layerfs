//! The binding's functions and the thread that runs one call.
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction, JsObject, Status};
use napi_derive::napi;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::Builder;

/// The call table as JSON text.
#[napi]
pub fn table() -> String {
    layerfs_api::table_json()
}

/// Cancellation shared by one JavaScript call and its native task.
#[napi]
#[derive(Default)]
pub struct Cancellation(Arc<AtomicBool>);

#[napi]
impl Cancellation {
    #[napi(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    #[napi]
    pub fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs the call `name` once with JSON `args`, in the home found in the
/// LayerFS root `root` (else the library's default) and under `scope` (JSON `{ project, folder, branch? }`),
/// each event sent to `on_event` as JSON text. The call runs on a thread
/// of its own, so long calls leave Node's worker pool to its other work;
/// `cancellation` is the flag the thread reads. Resolves to JSON text
/// `{ events, answer }`: `events` counts the events
/// queued to `on_event`, which arrive on their own handle and may come
/// after the resolve, so the package waits for that many before it
/// settles. `on_event` must not throw: the package catches every error of
/// its handlers. A panic in the call is the library's own refusal
/// (`Unknown`); a call with no thread for it is refused `Unavailable`
/// here, before anything ran.
#[napi]
pub fn call(
    env: Env,
    name: String,
    args: String,
    root: Option<String>,
    scope: Option<String>,
    on_event: Option<JsFunction>,
    cancellation: Option<&Cancellation>,
) -> napi::Result<JsObject> {
    let events: Option<ThreadsafeFunction<String, ErrorStrategy::Fatal>> = match on_event {
        Some(function) => Some(
            function.create_threadsafe_function(0, |context: ThreadSafeCallContext<String>| {
                Ok(vec![context.value])
            })?,
        ),
        None => None,
    };
    let cancel = cancellation.map(|cancel| Arc::clone(&cancel.0));
    let root = root.map(PathBuf::from);
    // shared with the thread, and kept for a thread that could not start
    let args = Arc::new(args);
    let thread_args = Arc::clone(&args);
    // the promise is settled from the call's thread through the resolving
    // function, held as a threadsafe one; a copy stays here for a thread
    // that could not start
    let promise_ctor: JsObject = env
        .get_global()?
        .get_named_property::<JsFunction>("Promise")?
        .into_unknown()
        .coerce_to_object()?;
    let resolvers: JsObject = promise_ctor
        .get_named_property::<JsFunction>("withResolvers")?
        .call_without_args(Some(&promise_ctor))?
        .try_into()?;
    let promise: JsObject = resolvers.get_named_property("promise")?;
    let resolve: JsFunction = resolvers.get_named_property("resolve")?;
    let settle: ThreadsafeFunction<String, ErrorStrategy::Fatal> = resolve
        .create_threadsafe_function(0, |context: ThreadSafeCallContext<String>| {
            Ok(vec![context.value])
        })?;
    let thread_settle = settle.clone();
    let spawned = Builder::new()
        .name("layerfs-call".to_owned())
        .spawn(move || {
            let mut queued = 0u64;
            let mut send = |event: String| {
                if let Some(events) = &events {
                    if events.call(event, ThreadsafeFunctionCallMode::Blocking) == Status::Ok {
                        queued += 1;
                    }
                }
            };
            let answer = layerfs_api::call_json_cancellable(
                root.as_deref(),
                scope.as_deref(),
                &name,
                &thread_args,
                &mut send,
                layerfs_api::Client::Node,
                cancel,
            );
            // the event function is released with the call; events already
            // queued are still delivered
            drop(events);
            thread_settle.call(reply(queued, &answer), ThreadsafeFunctionCallMode::Blocking);
        });
    if let Err(error) = spawned {
        let detail = layerfs_api::json::parse(args.as_str())
            .is_ok_and(|args| layerfs_api::asks_detail(&args));
        let answer = layerfs_api::dispatch::not_run(
            "Unavailable",
            &format!("no thread for the call ({error})"),
            detail,
        );
        settle.call(reply(0, &answer), ThreadsafeFunctionCallMode::Blocking);
    }
    Ok(promise)
}

/// The package's reply: how many events the call queued, and its answer.
fn reply(queued: u64, answer: &str) -> String {
    format!("{{\"events\":{queued},\"answer\":{answer}}}")
}

/// Closes every Store this process holds open with no call running, which
/// releases its leases (outside the call table), and ends its idle Sandbox
/// daemon sessions inside a short bound (layerfs-project#181): what a
/// process calls before it exits. A later call opens its Store and its
/// daemon connection again. Answers how many Stores it closed.
#[napi]
pub fn close() -> u32 {
    u32::try_from(layerfs_api::close()).unwrap_or(u32::MAX)
}
