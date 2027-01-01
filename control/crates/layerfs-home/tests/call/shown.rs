//! An answer's list and its `<list>_count` companion (call surface 2.0
//! SCHEMA, conformance R1 F2-F4): the list keeps its first 20, and the
//! count is set only when the list was cut.
use layerfs_home::reply::values::{shown, SHOWN};
use layerfs_protocol::sdk::SdkValue;

#[test]
fn taking_a_field_preserves_its_allocation_and_the_first_match() {
    use layerfs_home::reply::values::take_field;

    let bytes = vec![1, 2, 3];
    let address = bytes.as_ptr();
    let mut frame = SdkValue::map([
        ("value", SdkValue::Bytes(bytes)),
        ("steps", SdkValue::Int(7)),
        ("value", SdkValue::Int(8)),
    ]);
    assert_eq!(take_field(&mut frame, "event"), None);
    let Some(SdkValue::Bytes(bytes)) = take_field(&mut frame, "value") else {
        panic!("first value must be the attachment");
    };
    assert_eq!(bytes.as_ptr(), address);
    assert_eq!(frame.get_int("steps"), Some(7));
    assert_eq!(take_field(&mut frame, "value"), Some(SdkValue::Null));
    assert_eq!(take_field(&mut SdkValue::Null, "value"), None);
}

fn names(n: usize) -> Vec<SdkValue> {
    (0..n).map(|i| SdkValue::text(format!("n{i}"))).collect()
}

fn len(list: &SdkValue) -> usize {
    match list {
        SdkValue::List(items) => items.len(),
        other => panic!("not a list: {other:?}"),
    }
}

#[test]
fn the_count_is_set_only_beside_a_cut_list() {
    // none, one and exactly 20: whole lists, no count
    for n in [0, 1, SHOWN] {
        let (list, count) = shown(names(n), 0, false);
        assert_eq!(len(&list), n);
        assert_eq!(count, SdkValue::Null, "{n}");
    }
    // 21: the first 20 and the count of all
    let (list, count) = shown(names(SHOWN + 1), 0, false);
    assert_eq!(len(&list), SHOWN);
    assert_eq!(list, SdkValue::List(names(SHOWN)));
    assert_eq!(count, SdkValue::Int(21));
    // the source knew more than it sent: its total
    let (list, count) = shown(names(3), 57, false);
    assert_eq!(len(&list), 3);
    assert_eq!(count, SdkValue::Int(57));
    // the source cut without a total: what is known
    let (_, count) = shown(names(2), 0, true);
    assert_eq!(count, SdkValue::Int(2));
}

#[test]
fn decision_totals_survive_both_windows_and_legacy_replies() {
    use layerfs_home::reply::values::{decided_units, overwritten};
    use SdkValue::{Bool, Int, List, Null};

    let empty = (List(Vec::new()), Null);
    assert_eq!(overwritten(&Null), empty);
    for (received, total, cut, expected) in [
        (0, None, false, Null),
        (0, None, true, Int(0)),
        (0, Some(1), true, Int(1)),
        (1, Some(i64::MAX), true, Int(i64::MAX)),
        (2, Some(-1), true, Int(2)),
        (3, Some(1), true, Int(3)),
        (20, None, false, Null),
        (21, None, false, Int(21)),
        (37, None, true, Int(37)),
        (37, Some(81), true, Int(81)),
    ] {
        let rows: Vec<_> = names(received)
            .into_iter()
            .map(|name| SdkValue::map([("path", name)]))
            .collect();
        let mut reply = SdkValue::map([
            ("lww", List(rows.clone())),
            ("units", List(rows.clone())),
            ("lwwTruncated", Bool(cut)),
            ("unitsTruncated", Bool(cut)),
        ]);
        if let (Some(n), SdkValue::Map(fields)) = (total, &mut reply) {
            fields.push(("overwrittenCount".into(), Int(n)));
            fields.push(("unitsCount".into(), Int(n)));
        }
        let kept = received.min(SHOWN);
        assert_eq!(overwritten(&reply), (List(names(kept)), expected.clone()));
        assert_eq!(
            decided_units(&reply),
            (List(rows[..kept].to_vec()), expected)
        );
    }
}
