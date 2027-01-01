//! The binding's functions, per-environment delivery and per-call threads.
use crate::control::Control;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction, Status};
use napi_derive::napi;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::Builder;

/// The call table as JSON text.
#[napi]
pub fn table() -> String {
    crate::table_json()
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

#[napi(object)]
pub struct Message {
    pub id: String,
    pub event: bool,
    pub text: String,
}

#[napi(object)]
pub struct CallRequest {
    pub id: String,
    pub name: String,
    pub args: String,
    pub root: Option<String>,
    pub scope: Option<String>,
    pub events: bool,
}

type Wake = ThreadsafeFunction<(), ErrorStrategy::Fatal>;
const DELIVERY_BATCH: usize = 64;

#[derive(Default)]
struct Delivery {
    wake: Option<Wake>,
    messages: VecDeque<Message>,
}

impl Delivery {
    fn send(&mut self, id: &str, event: bool, text: String) {
        let Some(wake) = &self.wake else { return };
        // Node owns only the wake. The payloads stay here and shutdown can
        // discard them even when Node cannot run the callback.
        if self.messages.is_empty()
            && wake.call((), ThreadsafeFunctionCallMode::NonBlocking) != Status::Ok
        {
            return;
        }
        self.messages.push_back(Message {
            id: id.into(),
            event,
            text,
        });
    }

    fn take_batch(&mut self) -> Vec<Message> {
        let count = self.messages.len().min(DELIVERY_BATCH);
        let batch = self.messages.drain(..count).collect();
        if !self.messages.is_empty() {
            if let Some(wake) = &self.wake {
                wake.call((), ThreadsafeFunctionCallMode::NonBlocking);
            }
        }
        batch
    }
}

/// One delivery queue per package environment. A wake delivers one batch
/// in order, so a call's events precede its answer.
#[napi]
pub struct Calls {
    delivery: Arc<Mutex<Delivery>>,
    control: Arc<Control>,
}

#[napi]
impl Calls {
    #[napi(constructor)]
    pub fn new(mut env: Env, on_batch: JsFunction) -> napi::Result<Self> {
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let from_callback = Arc::downgrade(&delivery);
        let mut wake: Wake =
            on_batch.create_threadsafe_function(0, move |_: ThreadSafeCallContext<()>| {
                let messages = from_callback
                    .upgrade()
                    .map(|delivery| {
                        delivery
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take_batch()
                    })
                    .unwrap_or_default();
                Ok(vec![messages])
            })?;
        wake.unref(&env)?;
        delivery.lock().unwrap_or_else(|e| e.into_inner()).wake = Some(wake);
        let control = Arc::new(Control::default());

        // Node runs cleanup hooks in reverse registration order. Take the
        // only native handle under the send lock before Node closes it.
        // Detached calls can finish after this without entering Node-API.
        env.add_env_cleanup_hook(
            (Arc::clone(&delivery), Arc::clone(&control)),
            |(delivery, control)| {
                control.close();
                let mut delivery = delivery.lock().unwrap_or_else(|e| e.into_inner());
                delivery.messages.clear();
                drop(delivery.wake.take());
            },
        )?;

        // Reserve a worker before accepting ordinary calls. Cancelling an
        // exec already in flight does not need a new OS thread.
        control.reserve().map_err(|error| {
            napi::Error::from_reason(format!(
                "could not reserve a LayerFS cancellation worker ({error})"
            ))
        })?;
        Ok(Self { delivery, control })
    }

    /// Keep the environment alive until its last outstanding call settles.
    #[napi]
    pub fn active(&self, env: Env, active: bool) -> napi::Result<()> {
        if let Some(wake) = &mut self.delivery.lock().unwrap_or_else(|e| e.into_inner()).wake {
            if active {
                wake.refer(&env)?;
            } else {
                wake.unref(&env)?;
            }
        }
        Ok(())
    }

    /// Runs the named call once. Workspace cancellation uses the reserved
    /// worker. Other calls start a thread, or refuse before dispatch.
    #[napi]
    pub fn start(
        &self,
        request: CallRequest,
        cancellation: Option<&Cancellation>,
    ) -> Option<String> {
        let CallRequest {
            id,
            name,
            args,
            root,
            scope,
            events,
        } = request;
        let cancel = cancellation.map(|cancel| Arc::clone(&cancel.0));
        let root = root.map(PathBuf::from);
        let args = Arc::new(args);
        let thread_args = Arc::clone(&args);
        let delivery = Arc::clone(&self.delivery);
        let is_cancel = name == "workspace.cancel";
        let run = move || {
            let mut send = |event| {
                if events {
                    delivery
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .send(&id, true, event);
                }
            };
            // The library answers a panic in a call itself; this guard keeps
            // the answer coming for anything else on this thread, as a call
            // that never answers never settles in Node.
            let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::call_json_cancellable(
                    root.as_deref(),
                    scope.as_deref(),
                    &name,
                    &thread_args,
                    &mut send,
                    layerfs_api::Client::Node,
                    cancel,
                )
            }))
            .unwrap_or_else(|_| layerfs_api::dispatch::unknown_panic_json(&name, &thread_args));
            delivery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(&id, false, answer);
        };
        let error = if is_cancel {
            (!self.control.submit(run))
                .then(|| "the LayerFS cancellation queue is closed".to_owned())
        } else {
            Builder::new()
                .name("layerfs-call".into())
                .spawn(run)
                .err()
                .map(|error| format!("no thread for the call ({error})"))
        };
        error.map(|message| {
            let detail = layerfs_api::json::parse(args.as_str())
                .is_ok_and(|args| layerfs_api::asks_detail(&args));
            layerfs_api::dispatch::not_run("Unavailable", &message, detail)
        })
    }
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
