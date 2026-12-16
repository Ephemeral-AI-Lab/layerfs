use layerfs_os::macos_route::{
    resolve_macos_route_with, MacosRoute, MacosRouteError, MacosRouteInput, MacosRouteMode,
    MacosRouteReason, MacosVersion,
};
#[cfg(target_os = "macos")]
use layerfs_os::macos_route::{MACOS_ROUTE_ENV, NFS_HELPER_ENVS};
use std::io;

#[test]
fn macos_route_matrix_covers_versions_envs_nfs_helpers_and_di2() {
    let versions = [
        ("26.4.1", false),
        ("26.0", false),
        ("27.0", true),
        ("27.2.1", true),
        ("28", true),
    ];
    let auto_envs = [None, Some(""), Some("auto"), Some("AUTO"), Some("Auto")];
    let apfs_envs = [Some("apfs"), Some("APFS"), Some("ApFs")];
    let nfs_envs = [Some("nfs"), Some("NFS"), Some("Nfs")];
    let di2_err = "DiskImages2 class unavailable: DIAttachParams";

    for (ver, is_27_plus) in versions {
        for di2_supported in [Ok(()), Err(di2_err)] {
            for &route_env in &auto_envs {
                // Without LAYERFS_NFS_* helpers
                let got = resolve_macos_route_with(MacosRouteInput {
                    route_env,
                    nfs_helper_set: false,
                    os_version: Some(ver),
                    di2_supported,
                })
                .expect("auto mode must never error");
                assert_eq!(got.mode, MacosRouteMode::Auto);
                assert_eq!(got.os_version.as_deref(), Some(ver));
                if is_27_plus && di2_supported.is_ok() {
                    assert_eq!(got.route, MacosRoute::Apfs);
                    assert_eq!(got.reason, MacosRouteReason::AutoSupported);
                } else if !is_27_plus {
                    assert_eq!(got.route, MacosRoute::Nfs);
                    assert_eq!(
                        got.reason,
                        MacosRouteReason::VersionBelow27 {
                            version: ver.to_owned()
                        }
                    );
                    assert!(!got.nfs_direct, "macOS {ver} must disable XDR direct.rs");
                } else {
                    assert_eq!(got.route, MacosRoute::Nfs);
                    assert_eq!(
                        got.reason,
                        MacosRouteReason::Di2Unsupported {
                            detail: di2_err.to_owned()
                        }
                    );
                    assert!(got.nfs_direct, "macOS {ver} keeps direct.rs");
                }

                // With LAYERFS_NFS_* helper set
                let got_nfs = resolve_macos_route_with(MacosRouteInput {
                    route_env,
                    nfs_helper_set: true,
                    os_version: Some(ver),
                    di2_supported,
                })
                .expect("auto + LAYERFS_NFS_* selects nfs");
                assert_eq!(got_nfs.route, MacosRoute::Nfs);
                assert_eq!(got_nfs.reason, MacosRouteReason::NfsHelperEnv);
                assert_eq!(got_nfs.nfs_direct, is_27_plus);
            }

            for &route_env in &apfs_envs {
                let res = resolve_macos_route_with(MacosRouteInput {
                    route_env,
                    nfs_helper_set: false,
                    os_version: Some(ver),
                    di2_supported,
                });
                match di2_supported {
                    Ok(()) => {
                        let got = res.expect("pinned apfs with supported di2 must pass");
                        assert_eq!(got.mode, MacosRouteMode::Apfs);
                        assert_eq!(got.route, MacosRoute::Apfs);
                        assert_eq!(got.reason, MacosRouteReason::PinnedApfs);
                    }
                    Err(detail) => {
                        let err = res.expect_err("pinned apfs without di2 must error");
                        assert_eq!(
                            err,
                            MacosRouteError::ApfsUnsupported {
                                detail: detail.to_owned()
                            }
                        );
                        assert_eq!(err.to_io_error().kind(), io::ErrorKind::Unsupported);
                    }
                }

                let conflict = resolve_macos_route_with(MacosRouteInput {
                    route_env,
                    nfs_helper_set: true,
                    os_version: Some(ver),
                    di2_supported,
                })
                .expect_err("pinned apfs + LAYERFS_NFS_* must conflict");
                assert_eq!(conflict, MacosRouteError::Conflict);
                assert_eq!(conflict.to_io_error().kind(), io::ErrorKind::InvalidInput);
            }

            for &route_env in &nfs_envs {
                for nfs_helper_set in [false, true] {
                    let got = resolve_macos_route_with(MacosRouteInput {
                        route_env,
                        nfs_helper_set,
                        os_version: Some(ver),
                        di2_supported,
                    })
                    .expect("pinned nfs must succeed");
                    assert_eq!(got.mode, MacosRouteMode::Nfs);
                    assert_eq!(got.route, MacosRoute::Nfs);
                    assert_eq!(got.nfs_direct, is_27_plus);
                    let expected_reason = if nfs_helper_set {
                        MacosRouteReason::NfsHelperEnv
                    } else {
                        MacosRouteReason::PinnedNfs
                    };
                    assert_eq!(got.reason, expected_reason);
                }
            }
        }
    }
}

#[test]
fn macos_route_rejects_invalid_values_and_handles_missing_version() {
    for bad in ["fuse", "apfsx", " ", "1", "true"] {
        for nfs_helper_set in [false, true] {
            let err = resolve_macos_route_with(MacosRouteInput {
                route_env: Some(bad),
                nfs_helper_set,
                os_version: Some("27.2.1"),
                di2_supported: Ok(()),
            })
            .expect_err("invalid LAYERFS_MACOS_ROUTE must fail");
            assert_eq!(
                err,
                MacosRouteError::InvalidRoute {
                    value: bad.to_owned()
                }
            );
            assert_eq!(err.to_io_error().kind(), io::ErrorKind::InvalidInput);
        }
    }

    for (missing, expected_raw) in [
        (None, None),
        (Some(""), None),
        (Some("invalid"), Some("invalid")),
        (Some("not-a-number"), Some("not-a-number")),
        (Some("27.0.0.1"), Some("27.0.0.1")),
    ] {
        let got = resolve_macos_route_with(MacosRouteInput {
            route_env: None,
            nfs_helper_set: false,
            os_version: missing,
            di2_supported: Ok(()),
        })
        .unwrap();
        assert_eq!(got.route, MacosRoute::Nfs);
        assert!(!got.nfs_direct);
        assert_eq!(
            got.reason,
            MacosRouteReason::VersionUnknown {
                version: expected_raw.map(str::to_owned)
            }
        );
    }

    assert_eq!(
        MacosVersion::parse("27.2.1"),
        Some(MacosVersion {
            major: 27,
            minor: 2,
            patch: 1
        })
    );
    assert_eq!(
        MacosVersion::parse("28"),
        Some(MacosVersion {
            major: 28,
            minor: 0,
            patch: 0
        })
    );
    assert_eq!(MacosVersion::parse("27.0.1.2"), None);
    assert_eq!(MacosVersion::parse(""), None);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_route_lookup_reads_host_version_and_nfs_helper_envs() {
    let ver = layerfs_os::macos_route::macos_product_version().expect("kern.osproductversion");
    assert!(
        MacosVersion::parse(&ver).is_some(),
        "unexpected version {ver}"
    );

    let default = layerfs_os::macos_route::macos_route_from_lookup(|_| None).unwrap();
    assert_eq!(default.os_version.as_deref(), Some(ver.as_str()));

    for env_name in NFS_HELPER_ENVS {
        let with_helper = layerfs_os::macos_route::macos_route_from_lookup(|key| {
            (key == env_name).then(|| "custom-helper".to_owned())
        })
        .unwrap();
        assert_eq!(with_helper.route, MacosRoute::Nfs);
        assert_eq!(with_helper.reason, MacosRouteReason::NfsHelperEnv);

        let conflict = layerfs_os::macos_route::macos_route_from_lookup(|key| {
            if key == MACOS_ROUTE_ENV {
                Some("apfs".to_owned())
            } else if key == env_name {
                Some("custom-helper".to_owned())
            } else {
                None
            }
        })
        .unwrap_err();
        assert_eq!(conflict, MacosRouteError::Conflict);
    }
}
