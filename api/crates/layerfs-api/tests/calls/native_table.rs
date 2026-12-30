//! The Windows CLI and Rust API share this direct, local call surface.
//! Test the registered argument order, data entry points and effects here.
//! The separate source fixture checks the family layout and help order.
use super::{code, map, t};
use layerfs_api::{find, Kind, Redact};
use layerfs_protocol::sdk::SdkValue;

// Name, positional arguments and options, in help order.
pub(crate) const ROWS: &[(&str, &[&str], &[&str])] = &[
    ("home.init", &[], &[]),
    ("home.get", &[], &[]),
    ("project.init", &["project", "folder"], &["timeout"]),
    ("branch.fork", &["project", "name", "from"], &["at"]),
    ("commit.get", &["project", "commit"], &["branch", "attempt"]),
    (
        "workspace.mount",
        &["project", "branch"],
        &["host", "writable", "controller"],
    ),
    (
        "workspace.rename",
        &["workspace", "relative", "new_name"],
        &["controller"],
    ),
    (
        "workspace.commit",
        &["workspace"],
        &["message", "attempt", "controller", "flush_files"],
    ),
    (
        "workspace.unmount",
        &["workspace"],
        &["confirm_unc_closed", "controller"],
    ),
    (
        "workspace.status",
        &["workspace"],
        &["observe_unc", "controller"],
    ),
    ("store.create", &["name"], &[]),
];

#[test]
fn each_call_declares_its_arguments_and_effects() {
    let entries = layerfs_api::calls();
    assert_eq!(entries.len(), ROWS.len());
    for (entry, &(name, args, opts)) in entries.iter().zip(ROWS) {
        assert_eq!(entry.name(), name);
        assert_eq!(entry.paging, layerfs_api::Paging::None, "{name}");
        assert_eq!(entry.quiet, name == "home.get", "{name}");
        assert_eq!(
            entry.args.iter().map(|a| a.name).collect::<Vec<_>>(),
            args,
            "{name}"
        );
        assert_eq!(
            entry.options.iter().map(|a| a.name).collect::<Vec<_>>(),
            opts,
            "{name}"
        );
        assert!(entry.form.is_some(), "{name}");
        assert!(entry.with.is_empty(), "{name}");
        assert!(!entry.help.is_empty(), "{name}");
        assert_eq!(
            entry.writes,
            !matches!(name, "home.get" | "commit.get" | "workspace.status"),
            "{name}"
        );
    }
}

#[test]
fn direct_calls_never_require_a_worker_or_stop_token() {
    for entry in layerfs_api::calls() {
        let name = entry.name();
        assert!(!entry.host_route(), "{name}");
        assert!(!entry.handles_stop(), "{name}");
        assert!(!layerfs_api::is_stoppable(&name), "{name}");
        assert!(!layerfs_api::is_cancellable(&name), "{name}");
    }
}

#[test]
fn controller_and_writer_list_are_stdin_only() {
    let mut flags = 0;
    for entry in layerfs_api::calls() {
        for opt in entry.options {
            let flag = match opt.name {
                "controller" => "--controller-stdin",
                "flush_files" => "--flush-files-stdin",
                _ => continue,
            };
            assert_eq!(entry.family, "workspace");
            assert_eq!(opt.shell, Some(flag));
            assert_eq!(opt.kind, Kind::Text);
            assert_eq!(opt.redact, Redact::Bytes);
            flags += 1;
        }
    }
    assert_eq!(flags, 6);
}

fn no_call(name: &str) {
    assert!(find(name).is_none(), "{name}");
    assert_eq!(
        code(name, SdkValue::Null),
        format!("InvalidInput: no call named `{name}`")
    );
}

#[test]
fn local_store_has_no_upgrade_or_transfer_surface() {
    for name in [
        "store.move",
        "store.compact",
        "store.upgrade",
        "store.get",
        "store.list",
        "store.repair_mount_holders",
    ] {
        no_call(name);
    }
}

#[test]
fn only_explicit_native_calls_can_be_routed() {
    for name in [
        "machine.create",
        "sandbox.create",
        "file.write",
        "backup.create",
        "workspace.exec",
        "workspace.changes",
        "project.doctor",
        "branch.publish",
        "commit.list",
        "commit.diff",
    ] {
        no_call(name);
    }
}

#[test]
fn status_has_no_change_filter_or_client_shutdown() {
    let id = format!("host:{}", "11".repeat(32));
    for (key, value) in [
        ("path", t("src")),
        ("confirm_unc_closed", SdkValue::Bool(true)),
    ] {
        assert_eq!(
            code(
                "workspace.status",
                map(&[("workspace", t(&id)), (key, value)])
            ),
            format!("InvalidInput: workspace.status: unknown argument `{key}`")
        );
    }
    assert_eq!(
        code(
            "workspace.unmount",
            map(&[("workspace", t(&id)), ("observe_unc", SdkValue::Bool(true))])
        ),
        "InvalidInput: workspace.unmount: unknown argument `observe_unc`"
    );
}

#[test]
fn mount_demands_a_host_and_never_selects_a_sandbox() {
    let mount = find("workspace.mount").unwrap();
    assert_eq!(
        mount
            .options
            .iter()
            .filter(|a| a.required)
            .map(|a| a.name)
            .collect::<Vec<_>>(),
        ["host"]
    );
    let answer = code(
        "workspace.mount",
        map(&[
            ("project", t("shop/web")),
            ("branch", t("work")),
            ("sandbox", t("box")),
        ]),
    );
    assert_eq!(
        answer,
        "InvalidInput: workspace.mount: unknown argument `sandbox`"
    );
}

#[test]
fn workspace_answers_keep_keys_and_loss_evidence_private() {
    for call in layerfs_api::calls()
        .into_iter()
        .filter(|c| c.family == "workspace")
    {
        let form = call.form.unwrap();
        let short = || form.always.iter().chain(form.sometimes);
        for name in [
            "controller",
            "client",
            "server",
            "instance",
            "registration",
            "nfs_port",
            "guard",
            "operation",
        ] {
            assert!(!form.long.contains(&name));
            assert!(!short().any(|k| *k == name));
        }
        for name in ["path", "port"] {
            assert_eq!(form.long.contains(&name), call.call == "mount");
            assert!(!short().any(|k| *k == name));
        }
    }
}

#[test]
fn global_options_are_checked_against_the_native_form() {
    assert_eq!(
        code("home.get", map(&[("detail", t("no"))])),
        "InvalidInput: home.get: `detail` must be true or false"
    );
    assert_eq!(
        code("home.get", map(&[("with", t("live"))])),
        "InvalidInput: home.get: `with` names `live`, and this call takes no section"
    );
    let detail = code(
        "home.get",
        map(&[
            ("detail", SdkValue::Bool(true)),
            ("with", SdkValue::List(vec![])),
        ]),
    );
    assert!(detail.starts_with("ok "), "{detail}");
}

#[test]
fn rename_arguments_do_not_record_the_old_or_new_name() {
    let entry = find("workspace.rename").unwrap();
    assert_eq!(entry.arg("relative").unwrap().redact, Redact::Path);
    assert_eq!(entry.arg("new_name").unwrap().redact, Redact::Bytes);
}

#[test]
fn lost_mount_custody_is_never_an_input_option() {
    for name in [
        "workspace.unmount",
        "workspace.status",
        "workspace.commit",
        "workspace.rename",
    ] {
        let entry = find(name).unwrap();
        for secret in [
            "registration",
            "operation",
            "instance",
            "guard",
            "nfs_port",
            "pid",
        ] {
            assert!(entry.arg(secret).is_none(), "{name}.{secret}");
        }
    }
    let id = format!("host:{}", "11".repeat(32));
    assert_eq!(
        code(
            "workspace.unmount",
            map(&[("workspace", t(&id)), ("registration", t("forged"))])
        ),
        "InvalidInput: workspace.unmount: unknown argument `registration`"
    );
}

#[test]
fn lookup_by_attempt_and_commit_are_optional_independent_inputs() {
    let entry = find("commit.get").unwrap();
    assert!(entry.arg("commit").unwrap().optional);
    assert!(!entry.arg("attempt").unwrap().required);
    assert_eq!(entry.arg("attempt").unwrap().kind, Kind::Name);
    let publish = find("workspace.commit").unwrap();
    assert_eq!(publish.arg("attempt").unwrap().kind, Kind::Name);
    for name in ["commit", "attempt", "timings"] {
        assert!(publish.form.unwrap().long.contains(&name), "{name}");
    }
    let form = publish.form.unwrap();
    for name in ["attempt", "timings"] {
        assert!(!form.always.contains(&name));
        assert!(!form.sometimes.contains(&name));
    }
}
