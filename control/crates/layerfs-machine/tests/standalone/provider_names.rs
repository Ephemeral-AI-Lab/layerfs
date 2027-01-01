use layerfs_machine::record::machine::{vm_name, MachineRecord};
use layerfs_protocol::sdk::SdkValue;

const HOME: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "01234567fedcba980123456789abcdef";

fn with_vm(vm: &str) -> MachineRecord {
    MachineRecord::from_record("docker", SdkValue::map([("vm_name", SdkValue::text(vm))]))
}

#[test]
fn provider_name_accepts_the_current_sixteen_hex_name() {
    let vm = vm_name(HOME, "docker");
    assert!(vm.starts_with("layerfs-0123456789abcdef-"));
    assert_eq!(with_vm(&vm).provider_name(HOME).unwrap(), vm);
}

#[test]
fn provider_name_accepts_the_earlier_eight_hex_name() {
    let vm = format!("{}docker", layerfs_home::names::legacy_prefix(HOME));
    assert_eq!(with_vm(&vm).provider_name(HOME).unwrap(), vm);
}

#[test]
fn provider_name_refuses_a_name_from_another_home() {
    let vm = vm_name(OTHER, "docker");
    let error = with_vm(&vm).provider_name(HOME).unwrap_err();
    assert_eq!(error.code, "InvalidInput");
    assert!(error.message.contains(&vm));
    assert!(error.message.contains(&vm_name(HOME, "docker")));
}

#[test]
fn provider_name_refuses_a_hand_edited_name() {
    let error = with_vm("layerfs-deadbeefdeadbeef-docker")
        .provider_name(HOME)
        .unwrap_err();
    assert_eq!(error.code, "InvalidInput");
}
