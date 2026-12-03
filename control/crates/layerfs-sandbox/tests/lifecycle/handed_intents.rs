use layerfs_history::BranchId;
use layerfs_protocol::sdk::{hex, SdkValue};
use layerfs_sandbox::lifecycle::mount_intents::{end_handed, handed, Bound, Branch, HANDED};
use layerfs_sandbox::record::SandboxRecord;

fn branch(n: u8) -> BranchId {
    BranchId::from_authority([n; 16])
}

fn workspaces() -> Vec<Bound> {
    vec![
        Bound {
            path: "/w/a".to_owned(),
            bound: Some(([1; 32], Branch::Id(branch(7)))),
        },
        Bound {
            path: "/w/named".to_owned(),
            bound: Some(([3; 32], Branch::Named("p".to_owned(), "main".to_owned()))),
        },
        Bound {
            path: "/w/b".to_owned(),
            bound: Some(([2; 32], Branch::Id(branch(8)))),
        },
        Bound {
            path: "/w/none".to_owned(),
            bound: None,
        },
    ]
}

/// A close hands back each Workspace bound by Branch id, in order, with the
/// same path and ids; one bound by name or by nothing is not handed.
#[test]
fn handed_intents_keep_the_bound_workspaces_and_their_ids_in_order() {
    let SdkValue::List(items) = handed(&workspaces()) else {
        panic!("handed is a list");
    };
    assert_eq!(items.len(), 2, "{items:?}");
    let expected = [("/w/a", [1; 32], branch(7)), ("/w/b", [2; 32], branch(8))];
    for (item, (path, workspace, id)) in items.iter().zip(expected) {
        assert_eq!(item.get_text("path"), Some(path));
        assert_eq!(item.get_text("workspace"), Some(hex(&workspace).as_str()));
        assert_eq!(item.get_text("branch"), Some(hex(id.as_slice()).as_str()));
    }
}

/// The caller of a close ends what it handed back and drops the field:
/// each one not ended is a sentence of `left`, after what was there; an
/// item whose ids do not decode says so (N2 of the 3cf2cfc246 review),
/// not that nothing records its Workspace id.
#[test]
fn an_item_whose_ids_do_not_decode_says_so() {
    let home = std::env::temp_dir().join(format!("layerfs-handed-{}", std::process::id()));
    let daemon = SdkValue::map([("store", SdkValue::text("shop"))]);
    let record = SandboxRecord::from_record(
        "sb",
        SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("daemons", SdkValue::List(vec![daemon])),
        ]),
    );
    let SdkValue::List(mut items) = handed(&workspaces()) else {
        panic!("handed is a list");
    };
    items.push(SdkValue::map([
        ("path", SdkValue::text("/w/bad")),
        ("workspace", SdkValue::text("not hex")),
        ("branch", SdkValue::text(hex(branch(9).as_slice()))),
    ]));
    let answer = SdkValue::map([
        ("kind", SdkValue::text("Closed")),
        ("left", SdkValue::List(vec![SdkValue::text("earlier")])),
        (HANDED, SdkValue::List(items)),
    ]);
    let answer = end_handed(&home, &record, answer);
    assert!(answer.get(HANDED).is_none(), "{answer:?}");
    let Some(SdkValue::List(left)) = answer.get("left") else {
        panic!("no left: {answer:?}");
    };
    let left: Vec<&str> = (left.iter())
        .filter_map(|line| match line {
            SdkValue::Text(line) => Some(line.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(left.len(), 4, "{left:?}");
    assert_eq!(left[0], "earlier");
    let of = |path: &str| {
        let found = left
            .iter()
            .find(|line| line.contains(&format!("{path}'s ")));
        found
            .copied()
            .unwrap_or_else(|| panic!("no {path}: {left:?}"))
    };
    // decoded: not ended for want of the Store (this home has none)
    for path in ["/w/a", "/w/b"] {
        let line = of(path);
        assert!(line.contains("no Store named shop"), "{line}");
    }
    let line = of("/w/bad");
    assert!(
        line.contains("ids it was handed back do not decode"),
        "{line}"
    );
    assert!(!line.contains("nothing records"), "{line}");
}
