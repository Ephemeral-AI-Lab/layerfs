//! A `workspace.commit --force` that replaced another head says so in its
//! short answer: the Commit it displaced is no longer in the Branch's
//! history, and its id is the way back to that work. Every other Commit's short answer
//! stays as short as it was.
use layerfs_api::{json, shape, Asked};
use layerfs_protocol::sdk::SdkValue;

const MADE: &str = "120e4c6ca4a9a6";
const REPLACED: &str = "12176a55d84df1";

/// `workspace.commit`'s answer, shaped by its table entry's form.
fn answer(displaced: SdkValue, detail: bool) -> SdkValue {
    let made = SdkValue::map([
        ("id", SdkValue::text(MADE)),
        ("parent", SdkValue::text("12c06c19370c91")),
        ("root", SdkValue::text("cc")),
        ("message", SdkValue::Null),
        ("time", SdkValue::Int(0)),
    ]);
    let full = layerfs_workspace::answers::committed(&SdkValue::map([
        ("kind", SdkValue::text("Committed")),
        ("head", SdkValue::text(MADE)),
        ("commit", made),
        ("displacedHead", displaced),
        ("merged", SdkValue::Null),
        ("lww", SdkValue::List(Vec::new())),
        ("lwwTruncated", SdkValue::Bool(false)),
    ]));
    let call = "workspace.commit";
    let form = layerfs_api::find(call).unwrap().form.unwrap();
    let asked = Asked {
        detail,
        with: Vec::new(),
    };
    shape::shape(call, form, &[], full, &asked)
}

#[test]
fn a_forced_commit_s_short_answer_names_the_head_it_replaced() {
    let short = answer(SdkValue::text(REPLACED), false);
    assert_eq!(
        json::print(&short),
        format!(r#"{{"commit":"{MADE}","displaced":"{REPLACED}"}}"#)
    );
}

#[test]
fn a_commit_that_replaced_nothing_answers_its_id_alone() {
    let short = answer(SdkValue::Null, false);
    assert_eq!(json::print(&short), format!(r#"{{"commit":"{MADE}"}}"#));
    // the long form keeps the key, null
    let long = answer(SdkValue::Null, true);
    assert_eq!(long.get("displaced"), Some(&SdkValue::Null));
}
