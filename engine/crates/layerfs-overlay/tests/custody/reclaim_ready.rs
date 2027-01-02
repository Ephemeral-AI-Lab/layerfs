//! The sweep work kinds are a fixed list of three (#469). `maintain` refuses
//! any other stored kind. A new kind declared in the source or given a
//! dispatch arm fails this test until the list is changed on purpose.
const SOURCE: &str = include_str!("../../src/reclaim/ready.rs");

#[test]
fn maintenance_work_kinds_are_the_fixed_three() {
    let declared: Vec<&str> = SOURCE
        .lines()
        .filter_map(|line| line.strip_prefix("pub(crate) const "))
        .filter(|rest| rest.contains(": i64 = "))
        .collect();
    assert_eq!(
        declared,
        ["FOLD: i64 = 1;", "RETIRE: i64 = 2;", "SWEEP: i64 = 3;",]
    );
    let dispatch = &SOURCE[SOURCE.find("match item.kind {").unwrap()..];
    let dispatch = &dispatch[..dispatch.find("};").unwrap()];
    let arms: Vec<&str> = dispatch
        .lines()
        .filter_map(|line| line.trim().split(" => ").next())
        .filter(|arm| !arm.is_empty() && !arm.starts_with("match"))
        .collect();
    assert_eq!(arms, ["FOLD", "RETIRE", "SWEEP", "_"]);
}
