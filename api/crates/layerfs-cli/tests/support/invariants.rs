#![allow(dead_code)]
#[path = "../../../layerfs-api/tests/support/invariants.rs"]
mod shared;

// `stage_stop` prints its skips through it; `store_process` has none
#[allow(unused_imports)]
pub use shared::not_run;
pub use shared::{DoctorCheck, FileCheck, LeftoverScope, MountCheck, SettledExpect};

use crate::common::{layerfs, run, text};
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

fn arg_text<'a>(args: &'a [(&str, SdkValue)], key: &str) -> &'a str {
    args.iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| match v {
            SdkValue::Text(s) => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing text arg {key} in {args:?}"))
}

fn cli_call(
    home: &Path,
    method: &str,
    args: &[(&str, SdkValue)],
) -> Result<SdkValue, (String, String)> {
    let mut words: Vec<String> = match method {
        "store.get" => {
            let mut w = vec![
                "store".into(),
                "get".into(),
                arg_text(args, "store").into(),
                "--detail".into(),
                "--json".into(),
            ];
            if let Some((_, SdkValue::List(items))) = args.iter().find(|(k, _)| *k == "with") {
                for item in items {
                    if let SdkValue::Text(s) = item {
                        w.push("--with".into());
                        w.push(s.clone());
                    }
                }
            }
            w
        }
        "project.list" => vec![
            "project".into(),
            "list".into(),
            "--store".into(),
            arg_text(args, "store").into(),
            "--json".into(),
        ],
        "file.read" => vec![
            "file".into(),
            "read".into(),
            arg_text(args, "project").into(),
            arg_text(args, "branch").into(),
            arg_text(args, "path").into(),
            "--json".into(),
        ],
        "branch.list" => vec![
            "branch".into(),
            "list".into(),
            arg_text(args, "project").into(),
            "--json".into(),
        ],
        "branch.fork" => vec![
            "branch".into(),
            "fork".into(),
            arg_text(args, "project").into(),
            arg_text(args, "name").into(),
            arg_text(args, "from").into(),
            "--json".into(),
        ],
        "branch.remove" => vec![
            "branch".into(),
            "remove".into(),
            arg_text(args, "project").into(),
            arg_text(args, "branch").into(),
            "--json".into(),
        ],
        "machine.update" => vec![
            "machine".into(),
            "update".into(),
            arg_text(args, "machine").into(),
            "--daemon".into(),
            arg_text(args, "daemon").into(),
            "--json".into(),
        ],
        "workspace.mount" => vec![
            "workspace".into(),
            "mount".into(),
            arg_text(args, "project").into(),
            arg_text(args, "branch").into(),
            "--host".into(),
            "--name".into(),
            arg_text(args, "name").into(),
            "--json".into(),
        ],
        "workspace.unmount" => vec![
            "workspace".into(),
            "unmount".into(),
            arg_text(args, "workspace").into(),
            "--discard".into(),
            "--json".into(),
        ],
        "store.doctor" => vec![
            "store".into(),
            "doctor".into(),
            arg_text(args, "store").into(),
            "--detail".into(),
            "--json".into(),
        ],
        other => panic!("unsupported CLI invariant call: {other}"),
    };
    let refs: Vec<&str> = words.iter_mut().map(|s| s.as_str()).collect();
    let out = run(&mut layerfs(home, &refs));
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    if out.status.success() {
        let parsed = json::parse(stdout.trim())
            .unwrap_or_else(|e| panic!("{words:?}: invalid JSON stdout ({e:?}): {stdout}"));
        return Ok(parsed);
    }
    if method == "store.doctor" && !stdout.trim().is_empty() {
        if let Ok(parsed) = json::parse(stdout.trim()) {
            if parsed.get("status").is_some() || parsed.get("ok").is_some() {
                return Ok(parsed);
            }
        }
    }
    let last_err = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with('{'))
        .and_then(|line| json::parse(line).ok());
    if let Some(err) = last_err {
        let code = err.get_text("error").unwrap_or("Refused").to_owned();
        let message = err.get_text("message").unwrap_or("").to_owned();
        return Err((code, message));
    }
    panic!(
        "{words:?} failed ({:?}): stdout={stdout:?} stderr={stderr:?}",
        out.status
    );
}

pub fn branch_heads(home: &Path, project: &str) -> Vec<(String, String)> {
    shared::branch_heads_with(home, project, &mut cli_call)
}

pub fn assert_settled_invariants(home: &Path, store: &str, expect: &SettledExpect<'_>) {
    shared::assert_settled_invariants_with(home, store, expect, &mut cli_call);
}
