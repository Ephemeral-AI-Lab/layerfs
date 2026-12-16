use layerfs_inspect::doctor::probe::machine::macos_route::{finding, MACOS_ROUTE};
use layerfs_inspect::doctor::verdict::Status;
use layerfs_os::macos_route::{resolve_macos_route_with, MacosRouteError, MacosRouteInput};

#[test]
fn macos_route_doctor_reports_ok_notice_and_error() {
    // 1. APFS active -> Ok (None from check)
    let apfs_ok = resolve_macos_route_with(MacosRouteInput {
        route_env: None,
        nfs_helper_set: false,
        os_version: Some("27.2.1"),
        di2_supported: Ok(()),
    });
    assert!(finding(apfs_ok).is_none());

    let pinned_apfs_ok = resolve_macos_route_with(MacosRouteInput {
        route_env: Some("apfs"),
        nfs_helper_set: false,
        os_version: Some("26.4"),
        di2_supported: Ok(()),
    });
    assert!(finding(pinned_apfs_ok).is_none());

    // 2. Version < 27 -> Notice
    let below_27 = finding(resolve_macos_route_with(MacosRouteInput {
        route_env: None,
        nfs_helper_set: false,
        os_version: Some("26.4.1"),
        di2_supported: Ok(()),
    }))
    .unwrap();
    assert_eq!(below_27.status, Status::Notice);
    assert_eq!(below_27.check, Some(MACOS_ROUTE));
    assert!(below_27.message.as_deref().unwrap().contains("26.4.1"));
    assert!(below_27
        .message
        .as_deref()
        .unwrap()
        .contains("/sbin/mount_nfs"));
    assert_eq!(
        below_27.evidence.get_text("reason"),
        Some("version_below_27")
    );

    // 2b. Unparseable / missing version -> Notice with version_unknown (never claims "< 27")
    let unparseable = finding(resolve_macos_route_with(MacosRouteInput {
        route_env: None,
        nfs_helper_set: false,
        os_version: Some("not-a-number"),
        di2_supported: Ok(()),
    }))
    .unwrap();
    assert_eq!(unparseable.status, Status::Notice);
    assert_eq!(unparseable.check, Some(MACOS_ROUTE));
    let unparseable_msg = unparseable.message.as_deref().unwrap();
    assert!(!unparseable_msg.contains("below 27"), "{unparseable_msg}");
    assert!(
        unparseable_msg.contains("could not be parsed"),
        "{unparseable_msg}"
    );
    assert_eq!(
        unparseable.evidence.get_text("reason"),
        Some("version_unknown")
    );

    let unknown = finding(resolve_macos_route_with(MacosRouteInput {
        route_env: None,
        nfs_helper_set: false,
        os_version: None,
        di2_supported: Ok(()),
    }))
    .unwrap();
    assert_eq!(unknown.status, Status::Notice);
    assert_eq!(unknown.evidence.get_text("reason"), Some("version_unknown"));
    assert!(unknown
        .message
        .as_deref()
        .unwrap()
        .contains("could not be determined"));

    // 3. Pinned nfs -> Notice
    let pinned_nfs = finding(resolve_macos_route_with(MacosRouteInput {
        route_env: Some("nfs"),
        nfs_helper_set: false,
        os_version: Some("27.2.1"),
        di2_supported: Ok(()),
    }))
    .unwrap();
    assert_eq!(pinned_nfs.status, Status::Notice);
    assert_eq!(pinned_nfs.check, Some(MACOS_ROUTE));
    assert!(pinned_nfs
        .message
        .as_deref()
        .unwrap()
        .contains("LAYERFS_MACOS_ROUTE=nfs"));
    assert_eq!(pinned_nfs.evidence.get_text("reason"), Some("pinned_nfs"));

    // 4. LAYERFS_NFS_* -> Notice
    let helper_nfs = finding(resolve_macos_route_with(MacosRouteInput {
        route_env: None,
        nfs_helper_set: true,
        os_version: Some("27.2.1"),
        di2_supported: Ok(()),
    }))
    .unwrap();
    assert_eq!(helper_nfs.status, Status::Notice);
    assert!(helper_nfs
        .message
        .as_deref()
        .unwrap()
        .contains("LAYERFS_NFS_*"));
    assert_eq!(
        helper_nfs.evidence.get_text("reason"),
        Some("nfs_helper_env")
    );

    // 5. DI2 unsupported -> Notice
    let di2_nfs = finding(resolve_macos_route_with(MacosRouteInput {
        route_env: None,
        nfs_helper_set: false,
        os_version: Some("27.2.1"),
        di2_supported: Err("DiskImages2 class unavailable: DIAttachParams"),
    }))
    .unwrap();
    assert_eq!(di2_nfs.status, Status::Notice);
    assert!(di2_nfs
        .message
        .as_deref()
        .unwrap()
        .contains("DIAttachParams"));
    assert_eq!(di2_nfs.evidence.get_text("reason"), Some("di2_unsupported"));

    // 6. Invalid env, conflict, and forced apfs without DI2 -> Error with no_fix_reason
    for err in [
        MacosRouteError::InvalidRoute {
            value: "bogus".to_owned(),
        },
        MacosRouteError::Conflict,
        MacosRouteError::ApfsUnsupported {
            detail: "dlopen missing".to_owned(),
        },
    ] {
        let verdict = finding(Err(err)).unwrap();
        assert_eq!(verdict.status, Status::Error);
        assert_eq!(verdict.check, Some(MACOS_ROUTE));
        assert!(verdict.no_fix_reason.is_some());
    }
}
