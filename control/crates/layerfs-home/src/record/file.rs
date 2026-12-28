//! Record files in the home: one JSON value each, private to this user
//! (0600 files, 0700 folders), replaced whole by a rename so a reader sees
//! the old record or the new one, never a part. Bytes are written as
//! `{"hex": "..."}` and read back as bytes, so a record keeps its types.
#[cfg(windows)]
use crate::disk::windows;
use crate::json;
use crate::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// `path` as a private folder, with its parents.
#[cfg(unix)]
pub fn private_dir(path: &Path) -> Result<(), SdkRefusal> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| refused("Failed", format!("{}: {error}", path.display())))
}

/// On Windows the caller supplies a private root with inheritable ACLs.
/// Only create descendants under that trust assumption.
#[cfg(windows)]
pub fn private_dir(path: &Path) -> Result<(), SdkRefusal> {
    windows::folders(path, true).map(drop).map_err(failed)
}

/// Changing namespace permissions has no Windows implementation.
#[cfg(windows)]
pub fn traversable(_home: &Path, _dir: &Path) -> Result<(), SdkRefusal> {
    Err(refused(
        "Unsupported",
        "Windows home traversal permissions are unchanged",
    ))
}

/// Lets others pass through (o+x, never read) `dir` and each folder from
/// `home` down to it: a namespaces Sandbox's commands run as another
/// identity and must reach their Workspace below `dir`. The folders stay
/// unlistable by others; folders above `home` are not changed.
#[cfg(unix)]
pub fn traversable(home: &Path, dir: &Path) -> Result<(), SdkRefusal> {
    use std::os::unix::fs::PermissionsExt;
    for folder in dir.ancestors().take_while(|f| f.starts_with(home)) {
        let mode = fs::metadata(folder).map_err(failed)?.permissions().mode();
        if mode & 0o001 == 0 {
            fs::set_permissions(folder, fs::Permissions::from_mode((mode | 0o001) & 0o7777))
                .map_err(failed)?;
        }
    }
    Ok(())
}

/// The record at `path`, or `None` when there is no file.
pub fn read_record(path: &Path) -> Result<Option<SdkValue>, SdkRefusal> {
    #[cfg(unix)]
    let read = fs::read_to_string(path);
    #[cfg(windows)]
    let read = windows::text(path);
    let text = match read {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(path, &error)),
    };
    record_of(path, &text).map(Some)
}

/// The record `text`, read from `path`, as [`read_record`] parses it.
pub fn record_of(path: &Path, text: &str) -> Result<SdkValue, SdkRefusal> {
    json::parse(text)
        .map(from_hex)
        .map_err(|error| refused("Failed", format!("{}: {}", path.display(), error.0)))
}

/// The refusal of a read of `path` the system refused (`error`, such as a
/// permission or I/O error): `Failed` with `unreadable` set in its
/// detail, which a parse failure never sets.
pub fn unreadable(path: &Path, error: &std::io::Error) -> SdkRefusal {
    let mut refusal = refused("Failed", format!("{}: {error}", path.display()));
    refusal.detail = with_field(refusal.detail, "unreadable", SdkValue::Bool(true));
    refusal
}

/// Writes `value` as the record at `path`: a private temporary file in the
/// same folder, then one rename.
pub fn write_record(path: &Path, value: &SdkValue) -> Result<(), SdkRefusal> {
    write_record_as(path, value, false)
}

/// [`write_record`]; when `secret`, the copy and the text it makes of
/// `value` are overwritten before they are freed ([`crate::secret::wipe`]).
pub(crate) fn write_record_as(
    path: &Path,
    value: &SdkValue,
    secret: bool,
) -> Result<(), SdkRefusal> {
    let parent = path
        .parent()
        .ok_or_else(|| refused("Failed", "a record needs a folder"))?;
    #[cfg(unix)]
    private_dir(parent)?;
    #[cfg(windows)]
    let _folders = windows::parents(path, true).map_err(failed)?;
    #[cfg(windows)]
    windows::check_destination(path).map_err(failed)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("record");
    // one name per write: threads of one process never share a temporary
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".{name}.{}.{unique}.tmp", std::process::id()));
    #[cfg(windows)]
    let mut file = windows::temporary(&temporary).map_err(failed)?;
    #[cfg(unix)]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(failed)?;
    let copy = to_hex(value.clone());
    let text = json::print(&copy);
    // the line's end is written apart: `text` never grows into a new buffer
    let written = (file.write_all(text.as_bytes()))
        .and_then(|()| file.write_all(b"\n"))
        .map_err(failed);
    drop(file);
    if secret {
        crate::secret::wipe::value(copy);
        crate::secret::wipe::text(text);
    }
    match written.and_then(|()| fs::rename(&temporary, path).map_err(failed)) {
        Ok(()) => Ok(()),
        Err(refusal) => {
            #[cfg(unix)]
            let _ = fs::remove_file(&temporary);
            #[cfg(windows)]
            let refusal = SdkRefusal {
                detail: with_field(
                    refusal.detail,
                    "NOT_CLEANED",
                    SdkValue::text(temporary.display().to_string()),
                ),
                ..refusal
            };
            Err(refusal)
        }
    }
}

pub(crate) fn to_hex(value: SdkValue) -> SdkValue {
    match value {
        SdkValue::Bytes(bytes) => {
            SdkValue::map([("hex", SdkValue::Text(layerfs_protocol::sdk::hex(&bytes)))])
        }
        SdkValue::List(items) => SdkValue::List(items.into_iter().map(to_hex).collect()),
        SdkValue::Map(fields) => {
            SdkValue::Map(fields.into_iter().map(|(n, v)| (n, to_hex(v))).collect())
        }
        other => other,
    }
}

fn from_hex(value: SdkValue) -> SdkValue {
    match value {
        SdkValue::Map(fields) => {
            if let [(name, SdkValue::Text(text))] = fields.as_slice() {
                if name == "hex" {
                    if let Some(bytes) = unhex(text) {
                        return SdkValue::Bytes(bytes);
                    }
                }
            }
            SdkValue::Map(fields.into_iter().map(|(n, v)| (n, from_hex(v))).collect())
        }
        SdkValue::List(items) => SdkValue::List(items.into_iter().map(from_hex).collect()),
        other => other,
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// The version every entity record carries, `"v": 1` (layout 3, #536 §5).
pub const RECORD_VERSION: i64 = 1;

/// Writes entity record `value` at `path` ([`write_record`]) with its
/// version first, `"v": 1`. When `path` is one of a home's records, the
/// home's generation moves ([`super::generation::recorded`]): the one place
/// a record write moves it, so a record writer adds no call of its own.
pub fn write_entity(path: &Path, value: &SdkValue) -> Result<(), SdkRefusal> {
    write_record(path, &versioned(value))?;
    super::generation::recorded(path);
    Ok(())
}

/// `value` (a record) with `"v": 1` as its first field.
pub fn versioned(value: &SdkValue) -> SdkValue {
    let mut fields = vec![("v".to_owned(), SdkValue::Int(RECORD_VERSION))];
    if let SdkValue::Map(old) = value {
        fields.extend(old.iter().filter(|(n, _)| n != "v").cloned());
    }
    SdkValue::Map(fields)
}

/// `value` (a record) with field `name` set to `field`, added when absent.
pub fn with_field(value: SdkValue, name: &str, field: SdkValue) -> SdkValue {
    let mut fields = match value {
        SdkValue::Map(fields) => fields,
        _ => Vec::new(),
    };
    match fields.iter_mut().find(|(n, _)| n == name) {
        Some((_, slot)) => *slot = field,
        None => fields.push((name.to_owned(), field)),
    }
    SdkValue::Map(fields)
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
