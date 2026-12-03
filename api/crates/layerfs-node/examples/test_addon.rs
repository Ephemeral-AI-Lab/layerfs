//! Test addon for the Node panic isolation test. It builds the same native
//! bridge as the package and links it to a private SDK family.
#[path = "../src/call.rs"]
mod call;
#[path = "../src/control.rs"]
mod control;

use layerfs_api::dispatch::table::{a, call as entry, PROGRESS};
use layerfs_api::{dispatch, Call, Calls, Client, Family, Kind};
use std::path::Path;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};

const CALLS: &[Call] = &[
    entry(
        "probe",
        "wait",
        &[a("release", Kind::Text)],
        &[PROGRESS],
        "wait for a test-owned release file",
        |ctx, args| {
            let path = Path::new(args.get_text("release").unwrap());
            ctx.parts().1.phase("waiting", None, None, Vec::new());
            let deadline = Instant::now() + Duration::from_secs(8);
            while !path.is_file() {
                assert!(Instant::now() < deadline, "fixture was never released");
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(layerfs_api::json::parse("true").unwrap())
        },
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "panic",
        &[],
        &[PROGRESS],
        "emit an event and panic",
        |ctx, _| {
            ctx.parts().1.phase("before_panic", None, None, Vec::new());
            panic!("test addon panic");
        },
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "burst",
        &[],
        &[PROGRESS],
        "emit a sequence of progress events",
        |ctx, _| {
            for index in 0..129 {
                ctx.parts().1.phase("burst", Some(index), None, Vec::new());
            }
            Ok(layerfs_api::json::parse("true").unwrap())
        },
    )
    .unopened()
    .quiet(),
];

fn probe_calls() -> Calls {
    CALLS
}

const FAMILIES: &[Family] = &[Family {
    name: "probe",
    list: probe_calls,
}];

fn table_json() -> String {
    dispatch::table_json(FAMILIES)
}

fn call_json_cancellable(
    root: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
    _: Option<Arc<AtomicBool>>,
) -> String {
    dispatch::call_json(FAMILIES, root, scope, name, args, events, client)
}
