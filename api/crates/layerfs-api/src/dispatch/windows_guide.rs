//! Help for the Windows controller surface only. Public examples never carry
//! a key, a private share name, or a Sandbox that this build cannot inspect.

/// Describe one of the two available families.
pub fn family(family: &str) -> Option<&'static str> {
    Some(match family {
        "store" => "private SQLite Stores on this Windows host",
        "project" => "empty projects in a native Windows Store",
        "branch" => "fork a task Branch in a native project",
        "home" => "create or inspect this computer's LayerFS home",
        "workspace" => "control native Windows UNC exports of a provisioned daemon",
        _ => return None,
    })
}

/// Describe an argument or flag in the Windows table.
pub fn arg(call: &str, name: &str) -> Option<&'static str> {
    Some(match (call, name) {
        ("store.create", "name") => "name for a new local NTFS Store",
        ("project.init" | "branch.fork", "project") => {
            "a local project written as <store>/<project>"
        }
        ("project.init", "folder") => "absolute path of an empty directory on the Store drive",
        ("project.init", "timeout") => "time limit in milliseconds, default 3600000",
        ("branch.fork", "name") => "name of the new task Branch",
        ("branch.fork", "from") => "source Branch or Commit, default main",
        ("branch.fork", "at") => "a Commit in the source history",
        ("workspace.mount", "project") => {
            "the controller's Store alias and the project in it, <store>/<project>"
        }
        ("workspace.mount", "branch") => "a task Branch such as work, separate from main",
        ("workspace.mount", "host") => "serve on this Windows host over loopback NFS",
        ("workspace.mount", "writable") => "allow changes in the new export",
        ("workspace.status", "observe_unc") => {
            "count UMNT replies for this export without draining it"
        }
        ("workspace.unmount", "confirm_unc_closed") => {
            "drain the export only after flushing writers, closing clients and verifying delivery"
        }
        ("workspace.commit", "message") => "the Commit message",
        ("workspace.rename", "relative") => {
            "ASCII path relative to this mount or absolute on its verified DOS alias"
        }
        ("workspace.rename", "new_name") => {
            "a free ASCII name or a path in the same directory using the same root"
        }
        (_, "controller") => "read the private controller JSON only from stdin, once per call",
        (_, "workspace") => "the exact host:<id> returned by this mount",
        _ => return None,
    })
}

/// Examples assume a trusted controller owns stdin and captures stdout.
pub fn example(call: &str) -> Option<&'static str> {
    Some(match call {
        "store.create" => "layerfs store create shop --caller example",
        "project.init" => r"layerfs project init shop/web D:\empty --caller example",
        "branch.fork" => "layerfs branch fork shop/web work --caller example",
        "home.init" => "layerfs home init --caller example",
        "home.get" => "layerfs home get --caller example",
        "workspace.mount" => {
            concat!(
                "layerfs workspace mount shop/web work --host ",
                "--controller-stdin --detail --json --caller example"
            )
        }
        "workspace.status" => {
            "layerfs workspace status $ws --controller-stdin --json --caller example"
        }
        "workspace.rename" => {
            concat!(
                "layerfs workspace rename $ws stage\\note stage\\receipt.txt ",
                "--controller-stdin --json --caller example"
            )
        }
        "workspace.commit" => {
            "layerfs workspace commit $ws --controller-stdin --json --caller example"
        }
        "workspace.unmount" => {
            "layerfs workspace unmount $ws --controller-stdin --json --caller example"
        }
        _ => return None,
    })
}
