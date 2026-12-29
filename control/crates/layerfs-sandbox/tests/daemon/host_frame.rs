//! The `sandbox.host` frame (layerfs-project#108): built from the typed
//! request in the order the untyped request had, read back to the same
//! request, and refused before any effect when it names no host operation.
use layerfs_home::json::{parse, print};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::deploy::Choice;
use layerfs_sandbox::record::WorkspaceScope;
use layerfs_sandbox::route::machine::{decode, encode, Call, Message, Op, Sent, OPS};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::record::project::ProjectRecord;

fn sent(call: Call, message: Message) -> Sent {
    Sent {
        call,
        message,
        sandbox: Some("t1".to_owned()),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        store_record: StoreRecord::from_record(
            "shop",
            parse(r#"{"name":"shop","url":"postgresql://u@h/d"}"#).unwrap(),
        ),
        project_record: ProjectRecord::from_record("shop", "api", SdkValue::Null),
        choice: Choice {
            image: None,
            platform: Some("docker".to_owned()),
            archive: None,
        },
        postgresql: None,
        reach_hint: None,
        others: Vec::new(),
        scope: None,
    }
}

#[test]
fn a_frame_keeps_the_untyped_request_s_fields_and_order() {
    let exec = Call::Exec {
        path: Some("/w/1".to_owned()),
        command: Some("ls".to_owned()),
        cwd: None,
        env: Vec::new(),
        stdin: None,
        exec_id: None,
        tag: None,
        caller: None,
    };
    assert_eq!(
        print(&encode(&sent(exec, Message::Null)).unwrap()),
        r#"{"op":"workspace.exec","store":"shop","project":"api","store_record":{"name":"shop","url":"postgresql://u@h/d"},"project_record":null,"deploy":{"backend":"local","platform":"docker"},"more":{"path":"/w/1","command":"ls","message":null,"sandbox":"t1"}}"#
    );
    let close = Call::Close {
        force: false,
        held: Some(vec!["/w/2".to_owned()]),
    };
    let frame = print(&encode(&sent(close, Message::Absent)).unwrap());
    assert!(
        frame.ends_with(r#""more":{"force":false,"held":["/w/2"],"sandbox":"t1"}}"#),
        "{frame}"
    );
    let commit = Call::Commit {
        attempt: None,
        path: Some("w".to_owned()),
        force: Some(true),
        expected: None,
        caller: None,
        detail: false,
    };
    let frame = print(&encode(&sent(commit, Message::Text("m".to_owned()))).unwrap());
    assert!(
        frame.ends_with(r#""more":{"path":"w","message":"m","force":true,"sandbox":"t1"}}"#),
        "{frame}"
    );
}

#[test]
fn an_identified_commit_cannot_silently_turn_into_an_anonymous_one() {
    let commit = Call::Commit {
        path: Some("w".to_owned()),
        attempt: Some(layerfs_history::CommitAttempt::from_bytes([0xaa; 16])),
        force: None,
        expected: None,
        caller: None,
        detail: true,
    };
    let frame = print(&encode(&sent(commit.clone(), Message::Null)).unwrap());
    assert!(frame.contains("workspace.commit_attempt"));
    assert_eq!(decode(&parse(&frame).unwrap()).unwrap().call, commit);
    for invalid in ["", "0", &"gg".repeat(16), &"a".repeat(33)] {
        let bad = frame.replace(&"aa".repeat(16), invalid);
        assert!(decode(&parse(&bad).unwrap()).is_err());
    }
    let old = frame.replace("workspace.commit_attempt", "workspace.commit");
    assert!(decode(&parse(&old).unwrap()).is_err());
}

#[test]
fn a_commit_frame_names_detail_only_when_asked() {
    let commit = |detail| Call::Commit {
        attempt: None,
        path: Some("w".to_owned()),
        force: None,
        expected: None,
        caller: None,
        detail,
    };
    let frame = print(&encode(&sent(commit(true), Message::Null)).unwrap());
    assert!(
        frame.ends_with(r#""more":{"path":"w","message":null,"detail":true,"sandbox":"t1"}}"#),
        "{frame}"
    );
    let read = decode(&parse(&frame).unwrap()).unwrap();
    assert_eq!(read.call, commit(true));
    // a frame from a caller that does not know the field commits untraced
    let plain = frame.replace(r#""detail":true,"#, "");
    assert_eq!(decode(&parse(&plain).unwrap()).unwrap().call, commit(false));
}

#[test]
fn a_mount_frame_names_writeback_only_when_asked() {
    let mount = |writeback| Call::Mount {
        branch: Some("dev".to_owned()),
        name: Some("w2".to_owned()),
        writeback,
        allow_other: false,
        workspaces: None,
        target: None,
        force: false,
        caller: None,
    };
    let frame = print(&encode(&sent(mount(false), Message::Absent)).unwrap());
    assert!(
        frame.ends_with(r#""more":{"branch":"dev","name":"w2","sandbox":"t1"}}"#),
        "{frame}"
    );
    let frame = print(&encode(&sent(mount(true), Message::Absent)).unwrap());
    assert!(
        frame.ends_with(r#""more":{"branch":"dev","name":"w2","writeback":true,"sandbox":"t1"}}"#),
        "{frame}"
    );
    let read = decode(&parse(&frame).unwrap()).unwrap();
    assert_eq!(read.call, mount(true));
    // a frame from a caller that does not know the field mounts without it
    let plain = frame.replace(r#""writeback":true,"#, "");
    assert_eq!(decode(&parse(&plain).unwrap()).unwrap().call, mount(false));
}

#[test]
fn a_mount_frame_names_allow_other_only_when_asked() {
    let mount = |allow_other| Call::Mount {
        branch: Some("dev".to_owned()),
        name: Some("w2".to_owned()),
        writeback: false,
        allow_other,
        workspaces: None,
        target: Some("/home/me/w2".to_owned()),
        force: false,
        caller: None,
    };
    let frame = print(&encode(&sent(mount(false), Message::Absent)).unwrap());
    assert!(!frame.contains("allow_other"), "{frame}");
    let frame = print(&encode(&sent(mount(true), Message::Absent)).unwrap());
    assert!(frame.contains(r#""allow_other":true"#), "{frame}");
    let read = decode(&parse(&frame).unwrap()).unwrap();
    assert_eq!(read.call, mount(true));
    // a frame from a caller that does not know the field mounts without it
    let plain = frame.replace(r#""allow_other":true,"#, "");
    assert_eq!(decode(&parse(&plain).unwrap()).unwrap().call, mount(false));
}

#[test]
fn a_frame_reads_back_to_its_request() {
    let calls = [
        // a worker's create carries the caller's machine and generation
        Call::Create {
            platform: None,
            place: Some(("box".to_owned(), "p1:aa11.sandbox:10:aa".to_owned())),
        },
        Call::Close {
            force: true,
            held: None,
        },
        Call::ListWorkspaces { path: None },
        Call::Capacity,
        Call::Mount {
            branch: Some("dev".to_owned()),
            name: Some("w2".to_owned()),
            writeback: true,
            allow_other: false,
            workspaces: Some(4),
            target: None,
            force: false,
            caller: None,
        },
        // a host mount at its `--path`, forced (one-root §3.4)
        Call::Mount {
            branch: Some("dev".to_owned()),
            name: Some("w3".to_owned()),
            writeback: false,
            allow_other: true,
            workspaces: Some(4),
            target: Some("/home/me/checkout".to_owned()),
            force: true,
            caller: Some("dsh_root".to_owned()),
        },
        Call::Exec {
            path: Some("/w".to_owned()),
            command: Some("true".to_owned()),
            cwd: Some("src".to_owned()),
            env: vec!["A=1".to_owned()],
            stdin: Some(b"in\n".to_vec()),
            exec_id: Some("e1".to_owned()),
            tag: Some("dsh:s1".to_owned()),
            caller: Some("dsh_root_task".to_owned()),
        },
        Call::ExecCancel {
            path: Some("w2".to_owned()),
            exec_id: Some("e1".to_owned()),
            grace_ms: Some(250),
        },
        Call::Commit {
            attempt: None,
            path: Some("/w".to_owned()),
            force: None,
            expected: Some("ab".repeat(33)),
            caller: Some("agent-a".to_owned()),
            detail: true,
        },
        Call::Unmount {
            path: Some("/w".to_owned()),
        },
        Call::Status {
            path: Some("w2".to_owned()),
            under: Some("src".to_owned()),
            after: Some("e1.6162".to_owned()),
            limit: Some(50),
        },
    ];
    // one of each operation and a host mount at its `--path`
    assert_eq!(calls.len(), OPS.len() + 1);
    for call in calls {
        let read = decode(&encode(&sent(call.clone(), Message::Absent)).unwrap()).unwrap();
        assert_eq!(read.call, call);
        assert_eq!(Op::parse(call.op().name()), Some(call.op()));
        assert_eq!(read.sandbox.as_deref(), Some("t1"));
        assert_eq!(read.message, Message::Absent);
        assert_eq!(read.choice.platform.as_deref(), Some("docker"));
        // the URL stays with the caller
        let record = print(read.store_record.to_record());
        assert_eq!(record, r#"{"name":"shop"}"#);
    }
}

#[test]
fn a_frame_naming_no_host_operation_is_refused() {
    let refusal = decode(&parse(r#"{"store":"shop"}"#).unwrap())
        .err()
        .unwrap();
    assert_eq!(
        (refusal.code.as_str(), refusal.message.as_str()),
        ("InvalidInput", "operation name")
    );
    let refusal = decode(&parse(r#"{"op":"store.call"}"#).unwrap())
        .err()
        .unwrap();
    assert_eq!(
        refusal.message,
        "the worker runs no Sandbox operation store.call"
    );
    // a message that is not text is kept, to be refused where it was
    let frame = parse(r#"{"op":"workspace.mount","more":{"message":3}}"#).unwrap();
    assert_eq!(decode(&frame).unwrap().message, Message::NotText);
}

#[test]
fn a_message_that_is_not_text_is_refused_before_it_is_sent() {
    let commit = Call::Commit {
        attempt: None,
        path: Some("w".to_owned()),
        force: None,
        expected: None,
        caller: None,
        detail: false,
    };
    let refusal = encode(&sent(commit, Message::NotText)).err().unwrap();
    assert_eq!(
        (refusal.code.as_str(), refusal.message.as_str()),
        ("InvalidInput", "message must be text")
    );
}

/// A PostgreSQL Store's selection travels after the deployment, with the
/// hint of a daemon that cannot reach it, and reads back as sent.
#[test]
fn a_frame_carries_the_postgresql_selection() {
    let mut with = sent(
        Call::Status {
            path: None,
            under: None,
            after: None,
            limit: None,
        },
        Message::Absent,
    );
    with.postgresql = Some(layerfs_store::admin::open::args::PgSelection {
        url: Some("postgresql://u:pw@h/d".to_owned()),
        schema: Some("layerfs".to_owned()),
        synchronous_commit: Some("off".to_owned()),
    });
    with.reach_hint = Some("h1".to_owned());
    let frame = encode(&with).unwrap();
    assert!(print(&frame).contains(
        r#""deploy":{"backend":"local","platform":"docker"},"postgresql":{"url":"postgresql://u:pw@h/d","schema":"layerfs","synchronousCommit":"off"},"reach_hint":"h1","more":{"sandbox":"t1"}}"#
    ));
    let back = decode(&frame).unwrap();
    assert_eq!(back.reach_hint.as_deref(), Some("h1"));
    let back = back.postgresql.unwrap();
    assert_eq!(
        print(&back.encode()),
        print(&frame.get("postgresql").cloned().unwrap())
    );
}

/// The wire keeps both peers of one build working after the optional
/// `machine` field left the frame: an older host's frame (machine before the
/// hint, or machine alone) still decodes, its hint is read and the machine
/// field is ignored; a newer frame carries no machine, which an older worker
/// reads as `None` (`frame.get_text("machine")`).
#[test]
fn an_older_host_frame_with_a_machine_field_still_decodes() {
    let mut with = sent(
        Call::Status {
            path: None,
            under: None,
            after: None,
            limit: None,
        },
        Message::Absent,
    );
    with.postgresql = Some(layerfs_store::admin::open::args::PgSelection {
        url: Some("postgresql://u:pw@h/d".to_owned()),
        schema: Some("layerfs".to_owned()),
        synchronous_commit: Some("off".to_owned()),
    });
    with.reach_hint = Some("h1".to_owned());
    let frame = print(&encode(&with).unwrap());
    // what an earlier host wrote: the machine, then the hint (and a frame with
    // the machine alone)
    let with_both = frame.replacen(
        r#""reach_hint":"h1""#,
        r#""machine":"m1","reach_hint":"h1""#,
        1,
    );
    let decoded = decode(&parse(&with_both).unwrap()).unwrap();
    assert_eq!(decoded.reach_hint.as_deref(), Some("h1"));
    assert_eq!(
        decoded.postgresql.unwrap().url.as_deref(),
        Some("postgresql://u:pw@h/d")
    );
    let machine_only = frame.replacen(r#""reach_hint":"h1""#, r#""machine":"m1""#, 1);
    let decoded = decode(&parse(&machine_only).unwrap()).unwrap();
    assert_eq!(decoded.reach_hint, None);
    assert_eq!(
        decoded.postgresql.unwrap().url.as_deref(),
        Some("postgresql://u:pw@h/d")
    );
}

fn scope(namespace: Option<&str>) -> WorkspaceScope {
    WorkspaceScope {
        project: "shop/api".to_owned(),
        namespace: namespace.map(str::to_owned),
    }
}

/// A folder scope travels as one text, with its namespace when it has one,
/// and reads back as sent. A frame whose scope cannot be read is refused,
/// never run unchecked.
#[test]
fn a_frame_carries_the_scope() {
    let status = Call::Status {
        path: Some("w".to_owned()),
        under: None,
        after: None,
        limit: None,
    };
    for (namespace, text) in [(None, "shop/api"), (Some("a.b"), "shop/api/a.b")] {
        let mut scoped = sent(status.clone(), Message::Absent);
        scoped.scope = Some(scope(namespace));
        let frame = encode(&scoped).unwrap();
        assert_eq!(frame.get_text("scope"), Some(text));
        assert_eq!(decode(&frame).unwrap().scope, Some(scope(namespace)));
    }
    let plain = encode(&sent(status, Message::Absent)).unwrap();
    assert_eq!(plain.get("scope"), None);
    assert_eq!(decode(&plain).unwrap().scope, None);
    for unread in [r#""api""#, r#""""#, "null", r#"{"project":"shop/api"}"#] {
        let frame = format!(r#"{{"op":"workspace.commit","scope":{unread},"more":{{}}}}"#);
        let refusal = decode(&parse(&frame).unwrap()).err().unwrap();
        assert_eq!(refusal.code, "InvalidInput", "{unread}");
    }
}

/// Whether the worker's runner ran ([`a_worker_refuses_a_scoped_call_outside_its_scope`]).
static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn runner(
    _: layerfs_sandbox::route::machine::Host,
    _: Call,
) -> layerfs_home::reply::outcome::Outcome {
    RAN.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(SdkValue::Null)
}

/// Records layout 4, D4: a folder-scoped call on a Workspace of a Sandbox
/// on a worker machine carries the scope's project and Branch namespace
/// (`scope`), and the worker, which keeps that Workspace's record, refuses
/// one of another project, one on a Branch outside the namespace, or one
/// with no record, before any effect.
#[test]
fn a_worker_refuses_a_scoped_call_outside_its_scope() {
    use layerfs_sandbox::route::machine::send::in_worker;
    let root = std::env::temp_dir().join(format!("lfs-scope-worker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    layerfs_home::disk::open(&root).unwrap();
    let name = layerfs_home::names::SandboxName::parse("t1").unwrap();
    let records = layerfs_home::disk::paths::sandbox_dir(&root, &name).join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    for (n, workspace, project, branch) in [
        (1u8, "w", "api", "agent.main"),
        (2, "o", "other", "agent.main"),
        (3, "other", "api", "other"),
        (4, "main", "api", "main"),
        (5, "prefix", "api", "agentx.main"),
        (6, "bare", "api", "agent"),
    ] {
        let id = format!("{n:064x}");
        layerfs_sandbox::record::WorkspaceRecord::mounted(
            id.clone(),
            Some(workspace),
            (project, "shop"),
            (branch, &format!("/w/{n}")),
            i64::from(n),
        )
        .write(&records.join(format!("{id}.json")))
        .unwrap();
    }
    // `n` is recorded with no Branch
    let id = format!("{:064x}", 7);
    std::fs::write(
        records.join(format!("{id}.json")),
        format!(r#"{{"v":1,"id":"{id}","name":"n","project":"api","store":"shop","path":"/w/7"}}"#),
    )
    .unwrap();
    let status = |path: &str| Call::Status {
        path: Some(path.to_owned()),
        under: None,
        after: None,
        limit: None,
    };
    // every operation a scoped call on a Workspace sends
    let operations = |path: &str| {
        let path = Some(path.to_owned());
        [
            Call::Exec {
                path: path.clone(),
                command: Some("true".to_owned()),
                cwd: None,
                env: Vec::new(),
                stdin: None,
                exec_id: None,
                tag: None,
                caller: None,
            },
            Call::ExecCancel {
                path: path.clone(),
                exec_id: None,
                grace_ms: None,
            },
            Call::Commit {
                attempt: None,
                path: path.clone(),
                force: None,
                expected: None,
                caller: None,
                detail: false,
            },
            Call::Unmount { path: path.clone() },
            Call::Status {
                path,
                under: None,
                after: None,
                limit: None,
            },
        ]
    };
    let mut none = |_| {};
    let outside = [
        (None, "o"),
        (None, "unrecorded"),
        (Some("agent"), "o"),
        (Some("agent"), "unrecorded"),
        (Some("agent"), "other"),
        (Some("agent"), "main"),
        (Some("agent"), "prefix"),
        (Some("agent"), "bare"),
        (Some("agent"), "n"),
        (Some("agent"), "/w/3"),
    ];
    for (namespace, workspace) in outside {
        for call in operations(workspace) {
            let op = call.op().name();
            let mut asked = sent(call, Message::Absent);
            asked.scope = Some(scope(namespace));
            let refused = in_worker(&root, asked, &mut none, runner).unwrap_err();
            assert_eq!(
                (refused.code.as_str(), refused.message.as_str()),
                ("InvalidInput", "out of scope: workspace"),
                "{op} {workspace} {namespace:?}"
            );
            assert!(
                !RAN.load(std::sync::atomic::Ordering::SeqCst),
                "{op} {workspace} ran"
            );
        }
    }
    // nothing was written: no Store or project record on this side
    assert!(!layerfs_home::disk::paths::store_record(&root, "shop").exists());
    // the scope's own Workspace passes the check (this bare side then
    // refuses the sent Store record, which names no binding); with no
    // namespace any Branch of the project does
    for (namespace, workspace) in [
        (Some("agent"), "w"),
        (None, "w"),
        (None, "other"),
        (None, "n"),
    ] {
        let mut ours = sent(status(workspace), Message::Absent);
        ours.scope = Some(scope(namespace));
        let ran = in_worker(&root, ours, &mut none, runner);
        assert!(
            ran.as_ref()
                .is_err_and(|r| r.message != "out of scope: workspace"),
            "{workspace} {namespace:?}: {ran:?}"
        );
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn legacy_machine_unmount_does_not_authorize_destruction() {
    use layerfs_sandbox::route::machine::Op;
    assert_eq!(Op::parse("workspace.unmount"), None);
    assert_eq!(Op::parse("workspace.destroy"), Some(Op::Unmount));
}
