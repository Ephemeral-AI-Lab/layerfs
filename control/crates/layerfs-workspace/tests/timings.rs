//! A Commit's `timings` (`workspace.commit --detail`, layerfs-project#343)
//! from the telemetry a daemon answers beside a traced Commit.
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers::committed;
#[cfg(unix)]
use layerfs_workspace::machine::timings::timings;

#[cfg(unix)]
fn node(name: &str, parent: i64, us: i64) -> SdkValue {
    SdkValue::List(vec![
        SdkValue::text(name),
        SdkValue::Int(parent),
        SdkValue::Int(us),
        SdkValue::text("ok"),
        SdkValue::Bool(false),
    ])
}

#[cfg(unix)]
fn telemetry(nodes: Vec<SdkValue>, parts: &[(&str, &[(&str, i64)])]) -> SdkValue {
    let timing = SdkValue::map([
        ("nodes", SdkValue::List(nodes)),
        ("omitted", SdkValue::Int(0)),
    ]);
    let mut fields = vec![("timing".to_owned(), timing)];
    for (name, values) in parts {
        let values = (values.iter())
            .map(|(key, value)| ((*key).to_owned(), SdkValue::Int(*value)))
            .collect();
        fields.push(((*name).to_owned(), SdkValue::Map(values)));
    }
    SdkValue::Map(fields)
}

#[cfg(unix)]
fn print(value: &SdkValue) -> String {
    layerfs_home::json::print(value)
}

#[cfg(unix)]
#[test]
fn a_commit_s_timings_are_its_phases_and_what_ran_at_once() {
    let nodes = vec![
        // the mount's drain is a root of its own, before the Commit
        node("drain", -1, 40),
        node("commit", -1, 1_000),
        node("capture", 1, 10),
        node("construct", 1, 700),
        // below a phase: inside it, not a phase
        node("captured.namespace", 3, 690),
        node("merge.lane", 1, 20),
        node("publish", 1, 200),
        // the lane ran twice: one sum
        node("merge.lane", 1, 5),
        // the Commit's waits that no phase reported
        node("wait.writer", 1, 60),
        // the observation's own spans are not the Commit's
        node("observe.after", -1, 9_999),
    ];
    let construction: &[_] = &[("file_source_ns", 1_999), ("file_chunk_ns", 176_000)];
    let save: &[_] = &[
        ("flush_wall_ns", 14_000),
        ("publication_wall_ns", 15_000),
        ("finish_close_wall_ns", 16_000),
        ("handoff_accept_ns", 1_000),
        ("handoff_wait_ns", 2_000),
        ("handoff_blocked_ns", 3_000),
        ("handoff_read_wait_ns", 4_000),
        ("full_ns", 5_000),
        ("delta_ns", 6_000),
        ("group_ns", 7_000),
        ("off_thread_encode_ns", 8_000),
        ("off_thread_wait_ns", 9_000),
        ("off_thread_publish_ns", 10_000),
        ("off_thread_published", 11),
        ("locate_ns", 12_000),
    ];
    let told = telemetry(nodes, &[("construction", construction), ("save", save)]);
    assert_eq!(
        print(&timings(&told)),
        r#"{"total_us":1040,"phases":{"drain_us":40,"capture_us":10,"construct_us":700,"merge_lane_us":25,"publish_us":200,"wait_writer_us":60},"producer":{"read_us":1,"chunk_us":176,"queue_wait_us":3,"answer_wait_us":4},"save":{"producer_wait_us":2,"accept_us":1,"locate_us":12,"compress_us":5,"compress_wait_us":9,"delta_us":6,"pack_us":7,"flush_us":14,"publish_us":15,"close_us":16},"background":{"compress_us":8,"publish_us":10,"publications":11}}"#
    );
}

#[cfg(unix)]
#[test]
fn an_unchanged_commit_has_phases_and_no_save() {
    let nodes = vec![node("commit", -1, 30), node("uptodate.state", 0, 12)];
    assert_eq!(
        print(&timings(&telemetry(nodes, &[]))),
        r#"{"total_us":30,"phases":{"uptodate_state_us":12},"producer":null,"save":null,"background":null}"#
    );
}

#[cfg(unix)]
/// Telemetry too large for its reply gives way to a note, and a daemon's
/// answer is never trusted to be well formed: no timings, and no failure.
#[test]
fn telemetry_without_a_commit_timing_answers_null() {
    let note = SdkValue::map([("diagnosticError", SdkValue::text("Oversized"))]);
    assert_eq!(timings(&note), SdkValue::Null);
    let odd = vec![
        SdkValue::Null,
        SdkValue::List(vec![SdkValue::text("commit")]),
    ];
    assert_eq!(timings(&telemetry(odd, &[])), SdkValue::Null);
    let inner = vec![node("bind", -1, 5), node("commit", 0, 5)];
    assert_eq!(timings(&telemetry(inner, &[])), SdkValue::Null);
}

#[test]
fn a_commit_answers_the_timings_it_was_given_else_null() {
    let answer = |more: Option<SdkValue>| {
        let mut fields = vec![("kind".to_owned(), SdkValue::text("UpToDate"))];
        fields.extend(more.map(|timings| ("timings".to_owned(), timings)));
        committed(&SdkValue::Map(fields)).get("timings").cloned()
    };
    assert_eq!(answer(None), Some(SdkValue::Null));
    let given = SdkValue::map([("total_us", SdkValue::Int(1))]);
    assert_eq!(answer(Some(given.clone())), Some(given));
}
