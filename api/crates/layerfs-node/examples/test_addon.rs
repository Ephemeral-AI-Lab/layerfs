//! Test-only native addon exercising `layerfs-node`'s real `run::call` and
//! `layerfs_api::dispatch::call_json` with synthetic panicking and blocking
//! calls, loaded via `LAYERFS_NATIVE` from `api/node/test/`.
#[path = "../src/run.rs"]
mod run;

use layerfs_api::dispatch::table::{call as entry, opt, PROGRESS};
use layerfs_api::{Calls, Context, Families, Family, Kind, Outcome, SdkValue};
use napi::{Env, JsFunction, JsObject};
use napi_derive::napi;
use std::time::Duration;

fn panic_read(_ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    panic!("PANIC-SECRET-READ")
}

fn panic_write(_ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    panic!("PANIC-SECRET-WRITE")
}

fn panic_after_event(ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    let (_, events) = ctx.parts();
    events.phase("check", Some(0), Some(1), Vec::new());
    panic!("PANIC-SECRET-EVENT")
}

fn hold(_ctx: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let ms = args.get_int("ms").unwrap_or(0).max(0) as u64;
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
    Ok(SdkValue::map([("slept_ms", SdkValue::Int(ms as i64))]))
}

const CALLS: Calls = &[
    entry(
        "probe",
        "panic_read",
        &[],
        &[opt("secret", Kind::Text).redact()],
        "read-only call that panics",
        panic_read,
    )
    .unopened()
    .quiet()
    .read_only(),
    entry(
        "probe",
        "panic_write",
        &[],
        &[opt("secret", Kind::Text).redact()],
        "mutating call that panics",
        panic_write,
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "panic_after_event",
        &[],
        &[PROGRESS],
        "read-only call that emits an event then panics",
        panic_after_event,
    )
    .unopened()
    .quiet()
    .read_only(),
    entry(
        "probe",
        "hold",
        &[],
        &[opt("ms", Kind::Int)],
        "sleeps for ms milliseconds and answers",
        hold,
    )
    .unopened()
    .quiet()
    .read_only(),
];

fn probe_calls() -> Calls {
    CALLS
}

const FAMILIES: Families = &[Family {
    name: "probe",
    list: probe_calls,
}];

pub use run::Cancellation;

#[napi]
pub fn table() -> String {
    layerfs_api::dispatch::table_json(FAMILIES)
}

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
    run::call(
        env,
        FAMILIES,
        name,
        args,
        root,
        scope,
        on_event,
        cancellation,
    )
}

#[napi]
pub fn close() -> u32 {
    0
}
