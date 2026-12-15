//! Regression guard for `DiskImages2.framework` Objective-C class and selector
//! verification (`layerfs_os::process::{di2_support, di2_support_for}`): missing
//! classes or selectors return a structured error naming the gap instead of
//! calling `objc_msgSend` and aborting on `NSInvalidArgumentException`.
use layerfs_os::process::{
    di2_support, di2_support_for, Di2Missing, Di2Support, ObjcClassRequirement, ObjcMethodKind,
    DI2_REQUIRED_CLASSES,
};

#[test]
fn di2_support_reports_supported_and_caches_on_current_host() {
    assert_eq!(di2_support(), Di2Support::Supported);
    let second = di2_support();
    assert!(second.is_supported());
    assert_eq!(second.missing(), None);
    assert_eq!(di2_support_for(DI2_REQUIRED_CLASSES), Di2Support::Supported);
}

#[test]
fn di2_support_for_rejects_missing_class_without_abort() {
    let missing_class = [ObjcClassRequirement {
        class: "LayerfsMissingDi2Class",
        methods: &[(ObjcMethodKind::Instance, "BSDName")],
    }];
    let support = di2_support_for(&missing_class);
    assert_eq!(
        support,
        Di2Support::Unsupported(Di2Missing::Class {
            class: "LayerfsMissingDi2Class".to_owned(),
        })
    );
    let detail = support.missing().unwrap().to_string();
    assert!(detail.contains("LayerfsMissingDi2Class"), "{detail}");
}

#[test]
fn di2_support_for_rejects_missing_instance_selector_without_abort() {
    let missing_method = [ObjcClassRequirement {
        class: "DIAttachParams",
        methods: &[
            (ObjcMethodKind::Instance, "setAutoMount:"),
            (ObjcMethodKind::Instance, "setNonExistentDi2Option:"),
        ],
    }];
    let support = di2_support_for(&missing_method);
    assert_eq!(
        support,
        Di2Support::Unsupported(Di2Missing::Method {
            class: "DIAttachParams".to_owned(),
            kind: ObjcMethodKind::Instance,
            selector: "setNonExistentDi2Option:".to_owned(),
        })
    );
    let detail = support.missing().unwrap().to_string();
    assert!(detail.contains("DIAttachParams"), "{detail}");
    assert!(detail.contains("setNonExistentDi2Option:"), "{detail}");
}

#[test]
fn di2_support_for_rejects_missing_class_selector_and_distinguishes_kind() {
    let missing_class_method = [ObjcClassRequirement {
        class: "DiskImages2",
        methods: &[(ObjcMethodKind::Class, "attachWithMissingSelector:")],
    }];
    assert_eq!(
        di2_support_for(&missing_class_method),
        Di2Support::Unsupported(Di2Missing::Method {
            class: "DiskImages2".to_owned(),
            kind: ObjcMethodKind::Class,
            selector: "attachWithMissingSelector:".to_owned(),
        })
    );

    let wrong_kind_on_params = [ObjcClassRequirement {
        class: "DIAttachParams",
        methods: &[(ObjcMethodKind::Class, "setOnDiskCache:")],
    }];
    assert_eq!(
        di2_support_for(&wrong_kind_on_params),
        Di2Support::Unsupported(Di2Missing::Method {
            class: "DIAttachParams".to_owned(),
            kind: ObjcMethodKind::Class,
            selector: "setOnDiskCache:".to_owned(),
        })
    );

    let wrong_kind_on_di2 = [ObjcClassRequirement {
        class: "DiskImages2",
        methods: &[(ObjcMethodKind::Instance, "attachWithParams:handle:error:")],
    }];
    assert_eq!(
        di2_support_for(&wrong_kind_on_di2),
        Di2Support::Unsupported(Di2Missing::Method {
            class: "DiskImages2".to_owned(),
            kind: ObjcMethodKind::Instance,
            selector: "attachWithParams:handle:error:".to_owned(),
        })
    );

    let missing_handle_method = [ObjcClassRequirement {
        class: "DIDeviceHandle",
        methods: &[(ObjcMethodKind::Instance, "missingBSDName")],
    }];
    assert_eq!(
        di2_support_for(&missing_handle_method),
        Di2Support::Unsupported(Di2Missing::Method {
            class: "DIDeviceHandle".to_owned(),
            kind: ObjcMethodKind::Instance,
            selector: "missingBSDName".to_owned(),
        })
    );
}
