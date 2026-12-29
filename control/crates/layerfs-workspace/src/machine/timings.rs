//! A Commit's `timings` (`workspace.commit --detail`, layerfs-project#343):
//! where its time went, from the telemetry the daemon answers beside a
//! traced Commit. Every `*_us` is whole microseconds.
use layerfs_protocol::sdk::SdkValue;

/// `(answered key, telemetry field)`: what the thread that reads and chunks
/// the changed files did, from the construction receipt.
const PRODUCER: [(&str, &str); 2] = [("read_us", "file_source_ns"), ("chunk_us", "file_chunk_ns")];
/// Its waits on the Save thread, from the Save work.
const PRODUCER_WAITS: [(&str, &str); 2] = [
    ("queue_wait_us", "handoff_blocked_ns"),
    ("answer_wait_us", "handoff_read_wait_ns"),
];
/// The Save thread. `compress_wait_us` is a part of `compress_us`; `flush`,
/// `publish` and `close` follow each other.
const SAVE: [(&str, &str); 10] = [
    ("producer_wait_us", "handoff_wait_ns"),
    ("accept_us", "handoff_accept_ns"),
    ("locate_us", "locate_ns"),
    ("compress_us", "full_ns"),
    ("compress_wait_us", "off_thread_wait_ns"),
    ("delta_us", "delta_ns"),
    ("pack_us", "group_ns"),
    ("flush_us", "flush_wall_ns"),
    ("publish_us", "publication_wall_ns"),
    ("close_us", "finish_close_wall_ns"),
];
/// The encode workers and publication peers, each summed over its threads.
const BACKGROUND: [(&str, &str); 2] = [
    ("compress_us", "off_thread_encode_ns"),
    ("publish_us", "off_thread_publish_ns"),
];

/// `{ total_us, phases, producer, save, background }` of a traced Commit's
/// `telemetry`; null when it holds no Commit timing (it did not fit beside
/// the reply). `phases` run one after another. `producer`, `save` and
/// `background` run at the same time, inside the `construct` phase and the
/// ones that finish the Save, so they add up to neither it nor each other;
/// they are null when nothing was saved.
pub fn timings(telemetry: &SdkValue) -> SdkValue {
    let Some((total, phases)) = phases(telemetry) else {
        return SdkValue::Null;
    };
    let save = telemetry.get("save");
    let lane = |fields: Vec<(String, SdkValue)>| match save {
        Some(_) => SdkValue::Map(fields),
        None => SdkValue::Null,
    };
    let mut producer = micros(telemetry.get("construction"), &PRODUCER);
    producer.extend(micros(save, &PRODUCER_WAITS));
    let mut background = micros(save, &BACKGROUND);
    background.push((
        "publications".to_owned(),
        save.and_then(|save| save.get("off_thread_published"))
            .cloned()
            .unwrap_or_default(),
    ));
    SdkValue::map([
        ("total_us", SdkValue::Int(total)),
        ("phases", SdkValue::Map(phases)),
        ("producer", lane(producer)),
        ("save", lane(micros(save, &SAVE))),
        ("background", lane(background)),
    ])
}

fn micros(from: Option<&SdkValue>, fields: &[(&str, &str)]) -> Vec<(String, SdkValue)> {
    (fields.iter())
        .map(|(key, field)| {
            let ns = from.and_then(|from| from.get_int(field));
            let us = ns.map_or(SdkValue::Null, |ns| SdkValue::Int(ns / 1000));
            ((*key).to_owned(), us)
        })
        .collect()
}

/// The Commit's wall and its phases in order: the mount's `drain` before it,
/// then the first level of the `commit` root. A phase that ran more than
/// once is one sum. A `wait.*` node there holds the Commit's waits that no
/// phase reported.
fn phases(telemetry: &SdkValue) -> Option<(i64, Vec<(String, SdkValue)>)> {
    let Some(SdkValue::List(nodes)) = telemetry.get("timing").and_then(|t| t.get("nodes")) else {
        return None;
    };
    // `[name, parent, microseconds, …]`, a parent before its children
    let nodes: Vec<(&str, i64, i64)> = (nodes.iter())
        .filter_map(|node| match node {
            SdkValue::List(node) => match &node[..] {
                [SdkValue::Text(name), SdkValue::Int(parent), SdkValue::Int(us), ..] => {
                    Some((name.as_str(), *parent, *us))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    let commit = (nodes.iter()).position(|(name, parent, _)| *name == "commit" && *parent < 0)?;
    let mut total = nodes[commit].2;
    let mut phases: Vec<(String, SdkValue)> = Vec::new();
    for (name, parent, us) in nodes {
        let drain = name == "drain" && parent < 0;
        if !drain && parent != commit as i64 {
            continue;
        }
        if drain {
            total += us;
        }
        let key = format!("{}_us", name.replace('.', "_"));
        match phases.iter_mut().find(|(known, _)| *known == key) {
            Some((_, SdkValue::Int(sum))) => *sum += us,
            _ => phases.push((key, SdkValue::Int(us))),
        }
    }
    Some((total, phases))
}
