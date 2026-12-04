//! `--stream` (`workspace exec`) is a Boolean option like the others, read
//! against the real table entry: bare or `=true` passes the command's output
//! through, `=false` keeps the result, and any other value is a wrong
//! command line.
use layerfs_cli::parse::parse;
use layerfs_protocol::sdk::SdkValue;

fn parsed(line: &[&str]) -> Result<(bool, Option<SdkValue>), String> {
    let call = layerfs_api::find("workspace.exec").expect("the table has workspace.exec");
    let words = line
        .iter()
        .map(|word| (*word).to_owned())
        .collect::<Vec<_>>();
    parse(call, &words, &mut &b""[..])
        .map(|parsed| (parsed.switches.stream, parsed.args.get("stream").cloned()))
        .map_err(|usage| usage.0)
}

#[test]
fn the_renderer_follows_the_value_of_stream() {
    for line in [
        &["d1:one", "true", "--stream"][..],
        &["d1:one", "true", "--stream=true"][..],
    ] {
        assert_eq!(
            parsed(line),
            Ok((true, Some(SdkValue::Bool(true)))),
            "{line:?}"
        );
    }
    assert_eq!(
        parsed(&["d1:one", "true", "--stream=false"]),
        Ok((false, Some(SdkValue::Bool(false))))
    );
    assert_eq!(parsed(&["d1:one", "true"]), Ok((false, None)));
}

#[test]
fn a_stream_value_other_than_true_or_false_is_a_wrong_command_line() {
    for line in [
        &["d1:one", "true", "--stream=maybe"][..],
        &["d1:one", "true", "--stream="][..],
        &["d1:one", "true", "--stream=1"][..],
    ] {
        assert_eq!(
            parsed(line),
            Err("workspace.exec: `stream` is true or false".to_owned()),
            "{line:?}"
        );
    }
}
