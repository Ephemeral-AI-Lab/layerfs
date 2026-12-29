//! A Store call's open fields read from its `store.call` frame
//! (layerfs-project#109 R8).
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::open::args::ROUTING;
use layerfs_store::admin::route::call::CallFrame;

#[test]
fn owned_frame_moves_the_first_payload_and_keeps_refusal_order() {
    let bytes = vec![7; 1024];
    let original = bytes.as_ptr();
    let args = SdkValue::map([
        ("store", SdkValue::text("first")),
        ("bytes", SdkValue::Bytes(bytes)),
    ]);
    let method = String::from("file.write");
    let original_method = method.as_ptr();
    let frame = SdkValue::map([
        ("args", args),
        ("args", SdkValue::Null),
        ("op", SdkValue::Text(method)),
        ("op", SdkValue::Null),
    ]);
    let call = CallFrame::decode_owned(frame).unwrap();
    assert_eq!(call.method, "file.write");
    assert_eq!(call.method.as_ptr(), original_method);
    assert_eq!(call.store, "first");
    let Some(SdkValue::Bytes(moved)) = call.fields.get("bytes") else {
        panic!("missing payload")
    };
    assert_eq!(moved.as_ptr(), original);
    for frame in [
        SdkValue::Null,
        SdkValue::map([("op", SdkValue::text("file.write"))]),
    ] {
        let expected = CallFrame::decode(&frame).err().unwrap();
        let actual = CallFrame::decode_owned(frame).err().unwrap();
        assert_eq!(actual.code, expected.code);
        assert_eq!(actual.message, expected.message);
    }
}

#[test]
fn reads_the_routing_fields_and_refuses_a_missing_store_path() {
    let args = SdkValue::map([
        ("home", SdkValue::text("/h")),
        ("store", SdkValue::text("s")),
        ("project", SdkValue::text("p")),
        ("storePath", SdkValue::text("")),
        (
            "postgresql",
            SdkValue::map([("url", SdkValue::text("postgresql://u:pw@x/db"))]),
        ),
    ]);
    let frame = SdkValue::map([("op", SdkValue::text("m")), ("args", args)]);
    let open = CallFrame::decode(&frame).unwrap().open();
    assert_eq!(open.home.as_deref(), Some(std::path::Path::new("/h")));
    assert_eq!(
        (open.store.as_deref(), open.project.as_deref()),
        (Some("s"), Some("p"))
    );
    let postgresql = open.postgresql.as_ref().unwrap();
    assert_eq!(postgresql.url().unwrap(), "postgresql://u:pw@x/db");
    assert_eq!(postgresql.setting().unwrap(), "local");
    assert_eq!(
        postgresql.schema().unwrap_err().message,
        "postgresql.schema is required"
    );
    let refusal = open.store_path().unwrap_err();
    assert_eq!(refusal.code, "InvalidInput");
    assert_eq!(
        refusal.message,
        "a Store call needs storePath, the Store volume's Store file"
    );
    assert!(ROUTING.contains(&"store_record") && !ROUTING.contains(&"project"));
}

/// A Store record's selection encodes to the `postgresql` value the untyped
/// map was, field for field and in order, and reads back to itself; a
/// field it lacks is left out.
#[test]
fn a_selection_encodes_to_the_untyped_postgresql_value() {
    use layerfs_home::json::{parse, print};
    use layerfs_store::admin::open::args::PgSelection;
    use layerfs_store::admin::record::store::StoreRecord;
    use layerfs_store::backend::postgresql::connect::selection_at;
    let record = StoreRecord::from_record(
        "pg",
        parse(r#"{"name":"pg","kind":"postgresql","synchronous_commit":"on"}"#).unwrap(),
    );
    let selection = selection_at(&record, "postgresql://u:pw@x/db".to_owned());
    let value = selection.encode();
    assert_eq!(
        print(&value),
        r#"{"url":"postgresql://u:pw@x/db","schema":"layerfs","synchronousCommit":"on"}"#
    );
    assert_eq!(print(&PgSelection::read(&value).encode()), print(&value));
    let partial = PgSelection {
        url: Some("postgresql://x/db".to_owned()),
        ..PgSelection::default()
    };
    assert_eq!(print(&partial.encode()), r#"{"url":"postgresql://x/db"}"#);
}
