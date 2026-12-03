//! Maps pinned engine head names to public project handles.
use layerfs_persistence::diagnostic::Observation;
use layerfs_persistence::diagnostic::Reach;
use layerfs_protocol::sdk::{hex, SdkValue};

pub(super) fn fields(
    problem: Observation,
    layer: &str,
    store: &str,
    reach: Option<&Reach>,
) -> SdkValue {
    let mut fields = vec![
        ("layer", SdkValue::text(layer)),
        ("check", SdkValue::text(problem.id)),
        (
            "message",
            SdkValue::text(problem.message.chars().take(768).collect::<String>()),
        ),
        ("reached_by", SdkValue::Null),
    ];
    if let Some(id) = problem.object {
        fields.push(("object", SdkValue::text(hex(id.as_bytes()))));
    }
    if let Some(label) = problem.label {
        fields.push(("label", SdkValue::text(label)));
    }
    if let Some(reach) = reach {
        fields[3].1 = SdkValue::List(
            reach
                .heads
                .iter()
                .map(|(project, branch)| {
                    SdkValue::map([
                        ("project", SdkValue::text(format!("{store}/{project}"))),
                        ("branch", SdkValue::text(branch)),
                    ])
                })
                .collect(),
        );
        fields.push(("reached_by_count", super::layers::count(reach.count)));
        if reach.count == 0 {
            fields.push(("live", SdkValue::Bool(false)));
        }
    }
    layerfs_home::reply::values::map_of(fields)
}
