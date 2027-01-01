use layerfs_content::{ContentError, PathName};
use layerfs_history::{catalog::write_bindings, BindingHint};

#[test]
fn writes_full_batches_and_only_nonempty_tails_in_walk_order() {
    let rows: Vec<_> = [7, 2, 7, 4, 1]
        .into_iter()
        .enumerate()
        .map(|(i, child)| BindingHint {
            child,
            parent: 10 + i as u64,
            name: vec![b'a' + i as u8],
        })
        .collect();
    for count in 0..=rows.len() {
        let input = &rows[..count];
        let mut expected = input.chunks(2);
        let written = write_bindings(
            2,
            |batch| {
                assert_eq!(Some(batch), expected.next());
                Ok(())
            },
            |visit| {
                for row in input {
                    visit(row.child, row.parent, &PathName::from_bytes(&row.name)?)?;
                }
                Ok::<_, ContentError>(())
            },
        );
        assert_eq!(written, Ok(count as u64));
        assert_eq!(expected.next(), None);
    }
}

#[test]
fn failed_walk_keeps_its_error_and_drops_the_tail() {
    let name = PathName::from_bytes(b"x").unwrap();
    let mut batches = Vec::new();
    let result = write_bindings(
        2,
        |rows| {
            batches.push(rows.len());
            Ok(())
        },
        |visit| {
            for child in 1..=3 {
                visit(child, 4, &name).unwrap();
            }
            Err("captured reader")
        },
    );
    assert_eq!(result, Err("captured reader"));
    assert_eq!(batches, [2]);
}

#[test]
fn failed_full_or_final_write_returns_its_cause_without_replay() {
    let name = PathName::from_bytes(b"x").unwrap();
    for count in [3, 5] {
        let mut calls = 0;
        let mut visited = 0;
        let result = write_bindings(
            2,
            |_| {
                calls += 1;
                if calls == 2 {
                    return Err("catalog");
                }
                Ok(())
            },
            |visit| {
                for child in 1..=count {
                    visited += 1;
                    visit(child, 6, &name).map_err(|error| {
                        assert_eq!(error, ContentError::OutputRejected);
                        "walk stopped"
                    })?;
                }
                Ok(())
            },
        );
        assert_eq!(result, Err("catalog"));
        assert_eq!(calls, 2);
        assert_eq!(visited, count.min(4));
    }
}
