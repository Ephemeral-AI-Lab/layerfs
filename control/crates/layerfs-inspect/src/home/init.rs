//! `home.init`: setting a home up on purpose. It opens the home as every
//! call does (created when empty; a folder that is not a LayerFS 2.0 home is
//! refused with the fix that moves it aside) and says which it did
//! (`outcome`: `created`, `adopted` or `unchanged`). A home that lost its
//! `layerfs.json` is not created again: `--adopt` writes the marker for the
//! data already there, taking the whole id its machine records keep (or,
//! for records an earlier build made, their provider names' prefix), and
//! audits it read only (layerfs-project#752, c6).
use super::get::{state, Found};
use layerfs_home::disk::layout::{
    container, data_without_marker, foreign, worker_root, write, HomeFile, LAYOUT_VERSION,
};
use layerfs_home::disk::paths;
use layerfs_home::disk::read_record;
use layerfs_home::names::{matches_provider_name, provider_prefix_hex};
use layerfs_home::record::token;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_machine::record::machine::{MachineRecord, HOME_ID};
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
#[cfg(unix)]
use layerfs_sandbox::record::SandboxRecord;
use std::path::{Path, PathBuf};

/// `home.init`: the home ready for calls, as the first call of any other
/// kind makes it: `{ home, unchanged, outcome, layout, version }`, and for
/// `--adopt` also `{ id, id_source, warnings }`. Refused inside a machine's
/// worker root this process serves (`InvalidInput`), for a folder that is
/// not a LayerFS 2.0 home (`Unsupported`, with the fix that moves it
/// aside), and for a home that lost its marker without `--adopt`
/// (`Unsupported`, with `layerfs home init --adopt`; never a move).
/// `--adopt` takes the home lock, re-detects the folder under it, writes
/// `layerfs.json` atomically and never rewrites, moves or initializes the
/// data (layerfs-project#752, c6).
pub fn init(home: &Path, adopt: bool) -> Outcome {
    #[cfg(windows)]
    if adopt {
        return Err(refused(
            "Unsupported",
            "Windows cannot adopt an existing home",
        ));
    }
    if layerfs_home::disk::guest::is_root(home) {
        return Err(refused(
            "InvalidInput",
            "a machine's worker root is not a home; run `layerfs home init` on the host",
        ));
    }
    match state(home)? {
        // a current home is opened as every call opens it, with or without
        // `--adopt`: its data is left as it is
        (Found::Current, _) => unchanged(home),
        // an empty home is created, `--adopt` or not
        (Found::Missing, _) => created(home),
        (Found::Foreign, _) => Err(foreign(home)),
        (Found::Container, _) => Err(container(home)),
        (Found::WorkerRoot, _) => Err(worker_root(home)),
        // the data is there but the marker is not: `--adopt` writes it,
        // and without `--adopt` nothing is written, not even the home lock
        (Found::DataWithoutMarker, _) if !adopt => Err(data_without_marker(home)),
        (Found::DataWithoutMarker, _) => adopted(home),
    }
}

/// The answer of `home.init` for a home that was there already. It is
/// opened as every call opens it (a compatible earlier layout is brought
/// up to this one), and its built-in machines' records that are missing
/// are written, as the first call of any kind writes them.
fn unchanged(home: &Path) -> Outcome {
    let file = layerfs_home::disk::open(home)?;
    #[cfg(feature = "machine")]
    layerfs_machine::ensure_built_ins(home, &file.id)?;
    Ok(SdkValue::map([
        ("home", SdkValue::text(home.display().to_string())),
        ("unchanged", SdkValue::Bool(true)),
        ("outcome", SdkValue::text("unchanged")),
        ("layout", SdkValue::Int(file.layout)),
        ("version", SdkValue::text(env!("CARGO_PKG_VERSION"))),
    ]))
}

/// The answer of `home.init` for a home it made: an empty folder, created
/// as the first call of any other kind makes it.
fn created(home: &Path) -> Outcome {
    let file = layerfs_home::disk::open(home)?;
    #[cfg(feature = "machine")]
    layerfs_machine::ensure_built_ins(home, &file.id)?;
    Ok(SdkValue::map([
        ("home", SdkValue::text(home.display().to_string())),
        ("unchanged", SdkValue::Bool(false)),
        ("outcome", SdkValue::text("created")),
        ("layout", SdkValue::Int(file.layout)),
        ("version", SdkValue::text(env!("CARGO_PKG_VERSION"))),
    ]))
}

/// `home.init --adopt`: the home lock, then detection again under it (a
/// home adopted meanwhile is left as it is), then `layerfs.json` and the
/// read only audit. The data is never rewritten, moved or initialized.
fn adopted(home: &Path) -> Outcome {
    let _lock = layerfs_home::lock::home::take(home)?;
    match state(home)? {
        (Found::Current, _) => unchanged(home),
        (Found::Missing, _) => created(home),
        (Found::Foreign, _) => Err(foreign(home)),
        (Found::Container, _) => Err(container(home)),
        (Found::WorkerRoot, _) => Err(worker_root(home)),
        (Found::DataWithoutMarker, _) => {
            let (id, id_source, mut warnings) = adopted_id(home)?;
            let file = HomeFile {
                layout: LAYOUT_VERSION,
                id,
            };
            write(home, &file)?;
            warnings.extend(audit(home));
            Ok(SdkValue::map([
                ("home", SdkValue::text(home.display().to_string())),
                ("unchanged", SdkValue::Bool(false)),
                ("outcome", SdkValue::text("adopted")),
                ("layout", SdkValue::Int(file.layout)),
                ("version", SdkValue::text(env!("CARGO_PKG_VERSION"))),
                ("id", SdkValue::text(&file.id)),
                ("id_source", SdkValue::text(id_source)),
                (
                    "warnings",
                    SdkValue::List(warnings.into_iter().map(SdkValue::text).collect()),
                ),
            ]))
        }
    }
}

/// The id `--adopt` writes. A machine record made by this build keeps the
/// whole home id ([`HOME_ID`]): every such record must name the same one,
/// and every provider name must still match it; that id is written as it
/// is (`id_source: records`). A home whose records an earlier build made
/// keeps only provider-name prefixes: the longest prefix they agree on
/// plus a random tail (`prefix`), so the machines and Sandboxes they name
/// keep their provider names; a fresh random id only when no record names
/// one (`fresh`). A record that cannot be read, a provider name this build
/// does not parse, and records that disagree are refused: this build
/// cannot tell which home the data belongs to, so it writes nothing
/// (layerfs-project#752, c4, c6).
fn adopted_id(home: &Path) -> Result<(String, &'static str, Vec<String>), SdkRefusal> {
    let recorded = recorded(home)?;
    if let Some(id) = whole_id(home, &recorded)? {
        return Ok((id, "records", Vec::new()));
    }
    let prefixes = prefixes_of(&recorded.names)?;
    let Some(longest) = prefixes.iter().max_by_key(|hex| hex.len()) else {
        let warning = "no machine or Sandbox record names this home, so its id is new; an older backup's `layerfs-exported-from` will not match it";
        return Ok((fresh_id()?, "fresh", vec![warning.to_owned()]));
    };
    if let Some(other) = prefixes
        .iter()
        .find(|hex| !longest.starts_with(hex.as_str()))
    {
        return Err(conflicting(home, longest, other));
    }
    let mut id = longest.clone();
    id.push_str(&random_hex()?[..32 - longest.len()]);
    // c4's predicate: every recorded name must still name this id
    for (_, name) in &recorded.names {
        if !matches_provider_name(&id, name) {
            let other = provider_prefix_hex(name).unwrap_or_default();
            return Err(conflicting(home, longest, other));
        }
    }
    let warning = "the records an earlier build made keep only an 8- or 16-hex prefix of the home id; the adopted id keeps that prefix and a random tail, so an older backup's full `layerfs-exported-from` will not match it";
    Ok((id, "prefix", vec![warning.to_owned()]))
}

/// The whole home id this build's machine records keep, when one does:
/// all of them must name the same 32-hex id, and every provider name must
/// match it; otherwise the records disagree and nothing is written.
fn whole_id(home: &Path, recorded: &Recorded) -> Result<Option<String>, SdkRefusal> {
    let Some((path, id)) = recorded.ids.first() else {
        return Ok(None);
    };
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(refused(
            "Failed",
            format!(
                "{} keeps home id {id:?}, not 32 hex digits; repair or remove that record by hand",
                path.display()
            ),
        ));
    }
    if let Some((_, other)) = recorded.ids.iter().find(|(_, other)| other != id) {
        return Err(conflicting(home, id, other));
    }
    if let Some((_, name)) = recorded
        .names
        .iter()
        .find(|(_, name)| !matches_provider_name(id, name))
    {
        let other = provider_prefix_hex(name).unwrap_or_default();
        return Err(conflicting(home, id, other));
    }
    Ok(Some(id.clone()))
}

/// What the home's records say of its id, each with the record's path.
struct Recorded {
    /// Each machine record's whole home id ([`HOME_ID`]), where it has one.
    ids: Vec<(PathBuf, String)>,
    /// Each machine record's `vm_name` and each Sandbox record's daemon
    /// name: the fields the doctor's `home.layout` cross-check reads
    /// (layerfs-project#752, c4). A record with no provider name (`native`,
    /// a machine made before c2, a Sandbox that never started) names none.
    names: Vec<(PathBuf, String)>,
}

/// Reads [`Recorded`] from every machine and Sandbox record; a record that
/// cannot be read is refused.
fn recorded(home: &Path) -> Result<Recorded, SdkRefusal> {
    let mut recorded = Recorded {
        ids: Vec::new(),
        names: Vec::new(),
    };
    for name in paths::names(&home.join("machine")).map_err(failed)? {
        let path = paths::machine_record(home, &name);
        let Some(value) = read_record(&path)? else {
            continue;
        };
        let record = MachineRecord::from_record(&name, value);
        if let Some(id) = record.text(HOME_ID) {
            recorded.ids.push((path.clone(), id.to_owned()));
        }
        if let Some(vm) = record.text("vm_name") {
            recorded.names.push((path, vm.to_owned()));
        }
    }
    let sandboxes = paths::names(&home.join("sandbox")).map_err(failed)?;
    #[cfg(windows)]
    if !sandboxes.is_empty() {
        return Err(refused(
            "Unsupported",
            "cannot recover provider names from Windows Sandbox records",
        ));
    }
    #[cfg(unix)]
    for name in sandboxes {
        let Some(record) = SandboxRecord::read(home, &name)? else {
            continue;
        };
        let daemon = match record.daemon() {
            Some(daemon) => daemon.name().map(str::to_owned),
            // an earlier record keeps the one daemon a Sandbox ran under `daemon`
            None => record
                .layout_3_daemon()
                .as_ref()
                .and_then(|daemon| daemon.name())
                .map(str::to_owned),
        };
        if let Some(daemon) = daemon {
            recorded
                .names
                .push((paths::sandbox_record(home, &name), daemon));
        }
    }
    Ok(recorded)
}

/// The home id prefixes `names` keep, as the hex run each starts with (`16`
/// digits since c2, `8` before), without duplicates; a name that is not a
/// provider name this build parses is refused.
fn prefixes_of(names: &[(PathBuf, String)]) -> Result<Vec<String>, SdkRefusal> {
    let mut prefixes: Vec<String> = Vec::new();
    for (path, recorded) in names {
        let Some(hex) = provider_prefix_hex(recorded) else {
            return Err(refused(
                "Failed",
                format!(
                    "{} names provider {recorded:?}, not a `layerfs-<hex>-` or `lfs-<hex>-` name, so this build cannot tell this home's id; repair or remove that record by hand",
                    path.display()
                ),
            ));
        };
        if !prefixes.iter().any(|known| known == hex) {
            prefixes.push(hex.to_owned());
        }
    }
    Ok(prefixes)
}

/// The home id prefixes the home's provider names keep ([`prefixes_of`]
/// over every machine and Sandbox record).
pub fn recorded_prefixes(home: &Path) -> Result<Vec<String>, SdkRefusal> {
    prefixes_of(&recorded(home)?.names)
}

/// The refusal of a home whose records disagree on its id: nothing is
/// written; a person chooses the home the records belong to, or removes the
/// other's records.
fn conflicting(home: &Path, first: &str, second: &str) -> SdkRefusal {
    refused(
        "Failed",
        format!(
            "{}: this home's records disagree on its id (prefixes {first:?} and {second:?}); this build writes nothing: choose the home the records belong to, or remove the other's records by hand",
            home.display()
        ),
    )
}

/// A random 32-hex id.
fn fresh_id() -> Result<String, SdkRefusal> {
    Ok(random_hex()?[..32].to_owned())
}

/// 64 random hex digits (32 random bytes).
fn random_hex() -> Result<String, SdkRefusal> {
    Ok(hex(&token::random()?))
}

/// The parts a home keeps at its top level, as this build writes them.
const PARTS: [&str; 7] = [
    "machine", "store", "sandbox", "backup", "secret", "trace", "log",
];

/// The read only audit after `home.init --adopt` wrote the marker: each
/// expected part (missing, unreadable, or not 0700), each `*/record.json`
/// (missing or undecodable), a temporary a killed `home.init` left, and an
/// `incoming/init-*` copy a worker's root keeps. No doctor, no open, no
/// ensure: every finding is a warning for the caller
/// (layerfs-project#752, c6).
fn audit(home: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(mode) = bits(home) {
        if mode != 0o700 {
            warnings.push(format!("{}: mode {mode:04o}, not 0700", home.display()));
        }
    }
    for part in PARTS {
        let dir = home.join(part);
        match std::fs::read_dir(&dir) {
            Ok(_) => {
                if let Some(mode) = bits(&dir) {
                    if mode != 0o700 {
                        warnings.push(format!("{}: mode {mode:04o}, not 0700", dir.display()));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                warnings.push(format!("{}: missing", dir.display()));
            }
            Err(error) => warnings.push(format!("{}: cannot be read: {error}", dir.display())),
        }
    }
    for path in record_files(home) {
        match read_record(&path) {
            Ok(Some(_)) => {}
            Ok(None) => warnings.push(format!("{}: no record", path.display())),
            Err(refusal) => warnings.push(format!("{}: {}", path.display(), refusal.message)),
        }
    }
    if let Ok(entries) = std::fs::read_dir(home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".layerfs.json.") && name.ends_with(".tmp") {
                warnings.push(format!(
                    "{}: a temporary a killed `home init` left",
                    entry.path().display()
                ));
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(home.join("incoming")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("init-") && entry.path().is_dir() {
                warnings.push(format!(
                    "{}: a worker's init copy; check this is the home you meant",
                    entry.path().display()
                ));
            }
        }
    }
    warnings
}

/// Every `record.json` a home's entity folders keep: one per machine, Store,
/// Sandbox and bucket, and one per project under a Store.
fn record_files(home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for kind in ["machine", "sandbox", "backup"] {
        let Ok(entries) = std::fs::read_dir(home.join(kind)) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                paths.push(entry.path().join("record.json"));
            }
        }
    }
    let Ok(entries) = std::fs::read_dir(home.join("store")) else {
        return paths;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        paths.push(dir.join("record.json"));
        if let Ok(projects) = std::fs::read_dir(dir.join("project")) {
            for project in projects.flatten() {
                if project.path().is_dir() {
                    paths.push(project.path().join("record.json"));
                }
            }
        }
    }
    paths
}

/// A folder's permission bits, `0o700` for a private one.
#[cfg(unix)]
fn bits(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(std::fs::metadata(path).ok()?.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn bits(_path: &Path) -> Option<u32> {
    None
}
