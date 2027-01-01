//! The CLI's value-based budget check (#819 rounds 5 and 6) agrees with
//! the worker's check of the change frame it decodes, `{"change": value}`
//! printed, at and past each bound, so a list the CLI streams is never
//! refused for size.
use layerfs_home::json;
use layerfs_machine::route::{value_within_budget, within_budget};
use layerfs_protocol::sdk::SdkValue;

/// The change frame's JSON text the worker checks.
fn framed(value: &SdkValue) -> String {
    json::print(&SdkValue::map([("change", value.clone())]))
}

fn agrees(value: &SdkValue) -> bool {
    let printed = within_budget(framed(value).as_bytes());
    assert_eq!(value_within_budget(value), printed, "{value:?}");
    printed
}

fn nested(levels: usize) -> SdkValue {
    (0..levels).fold(SdkValue::Null, |inner, _| SdkValue::List(vec![inner]))
}

fn object(fields: usize) -> SdkValue {
    SdkValue::Map(
        (0..fields)
            .map(|n| (format!("f{n}"), SdkValue::Int(n as i64)))
            .collect(),
    )
}

#[test]
fn the_value_check_matches_the_printed_check_at_every_bound() {
    let small = SdkValue::map([
        ("op", SdkValue::text("edit")),
        (
            "oldText",
            SdkValue::text("a \"quoted\"\\ line\n\twith\r\u{1} controls é"),
        ),
        ("newText", SdkValue::Bytes(vec![0xff, 0, 1, 2])),
        ("replaceAll", SdkValue::Bool(false)),
        ("mode", SdkValue::Null),
        ("n", SdkValue::Int(-12345)),
        (
            "list",
            SdkValue::List(vec![SdkValue::Bool(true), SdkValue::text("")]),
        ),
    ]);
    assert!(agrees(&small));
    // depth: the frame is one of the 32 levels, so 31 pass, 32 do not
    assert!(agrees(&nested(31)));
    assert!(!agrees(&nested(32)));
    // width: 128 fields pass, 129 do not
    assert!(agrees(&object(128)));
    assert!(!agrees(&object(129)));
    // size: around the 4 MiB decoded estimate, with escapes counted
    let around =
        |len: usize, fill: &str| SdkValue::map([("oldText", SdkValue::text(fill.repeat(len)))]);
    // `{"change":{"oldText":"x…"}}`: 3 × (len + 25) + 4 × 256 <= 4 MiB,
    // so len <= 1,397,735
    let last = last_that_fits(|len| around(len, "x"));
    assert_eq!(last, 1_397_735, "the bound was not crossed where computed");
    // the frame's own cost counts: the same change unframed would fit
    let past = around(1_397_736, "x");
    assert!(!value_within_budget(&past));
    assert!(within_budget(json::print(&past).as_bytes()));
    assert!(!within_budget(framed(&past).as_bytes()));
    last_that_fits(|len| around(len, "\n"));
    last_that_fits(|len| around(len, "\u{2}"));
    last_that_fits(|len| SdkValue::map([("bytes", SdkValue::Bytes(vec![0xff; len]))]));
}

/// The largest `len` whose value the value check lets through; the printed
/// check agrees there and at the next one, so both have the same bound.
fn last_that_fits(value: impl Fn(usize) -> SdkValue) -> usize {
    let (mut fits, mut past) = (1, 4 << 20);
    while past - fits > 1 {
        let len = (fits + past) / 2;
        match value_within_budget(&value(len)) {
            true => fits = len,
            false => past = len,
        }
    }
    assert!(agrees(&value(fits)), "{fits} fits");
    assert!(!agrees(&value(past)), "{past} does not");
    fits
}
