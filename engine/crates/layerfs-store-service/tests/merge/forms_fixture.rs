//! The root-form Store behind `merge_mixed_forms` (#355 M1 x #360). Run on
//! a build before #360 item 2, where every inode value carries its metadata
//! in the root form: it seals a base tree and a Branch `r` changed in that
//! form (a move, two content edits and a mode change), for a build with the
//! inline form to merge against. The output is
//! checked in at `tests/fixtures/merge-forms-root.sqlite` on the branch that
//! carries #360, converted to schema version 2 (#91, inode value and
//! binding hint blocks) with `tools/store_blocks.py migrate`, and moved to
//! schema version 3 (#776 R1: the Commit attempt column and index, empty for
//! its two Commits; versions 42 to 62) by a one-off offline rewrite, then to
//! schema version 4 (#1104: the Commit author column, null for both; versions
//! 62 to 82) by another: step 3 -> 4's `ALTER TABLE` and version updates,
//! with the author line added to the recorded source after `attempt` and the
//! recorded definition taken from the live schema, as `store upgrade`
//! refuses this hand-made Store (it has no `gc_intent`), and then to schema
//! version 5 (#1133: the Commit author column renamed `caller`; versions 82
//! to 102) by a third: step 4 -> 5's `RENAME COLUMN` and version updates,
//! with the recorded source's author line renamed as the rename rewrites
//! the schema text, its two version CHECKs moved as the live tables' are,
//! and the recorded definition again taken from the live schema.
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use std::fs;
use support::{write, Fixture};

/// Entries below the root of the base tree.
pub const ENTRIES: usize = 14;

fn mv(from: &str, to: &str) -> SdkValue {
    SdkValue::map([
        ("op", SdkValue::text("mv")),
        ("from", SdkValue::text(from)),
        ("to", SdkValue::text(to)),
    ])
}

#[test]
#[ignore = "setup: writes the root-form Store to LAYERFS_355_FORMS_FIXTURE"]
fn prepare_root_form_fixture() {
    let out = std::env::var_os("LAYERFS_355_FORMS_FIXTURE").expect("output path");
    let fixture = Fixture::new("merge-forms-prepare", |source| {
        for directory in ["d1", "f", "h"] {
            fs::create_dir(source.join(directory)).unwrap();
        }
        fs::write(source.join("d1/a.txt"), b"a\n").unwrap();
        fs::write(source.join("d1/b.txt"), b"b\n").unwrap();
        for name in ["same", "rmode", "mode", "edit", "other", "both"] {
            fs::write(source.join(format!("f/{name}.txt")), b"1\n2\n3\n").unwrap();
        }
        fs::write(source.join("h/one"), b"linked\n").unwrap();
        fs::hard_link(source.join("h/one"), source.join("h/two")).unwrap();
        fs::write(source.join("top.txt"), b"top\n").unwrap();
        ENTRIES
    });
    fixture.fork("r");
    fixture.apply(
        "r",
        vec![
            mv("/d1", "/moved"),
            write("/f/other.txt", "1\n2\nother, r\n"),
            write("/f/both.txt", "1\n2\nboth, r\n"),
        ],
    );
    // A real mode change in the root form, against which the other side
    // makes a form-only change.
    fixture.chmod("r", "/f/rmode.txt", 0o600);
    let host = fixture.close();
    fs::copy(&host.config.path, &out).unwrap();
    println!(
        "MERGE_FORMS_FIXTURE {:?} bytes={}",
        out,
        fs::metadata(&out).unwrap().len()
    );
    host.cleanup();
}
