//! One call on its own OS thread, settling a JavaScript Promise via
//! `JsDeferred` so long calls never share or starve libuv's thread pool
//! (layerfs-project#210).
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction, JsObject, Status};
use napi_derive::napi;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Cancellation shared by one JavaScript call and its native thread.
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

    pub(crate) fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0)
    }
}

const NAME_BOUND: usize = 300;

fn one_line(text: &str) -> String {
    (text.chars().take(NAME_BOUND))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn resolver(reply: String) -> impl FnOnce(Env) -> napi::Result<String> {
    move |_| Ok(reply)
}

fn frame(queued: u64, answer: &str) -> String {
    format!("{{\"events\":{queued},\"answer\":{answer}}}")
}

#[allow(clippy::too_many_arguments)]
fn execute(
    families: layerfs_api::Families,
    name: &str,
    args: &str,
    root: Option<&Path>,
    scope: Option<&str>,
    events: Option<ThreadsafeFunction<String, ErrorStrategy::Fatal>>,
    cancel: Option<Arc<AtomicBool>>,
    queued: &mut u64,
) -> String {
    let mut send = |event: String| {
        if let Some(events) = &events {
            if events.call(event, ThreadsafeFunctionCallMode::Blocking) == Status::Ok {
                *queued += 1;
            }
        }
    };
    let answer = layerfs_api::dispatch::call_json_controlled(
        families,
        root,
        scope,
        name,
        args,
        &mut send,
        (layerfs_api::Client::Node, cancel),
    );
    // the event function is released with the call; events already queued
    // are still delivered
    drop(events);
    frame(*queued, &answer)
}

/// Runs the call `name` of `families` once on its own OS thread, settling
/// the returned Promise to JSON text `{ events, answer }`.
#[allow(clippy::too_many_arguments)]
pub fn call(
    env: Env,
    families: layerfs_api::Families,
    name: String,
    args: String,
    root: Option<String>,
    scope: Option<String>,
    on_event: Option<JsFunction>,
    cancellation: Option<&Cancellation>,
) -> napi::Result<JsObject> {
    let events = match on_event {
        Some(function) => Some(
            function.create_threadsafe_function(0, |context: ThreadSafeCallContext<String>| {
                Ok(vec![context.value])
            })?,
        ),
        None => None,
    };
    let (deferred, promise) = env.create_deferred::<String, _>()?;
    let on_spawn_err = deferred.clone();
    let root = root.map(PathBuf::from);
    let cancel = cancellation.map(Cancellation::flag);
    let spawn_name = name.clone();
    let spawned = std::thread::Builder::new()
        .name("layerfs-call".to_owned())
        .spawn(move || {
            let mut queued = 0u64;
            let reply = catch_unwind(AssertUnwindSafe(|| {
                execute(
                    families,
                    &name,
                    &args,
                    root.as_deref(),
                    scope.as_deref(),
                    events,
                    cancel,
                    &mut queued,
                )
            }))
            .unwrap_or_else(|_| {
                let call = one_line(&name);
                let answer = layerfs_api::refusal::answer_json(
                    "Unknown",
                    format!("{call} panicked; it may have run, and was not retried"),
                );
                frame(queued, &answer)
            });
            deferred.resolve(resolver(reply));
        });
    if let Err(error) = spawned {
        let call = one_line(&spawn_name);
        let answer = layerfs_api::refusal::answer_json(
            "Unavailable",
            format!("{call}: could not start a thread ({error}); nothing was attempted"),
        );
        on_spawn_err.resolve(resolver(frame(0, &answer)));
    }
    Ok(promise)
}
