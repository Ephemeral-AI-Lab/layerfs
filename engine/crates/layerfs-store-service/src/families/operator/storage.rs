//! Publication counters and Init's recorded totals; diagnostics never scan the object catalog.
use crate::{
    lookup::{self as args, Answer},
    store::Store,
};
use layerfs_protocol::sdk::SdkValue;
use std::sync::Arc;

pub fn stats(store: &Arc<Store>) -> Answer {
    let value = store.history().statistics().map_err(args::history)?;
    let ratio = |n: u64, d: u64| {
        if d == 0 {
            SdkValue::Null
        } else {
            SdkValue::text(format!("{:.6}", n as f64 / d as f64))
        }
    };
    Ok(SdkValue::map([
        ("logical", SdkValue::Int(value.logical as i64)),
        ("canonical", SdkValue::Int(value.canonical as i64)),
        ("stored", SdkValue::Int(value.stored as i64)),
        ("metadata", SdkValue::Int(value.metadata as i64)),
        ("file", SdkValue::Int(value.file as i64)),
        ("free", SdkValue::Int(value.free as i64)),
        ("dedupe", ratio(value.logical, value.canonical)),
        ("compression", ratio(value.canonical, value.stored)),
        (
            "init",
            value.init.map_or(SdkValue::Null, |init| {
                SdkValue::map([
                    ("entries", SdkValue::Int(init.entries as i64)),
                    ("files", SdkValue::Int(init.files as i64)),
                    ("bytes", SdkValue::Int(init.bytes as i64)),
                    ("canonical", SdkValue::Int(init.canonical as i64)),
                    ("stored", SdkValue::Int(init.stored as i64)),
                    ("metadata", SdkValue::Int(init.metadata as i64)),
                    ("millis", SdkValue::Int(init.millis as i64)),
                ])
            }),
        ),
    ]))
}
