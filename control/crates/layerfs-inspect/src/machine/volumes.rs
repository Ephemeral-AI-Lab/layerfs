//! `machine.capacity`'s second half (layerfs-project#752, c3): a `docker`
//! machine's data volumes say whose they are, by their `layerfs.home` and
//! `layerfs.machine` labels and their names. Read only: one bounded
//! `docker volume ls`; nothing is removed or relabelled.
use layerfs_machine::platform::Platform;
use std::path::Path;
use std::time::{Duration, Instant};

/// `machine get --with live`'s `volumes` section (layerfs-project#227 §5;
/// it left the doctor): what a `docker` machine's data volumes' labels and
/// names say, `{ errors, warnings, volumes }`, the problems as the doctor
/// told them and the names of the volumes they concern (to inspect before
/// any removal; nothing is removed or relabelled). One bounded
/// `docker volume ls`, within 10 s. Null for any other kind of machine
/// (only `docker` has provider volumes this build lists) and when the
/// volumes could not be listed.
pub fn section(home: &Path, name: &str) -> layerfs_protocol::sdk::SdkValue {
    use layerfs_machine::record::machine::MachineRecord;
    use layerfs_protocol::sdk::SdkValue;
    let record = match MachineRecord::read(home, name) {
        Ok(Some(record)) => record,
        Ok(None) if layerfs_home::names::BUILT_IN.contains(&name) => {
            match layerfs_home::disk::opened(home) {
                Ok(file) => MachineRecord::built_in(name, &file.id),
                Err(_) => return SdkValue::Null,
            }
        }
        _ => return SdkValue::Null,
    };
    if record.removed().is_some()
        || record.nameless()
        || record.op().is_some_and(|op| {
            op.owner_alive() || op.name() == layerfs_machine::record::machine::CREATE
        })
    {
        return SdkValue::Null;
    }
    let Ok(spec) = layerfs_machine::machine_provider_spec(home, &record) else {
        return SdkValue::Null;
    };
    if spec.kind != Platform::Docker {
        return SdkValue::Null;
    }
    let stop = Instant::now() + Duration::from_secs(10);
    let Ok(volumes) = layerfs_machine::platform::volumes_within(&spec, stop) else {
        return SdkValue::Null;
    };
    let (errors, warnings, named) = volume_problems(home, &spec, &volumes);
    let list = |items: Vec<String>| SdkValue::List(items.into_iter().map(SdkValue::Text).collect());
    SdkValue::map([
        ("errors", list(errors)),
        ("warnings", list(warnings)),
        ("volumes", list(named)),
    ])
}

/// Which of `volumes` may be this home's, and what its labels say: the
/// errors, the warnings and the volumes a fix should inspect. A volume
/// provably another home's is left alone. A built-in machine exists with or
/// without a record, so its volume still has an owner.
fn volume_problems(
    home: &Path,
    spec: &layerfs_machine::platform::Spec,
    volumes: &[layerfs_machine::platform::Volume],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    use layerfs_home::names;
    use layerfs_machine::record::machine::MachineRecord;
    use layerfs_sandbox::status::inventory;
    let mut records = inventory::machines(home).unwrap_or_default();
    for name in names::BUILT_IN {
        if !records.iter().any(|record| record.name() == name) {
            records.push(MachineRecord::built_in(name, &spec.home_id));
        }
    }
    let known: std::collections::BTreeMap<&str, &MachineRecord> = records
        .iter()
        .filter_map(|record| record.text("vm_name").map(|vm| (vm, record)))
        .collect();
    let by_name: std::collections::BTreeMap<&str, &MachineRecord> = records
        .iter()
        .map(|record| (record.name(), record))
        .collect();
    let own = format!("{}-data", spec.vm_name);
    let prefix = names::provider_prefix(&spec.home_id);
    let legacy = names::legacy_prefix(&spec.home_id);
    let id16 = spec.home_id.get(..16).unwrap_or(spec.home_id.as_str());
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut inspect: Vec<String> = Vec::new();
    for volume in volumes {
        let name = volume.name.as_str();
        let home_label = volume.label("layerfs.home");
        let machine_label = volume.label("layerfs.machine");
        let vm = name.strip_suffix("-data");
        // the volume is this home's when its home label or its name says
        // so; another home's volumes are not this doctor's business (a
        // machine name alone is no proof: `docker` exists in every home)
        let ours = matches!(home_label, Some(label) if label == spec.home_id || label == id16)
            || name.starts_with(&prefix)
            || name.starts_with(&legacy)
            || name == own
            || vm.is_some_and(|vm| vm == spec.vm_name || known.contains_key(vm));
        if !ours {
            continue;
        }
        // a `layerfs.home` label must name this home: the full 32-hex id or
        // its 16-hex provider prefix; a wrong or foreign home is an error
        if let Some(label) = home_label.filter(|label| *label != spec.home_id && *label != id16) {
            errors.push(format!(
                "its data volume {name} is labelled with home {label}, not this home {}",
                spec.home_id
            ));
            inspect.push(name.to_owned());
            continue;
        }
        let Some(machine) = machine_label else {
            // no machine label: a volume whose VM a record names is an older
            // one the record explains; anything else cannot be placed
            if vm.is_some_and(|vm| vm == spec.vm_name || known.contains_key(vm)) {
                continue;
            }
            warnings.push(format!(
                "its data volume {name} has no layerfs.home or layerfs.machine label, and no record names its VM"
            ));
            inspect.push(name.to_owned());
            continue;
        };
        let Some(record) = by_name.get(machine) else {
            // the machine label names no record that names a VM: nothing
            // owns the volume, and the sqlite Stores a Store record places
            // on that machine would live in it, so list it before removal
            let stores = inventory::stores_on(home, machine).unwrap_or_default();
            let holds = match stores.as_slice() {
                [] => "it holds no sqlite Store".to_owned(),
                [one] => format!("the sqlite Store {one} is recorded on it"),
                many => format!("the sqlite Stores {} are recorded on it", many.join(", ")),
            };
            errors.push(format!(
                "its data volume {name} is labelled as machine {machine}, which has no record naming a VM; no call owns it, and {holds}: inspect it before removing it"
            ));
            inspect.push(name.to_owned());
            continue;
        };
        let expected = record.text("vm_name");
        if expected.map(|vm| format!("{vm}-data")).as_deref() != Some(name) {
            errors.push(format!(
                "its data volume {name} is labelled as machine {machine}, whose record names VM {}: the volume is not its data disk",
                expected.unwrap_or("(none)")
            ));
            inspect.push(name.to_owned());
            continue;
        }
        // the record names this volume; the name must be made from this
        // home's 16-hex prefix. An older 8-hex name cannot prove another
        // home (c2's documented cap), so it is accepted; a 16-hex name of
        // another home is an error.
        let mine = expected.is_some_and(|vm| {
            vm == spec.vm_name
                || vm.starts_with(&prefix)
                || ["layerfs-", "lfs-"].iter().any(|head| {
                    vm.strip_prefix(head)
                        .and_then(|rest| rest.split_once('-'))
                        .is_some_and(|(hex, _)| {
                            hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                })
        });
        if !mine {
            errors.push(format!(
                "its data volume {name} is named for machine {machine}, whose record names VM {} from another home: no call of this home reads it",
                expected.unwrap_or("(none)")
            ));
            inspect.push(name.to_owned());
        }
    }
    (errors, warnings, inspect)
}
