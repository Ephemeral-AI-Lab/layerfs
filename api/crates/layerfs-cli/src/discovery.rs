//! Machine-readable CLI discovery; these commands never open a home.
use crate::output;
use layerfs_api::{json, Kind};
use layerfs_protocol::sdk::SdkValue;
use std::process::ExitCode;

fn strings(values: impl IntoIterator<Item = impl AsRef<str>>) -> SdkValue {
    SdkValue::List(
        values
            .into_iter()
            .map(|s| SdkValue::text(s.as_ref()))
            .collect(),
    )
}

pub fn version() -> ExitCode {
    let features = [
        ("machine", cfg!(feature = "machine")),
        ("postgresql", true),
        ("tls", cfg!(feature = "tls")),
        // R5: a namespaces Sandbox runs its daemon through the bundle's
        // runtime layer (its loader and libraries, a static bash), so an
        // image with another libc or no shell starts and runs commands
        (
            "sandbox-runtime",
            cfg!(unix) && layerfs_os::runtime::LOADER.is_some(),
        ),
    ];
    output::result(
        &SdkValue::map([
            ("version", SdkValue::text(env!("CARGO_PKG_VERSION"))),
            ("commit", SdkValue::text(env!("LAYERFS_BUILD_COMMIT"))),
            (
                "dirty",
                SdkValue::Bool(env!("LAYERFS_BUILD_DIRTY") == "true"),
            ),
            (
                "features",
                strings(
                    features
                        .into_iter()
                        .filter(|(_, on)| *on)
                        .map(|(name, _)| name),
                ),
            ),
            // the Store formats this build writes, so "latest" can be checked (#804)
            (
                "formats",
                SdkValue::Map(
                    (layerfs_api::FORMATS.iter())
                        .map(|(engine, format)| ((*engine).to_owned(), SdkValue::Int(*format)))
                        .collect(),
                ),
            ),
        ]),
        false,
        None,
    )
}

pub fn help() -> ExitCode {
    let calls = layerfs_api::calls();
    let all = || calls.iter().map(|c| c.name()).collect::<Vec<_>>();
    let selected = |predicate: fn(&layerfs_api::Call) -> bool| {
        calls
            .iter()
            .filter(|c| predicate(c))
            .map(|c| c.name())
            .collect::<Vec<_>>()
    };
    let switch = |name: &str, applies: Vec<String>| {
        SdkValue::map([("name", SdkValue::text(name)), ("calls", strings(applies))])
    };
    let mut switches = vec![
        switch("--caller", all()),
        switch("--text", all()),
        switch("--json", all()),
        switch("--patch", selected(|c| c.name() == "file.apply")),
        switch("-A", selected(|c| c.name() == "file.grep")),
        switch("-B", selected(|c| c.name() == "file.grep")),
        switch("-C", selected(|c| c.name() == "file.grep")),
        switch("--detail", all()),
        switch("--with", selected(|c| !c.with.is_empty())),
        switch("-h", all()),
        switch("--help", all()),
        switch("--", all()),
        switch("--progress", selected(|c| c.arg("on_progress").is_some())),
        switch("--fail-on", selected(crate::parse::is_doctor)),
        switch("--scope", all()),
        switch("--scope-project", all()),
        switch("--scope-branch", all()),
        switch(
            "--from",
            selected(|c| {
                c.args
                    .iter()
                    .any(|a| matches!(a.kind, Kind::Content | Kind::Json))
            }),
        ),
        switch(
            "-m",
            selected(|c| c.options.iter().any(|a| a.name == "message")),
        ),
    ];
    let mut from = std::collections::BTreeMap::<String, Vec<String>>::new();
    for call in &calls {
        for arg in call.args.iter().chain(call.options) {
            if arg.optional && arg.kind == Kind::Text {
                from.entry(format!("--{}-from", arg.name.replace('_', "-")))
                    .or_default()
                    .push(call.name());
            }
        }
    }
    for (name, calls) in from {
        switches.push(switch(&name, calls));
    }
    #[cfg(windows)]
    switches
        .retain(|row| matches!(row.get("calls"),Some(SdkValue::List(names)) if !names.is_empty()));
    let command = |name, args: &[&str], options: &[&str]| {
        SdkValue::map([
            ("name", SdkValue::text(name)),
            ("args", strings(args)),
            ("options", strings(options)),
        ])
    };
    let commands = vec![
        #[cfg(unix)]
        command("worker", &[], &[]),
        command("help", &["[family]", "[call]"], &["--json"]),
        command("--version", &[], &["--json"]),
    ];
    let table = json::parse(&layerfs_api::table_json()).expect("the API table is valid JSON");
    output::result(
        &SdkValue::map([
            ("calls", table),
            ("commands", SdkValue::List(commands)),
            ("switches", SdkValue::List(switches)),
        ]),
        false,
        None,
    )
}
