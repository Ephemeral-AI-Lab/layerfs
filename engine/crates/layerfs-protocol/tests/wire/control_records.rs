//! Bounded public control records preserve exact identities and failure knowledge.
use layerfs_content::ObjectId;
use layerfs_history::{
    error::MovedState, BranchId, BranchRecord, BranchSnapshot, CommitId, CommitMeta, CommitOutcome,
    CommitRecord, CommitVia, HistoryName, LayerId, LayerStackId, WorkspaceId,
};
use layerfs_protocol::daemon::*;
fn binding() -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"control root");
    BranchSnapshot {
        branch: BranchRecord {
            forked_from: None,
            id: BranchId::from_authority([1; 16]),
            stack: LayerStackId::from_authority([2; 16]),
            name: HistoryName::new("main").unwrap(),
            base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
            head_commit: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
        },
        head_root: Some(root),
        base_root: root,
        effective_root: root,
        scope: ObjectId::for_bytes(b"scope"),
        profile: layerfs_content::filesystem::profile_id(),
    }
}
fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}
fn record() -> CommitRecord {
    let value = binding();
    CommitRecord {
        id: value.branch.head_commit.unwrap(),
        stack: value.branch.stack,
        root: value.effective_root,
        parent: None,
        base_layer: value.branch.base_layer,
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Workspace),
    }
}

#[test]
fn file_commit_keeps_the_total_before_cutting_its_decisions_by_bytes() {
    use layerfs_protocol::sdk::{commit_value, SdkValue};

    let mut record = record();
    record.meta.via = CommitVia::Files;
    record.meta.lww = (0..80)
        .map(|i| layerfs_content::merge::LwwDecision {
            path: format!("/generated/{i}/{}", "a".repeat(180)),
            kept_ours: true,
            deleted: false,
            rule: "generated/".into(),
        })
        .collect();
    let value = commit_value(&record, Some("dev"));
    let Some(SdkValue::List(rows)) = value.get("lww") else {
        panic!("missing decisions");
    };
    assert!(rows.len() < 20);
    assert!(value.get_bool("lwwTruncated"));
    assert_eq!(value.get_int("overwrittenCount"), Some(80));

    record.meta.lww_truncated = true;
    assert_eq!(
        commit_value(&record, None).get_int("overwrittenCount"),
        None
    );
}

#[test]
fn file_commit_counts_even_a_first_decision_too_large_for_the_window() {
    use layerfs_protocol::sdk::{commit_value, SdkValue};

    // One leading slash, a multi-byte name, a three-byte rule and 96 bytes of overhead.
    let mut record = record();
    record.meta.via = CommitVia::Files;
    record.meta.lww.push(layerfs_content::merge::LwwDecision {
        path: format!("/{}", "界".repeat(1332)),
        kept_ours: false,
        deleted: false,
        rule: "gen".into(),
    });
    let exact = commit_value(&record, None);
    assert!(!exact.get_bool("lwwTruncated"));
    assert_eq!(exact.get("overwrittenCount"), None);
    assert!(matches!(exact.get("lww"), Some(SdkValue::List(rows)) if rows.len() == 1));

    record.meta.lww[0].path.push('a');
    let cut = commit_value(&record, None);
    assert!(cut.get_bool("lwwTruncated"));
    assert_eq!(cut.get("lww"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(cut.get_int("overwrittenCount"), Some(1));
}

#[test]
fn commands_are_bounded_exact_and_reject_every_truncated_prefix() {
    let binding = binding();
    let token = token();
    let commands = [
        Request::Mount {
            workspace: token.workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(binding.branch.id),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: MountOptions::default(),
        },
        // #64: names travel as given, an invalid one too
        Request::Mount {
            workspace: token.workspace,
            target: layerfs_protocol::daemon::BindTarget::Named {
                project: "project".into(),
                branch: "Not A Name".into(),
            },
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: MountOptions {
                writeback: false,
                name: Some("feature-login".into()),
                target: None,
                allow_other: false,
            },
        },
        // #G4: a mount that knows where it runs travels with both names,
        // and the Sandbox generation its record named
        Request::Mount {
            workspace: token.workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(binding.branch.id),
            place: MountPlace::new(Some("sbx-1"), Some("docker"))
                .with_generation(Some("p1:sandbox:10:aa"))
                .with_machine_incarnation(Some("p1:worker:10:cc")),
            options: MountOptions {
                writeback: true,
                name: Some("feature-login".into()),
                target: None,
                allow_other: false,
            },
        },
        // host mode `--path` and `--allow-other` (#1207) travel on Request::Mount
        Request::Mount {
            workspace: token.workspace,
            target: layerfs_protocol::daemon::BindTarget::Named {
                project: "project".into(),
                branch: "work".into(),
            },
            place: MountPlace::new(None, Some("machine-1")),
            options: MountOptions {
                writeback: true,
                name: Some("feature-login".into()),
                target: Some("/home/agent/work tree".into()),
                allow_other: true,
            },
        },
        Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: Some("agent".into()),
                expected: None,
            },
            None,
        ),
        Request::Commit(
            CommitControl {
                caller: Some("builder".into()),
                token,
                force: true,
                message: Some("agent".into()),
                expected: None,
            },
            Some(layerfs_history::CommitAttempt::from_bytes([0x3b; 16])),
        ),
        Request::Status(token),
        Request::RevokeForUnmount(token),
        Request::Drain(token),
    ];
    for (index, request) in commands.into_iter().enumerate() {
        let call = Call {
            id: index as u64 + 1,
            request,
        };
        let bytes = call.encode().unwrap();
        assert_eq!(Call::decode(&bytes).unwrap(), call);
        assert!(bytes.len() < 8192);
        for end in 0..bytes.len() {
            assert!(Call::decode(&bytes[..end]).is_err());
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(Call::decode(&extra).is_err());
    }
    assert!(Call {
        id: 1,
        request: Request::Status(WorkspaceToken {
            namespace: 0,
            ..token
        })
    }
    .encode()
    .is_err());
    // a named attach's folder is one plain Workspace name (#846)
    for name in [
        "",
        ".",
        "..",
        ".appledouble",
        "a/b",
        "Agent",
        "-a",
        "a-",
        &"a".repeat(64),
    ] {
        for writeback in [false, true] {
            let call = Call {
                id: 1,
                request: Request::Mount {
                    workspace: token.workspace,
                    target: BindTarget::Id(binding.branch.id),
                    place: MountPlace::default(),
                    options: MountOptions {
                        writeback,
                        name: Some(name.into()),
                        target: None,
                        allow_other: false,
                    },
                },
            };
            assert!(call.encode().is_err(), "{name:?}");
        }
    }
    assert_eq!(checked_mount_name("a.b_c-1"), Ok("a.b_c-1"));
    // an explicit target is one absolute plain path, not the root
    for target in ["", "/", "relative/dir", "/a/../b", "/a/./b", "/a\0b"]
        .into_iter()
        .map(str::to_owned)
        .chain([format!("/{}", "a".repeat(MOUNT_DIRECTORY_LIMIT))])
    {
        let call = Call {
            id: 1,
            request: Request::Mount {
                workspace: token.workspace,
                target: BindTarget::Id(binding.branch.id),
                place: MountPlace::default(),
                options: MountOptions {
                    writeback: false,
                    name: None,
                    target: Some(target.clone()),
                    allow_other: false,
                },
            },
        };
        assert!(call.encode().is_err(), "{target:?}");
    }
    assert_eq!(checked_mount_target("/a/b"), Ok("/a/b"));
}
/// Every mount is one record kind (33): a flags byte after the place says
/// which of writeback, a name, a target and `allow_other` it carries, and
/// retired kinds 1, 9, 18, 22..=25 and 31 are refused (#546).
#[test]
fn every_mount_is_one_record_whose_flags_name_its_options() {
    let workspace = WorkspaceId::from_authority([5; 32]).unwrap();
    let branch = BranchId::from_authority([6; 16]);
    let mount = |target: Option<String>, allow_other: bool| {
        Call {
            id: 7,
            request: Request::Mount {
                workspace,
                target: BindTarget::Id(branch),
                place: MountPlace::default(),
                options: MountOptions {
                    writeback: true,
                    name: None,
                    target,
                    allow_other,
                },
            },
        }
        .encode()
        .unwrap()
    };
    let plain = |target: Option<String>| mount(target, false);
    let without = plain(None);
    let with = plain(Some("/mnt/work".into()));
    let kind = 5 + 8;
    let flags = kind + 1 + 32 + 1 + 17 + 1;
    assert_eq!((without[kind], with[kind]), (33, 33));
    assert_eq!(without[flags], 0b0001);
    assert_eq!(with[flags], 0b0101);
    assert_eq!(with[..flags], without[..flags]);
    assert_eq!(without.len(), flags + 1);
    let shared = mount(None, true);
    let shared_at = mount(Some("/mnt/work".into()), true);
    assert_eq!(shared[flags], 0b1001);
    assert_eq!(shared_at[flags], 0b1101);
    assert_eq!(shared[..flags], without[..flags]);
    assert_eq!(shared_at[flags + 1..], with[flags + 1..]);
    for (bytes, target) in [(&shared, None), (&shared_at, Some("/mnt/work"))] {
        match Call::decode(bytes).unwrap().request {
            Request::Mount { options, .. } => {
                assert!(options.allow_other);
                assert_eq!(options.target.as_deref(), target);
            }
            other => panic!("{other:?}"),
        }
    }
    let mut unknown = without.clone();
    unknown[flags] |= 0b1_0000;
    assert_eq!(Call::decode(&unknown).unwrap_err().0, "mount flags");
    for retired in [1, 9, 18, 22, 23, 24, 25, 31] {
        let mut old = without.clone();
        old[kind] = retired;
        assert_eq!(Call::decode(&old).unwrap_err().0, "control operation");
    }
}
#[test]
fn replies_preserve_scoped_status_conflict_and_known_publication() {
    let binding = binding();
    let token = token();
    let outcome = CommitOutcome::Committed {
        record: Box::new(record()),
        displaced: None,
    };
    let replies = [
        Reply::Mounted {
            token,
            binding: binding.clone(),
            ready: None,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: None,
            folded: false,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: None,
            folded: true,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: Some(Box::new(layerfs_protocol::daemon::MergedCommit {
                from: None,
                head: binding.branch.head_commit,
                lww: Vec::new(),
            })),
            folded: true,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: Some(Box::new(layerfs_protocol::daemon::MergedCommit {
                from: binding.branch.head_commit,
                head: None,
                lww: Vec::new(),
            })),
            folded: false,
        },
        Reply::Status(Box::new(WorkspaceStatus {
            token,
            binding: binding.clone(),
            activity: Activity::LocalFailure,
            published: Some(outcome.clone()),
            local: Some(LocalObservation {
                base_root: binding.effective_root.to_bytes(),
                dirty_inodes: 11,
                dirty_directory_entries: 2,
            }),
            broken: Some("database disk image is malformed".into()),
            kernel: None,
        })),
        Reply::Unmounted(token, layerfs_protocol::daemon::CommitKnowledge::Absent),
        Reply::Unmounted(token, CommitKnowledge::Unknown),
        Reply::Unmounted(token, CommitKnowledge::Published(Box::new(outcome.clone()))),
        Reply::Drained(token),
        Reply::Refused(ControlRefusal {
            code: ControlCode::HeadMoved,
            phase: "Commit Publish".into(),
            moved: Some(MovedState {
                expected_head: None,
                actual_head: binding.branch.head_commit,
                expected_base: binding.branch.base_layer,
                actual_base: binding.branch.base_layer,
            }),
            published: None,
            detail: "original deciding conflict".into(),
        }),
        Reply::Refused(ControlRefusal {
            code: ControlCode::Unknown,
            phase: "Commit Install".into(),
            moved: None,
            published: Some(outcome),
            detail: "known history, uncertain local completion".into(),
        }),
    ];
    let replies = replies.into_iter().chain(duplex_replies(&binding, token));
    for (index, reply) in replies.enumerate() {
        let answer = Answer {
            id: index as u64 + 1,
            reply,
        };
        let bytes = answer.encode().unwrap();
        assert!(bytes.len() <= 8192);
        assert_eq!(Answer::decode(&bytes).unwrap(), answer);
        if matches!(answer.reply, Reply::ForceUnmounted(_)) {
            // Header, reply tag, workspace id, namespace and abort disposition.
            let abort = 13 + 1 + 32 + 8;
            assert_eq!(bytes[abort], AbortDisposition::Written as u8);
            // The retired detach disposition byte is not accepted before commit knowledge.
            let mut legacy = bytes.clone();
            legacy.insert(abort + 1, 2);
            assert!(Answer::decode(&legacy).is_err());
        }
        for end in 0..bytes.len() {
            assert!(Answer::decode(&bytes[..end]).is_err());
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(Answer::decode(&extra).is_err());
    }
}
fn duplex_replies(binding: &BranchSnapshot, token: WorkspaceToken) -> Vec<Reply> {
    let ready = ReadyMount {
        token,
        directory: "/mnt/layerfs/".to_owned() + &"d".repeat(MOUNT_DIRECTORY_LIMIT - 13),
        receipt: MountReceipt {
            route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
            mount: u64::MAX,
            root: 7,
            mount_id: 911,
            device_major: 0,
            device_minor: 64,
            abi_major: 7,
            abi_minor: 41,
            offered: u64::MAX - 1,
            selected: (1 << 22) | 1,
            max_write: 131072,
            max_readahead: 131072,
            max_background: 1,
            congestion_threshold: 1,
            page_size: 4096,
            loops: 2,
            abort_bound: true,
        },
    };
    let status = |activity, kernel| WorkspaceStatus {
        token,
        binding: binding.clone(),
        activity,
        published: None,
        local: None,
        broken: None,
        kernel,
    };
    let kernel = |mounted, ready, detached| MountStatus {
        mounted,
        ready,
        detached,
    };
    vec![
        Reply::Mounted {
            token,
            binding: binding.clone(),
            ready: Some(Box::new(ready.clone())),
        },
        Reply::ForceUnmounted(Box::new(ForceUnmounted {
            token,
            abort: AbortDisposition::Written,
            commit: CommitKnowledge::Absent,
            cleanup: ForcedCleanup::Held,
        })),
        Reply::Status(Box::new(status(
            Activity::Attaching,
            Some(kernel(false, None, false)),
        ))),
        Reply::Status(Box::new(status(
            Activity::Idle,
            Some(kernel(true, Some(ready.clone()), false)),
        ))),
        Reply::Status(Box::new(status(Activity::Idle, None))),
        Reply::Status(Box::new(status(
            Activity::Closing,
            Some(kernel(false, Some(ready), true)),
        ))),
    ]
}
#[test]
fn duplex_block_is_additive_and_bounded_fields_are_refused_before_send() {
    let binding = binding();
    let token = token();
    let plain = WorkspaceStatus {
        token,
        binding: binding.clone(),
        activity: Activity::Idle,
        published: None,
        local: Some(LocalObservation {
            base_root: binding.effective_root.to_bytes(),
            dirty_inodes: 0,
            dirty_directory_entries: 0,
        }),
        broken: None,
        kernel: None,
    };
    let original = Answer {
        id: 9,
        reply: Reply::Status(Box::new(plain.clone())),
    }
    .encode()
    .unwrap();
    let mut extended = plain;
    extended.kernel = Some(MountStatus {
        mounted: false,
        ready: None,
        detached: false,
    });
    let additive = Answer {
        id: 9,
        reply: Reply::Status(Box::new(extended)),
    }
    .encode()
    .unwrap();
    // One tag (3): the mount block follows its presence byte, so the record
    // without one is not a decodable prefix of the record with one.
    // Five magic bytes and the eight-byte correlation precede the reply tag.
    let tag = 13;
    // Stale peers cannot reinterpret a retired reply as a live result.
    for retired in [11, 12, 13, 15] {
        let mut old = original.clone();
        old[tag] = retired;
        assert_eq!(Answer::decode(&old).unwrap_err().0, "control reply");
    }
    let mut old = additive.clone();
    old[original.len()] = 1;
    let Reply::Status(value) = Answer::decode(&old).unwrap().reply else {
        panic!("status")
    };
    let mount = value.kernel.unwrap();
    assert!(mount.mounted);
    assert!(!mount.detached, "mounted alone never proves detach");
    // The retired phase tags (2 to 7) are not a boolean.
    for retired in [2, 3, 4, 5, 6, 7] {
        old[original.len()] = retired;
        assert_eq!(Answer::decode(&old).unwrap_err().0, "control boolean");
    }
    assert_eq!((original[tag], additive[tag]), (3, 3));
    let presence = original.len() - 1;
    assert_eq!((original[presence], additive[presence]), (0, 1));
    assert_eq!(original[..presence], additive[..presence]);
    assert!(Answer::decode(&additive[..original.len()]).is_err());
    let Reply::Mounted {
        ready: Some(ready), ..
    } = duplex_replies(&binding, token).remove(0)
    else {
        panic!("Mounted fixture")
    };
    for invalid in [
        ReadyMount {
            directory: String::new(),
            ..(*ready).clone()
        },
        ReadyMount {
            directory: "d".repeat(MOUNT_DIRECTORY_LIMIT + 1),
            ..(*ready).clone()
        },
        ReadyMount {
            receipt: MountReceipt {
                route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
                mount: 0,
                ..ready.receipt
            },
            ..(*ready).clone()
        },
    ] {
        assert!(Answer {
            id: 1,
            reply: Reply::Mounted {
                token,
                binding: binding.clone(),
                ready: Some(Box::new(invalid)),
            }
        }
        .encode()
        .is_err());
    }
}
