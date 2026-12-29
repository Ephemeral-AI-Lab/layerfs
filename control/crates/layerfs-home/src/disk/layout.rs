//! `layerfs.json`: the home's layout version and its id (#533 step 3).
//!
//! A home holds a `layerfs.json` of this build's layout (#536 §5, Sandboxes
//! at `sandbox/<name>/`). The id is 16 random bytes in hex, written once;
//! the `docker` machine names its containers with it (O33) and backups
//! record it as where they were exported from. A folder that is not such a
//! home, and is not empty, is refused with a fix that moves it aside: this
//! build writes nothing in it. A home that lost its `layerfs.json` but still
//! holds its own data ([`Layout::DataWithoutMarker`]) is refused with the fix
//! that adopts it and never touches the data, and a machine's worker root
//! ([`Layout::WorkerRoot`], [`worker_root_shape`]) by naming the real home
//! instead. A LayerFS root, which keeps its home in `home/` and each client's
//! folder beside it, is refused with a fix that names it as the root, never
//! one that moves it. Reading never changes anything.
use super::paths;
use crate::record::file::{private_dir, read_record, unreadable, write_record};
use crate::reply::outcome::{refused, shell_word, with_fix};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The layout this build writes.
pub const LAYOUT_VERSION: i64 = 5;

/// What `layerfs.json` holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeFile {
    /// The layout version.
    pub layout: i64,
    /// The home's id, 32 hex digits.
    pub id: String,
}

/// Which layout a home has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Layout {
    /// No folder, or one holding only what 2.0's layout allows before its
    /// `layerfs.json` (the home lock, the temporary a marker is renamed
    /// from, the integration folders, `.DS_Store`): a new home.
    Empty,
    /// A folder holding a home's own data (`store/`, `machine/`,
    /// `sandbox/`, `backup/`, `secret/`, `trace/`, `log/`, `incoming/`,
    /// `generation`) and no `layerfs.json`: a home that lost its marker.
    /// It is refused ([`data_without_marker`]) until
    /// `layerfs home init --adopt` writes one, and never written before
    /// (layerfs-project#752, c6).
    DataWithoutMarker,
    /// Not a home of this build: a `layerfs.json` of another layout or one
    /// that cannot be parsed, or anything else in a folder with no
    /// `layerfs.json` that is neither a home's data nor a machine's worker
    /// root. Refused ([`foreign`]) and never written.
    Foreign,
    /// A LayerFS root, not a home ([`is_container`]): no `layerfs.json`,
    /// only folders, none of them one of LayerFS's own names ([`OWN`]), as
    /// `~/.layerfs` holding `home/` and client folders such as `dsh/` is.
    /// Refused ([`container`]) with a fix that names it as the root, and
    /// never written or moved.
    Container,
    /// The current layout, with its `layerfs.json`.
    Current(HomeFile),
    /// A machine's worker root, recognised by its content
    /// ([`worker_root_shape`]), not a home of this build. Refused
    /// ([`worker_root`]) and never written.
    WorkerRoot,
}

/// What a folder with no `layerfs.json` is, from one listing of it
/// (layerfs-project#752, c6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unmarked {
    /// Nothing but what a new home may hold before its marker.
    Empty,
    /// A home's own data beside nothing foreign.
    Data,
    /// Anything else.
    Foreign,
}

/// The home's layout, read only. A `layerfs.json` that cannot be parsed
/// (not JSON, no layout number, or this layout with no 32-hex id) or that
/// names another layout is not a 2.0 home's: [`Layout::Foreign`] (MIG,
/// RC-8). A folder with no `layerfs.json` whose content is a machine's
/// worker root is [`Layout::WorkerRoot`], told before any other decision.
/// A folder with no `layerfs.json` that holds a home's own data is
/// [`Layout::DataWithoutMarker`], told before the empty/foreign one; only
/// what a new home may hold before its marker is [`Layout::Empty`]. Refused
/// only when the system refused the read of `layerfs.json` or the home
/// folder's listing: `Failed` with `unreadable` in its detail
/// ([`unreadable`]), which may be a real 2.0 home.
///
/// Another caller's first call or `home init` may make the home while this
/// one looks. It writes `layerfs.json` before any data, so what the listing
/// found is judged only if there is still no `layerfs.json` after it.
/// `home move` brings `layerfs.json` after the data: a folder it is still
/// filling is judged by what it holds.
pub fn detect(home: &Path) -> Result<Layout, SdkRefusal> {
    if let Some(layout) = marked(home)? {
        return Ok(layout);
    }
    match unmarked(home)? {
        Layout::Empty => Ok(Layout::Empty),
        found => Ok(marked(home)?.unwrap_or(found)),
    }
}

/// The layout `layerfs.json` names, or `None` when there is none.
fn marked(home: &Path) -> Result<Option<Layout>, SdkRefusal> {
    let read = match read_record(&home.join("layerfs.json")) {
        Ok(read) => read,
        Err(refusal) if refusal.detail.get_bool("unreadable") => return Err(refusal),
        // [`record_of`]'s parse failure, which never sets `unreadable`
        Err(_) => return Ok(Some(Layout::Foreign)),
    };
    let Some(value) = read else {
        return Ok(None);
    };
    Ok(Some(match value.get_int("layout") {
        Some(version @ (3 | 4 | LAYOUT_VERSION)) => match parse(&value, version) {
            Some(file) => {
                if version == 3 {
                    super::native_names::check(home)?;
                }
                Layout::Current(file)
            }
            None => Layout::Foreign,
        },
        _ => Layout::Foreign,
    }))
}

/// What a folder with no `layerfs.json` is, by what it holds.
fn unmarked(home: &Path) -> Result<Layout, SdkRefusal> {
    // a worker's root has no `layerfs.json` either: tell it from a
    // folder of another home by what a worker keeps, before deciding
    // it is empty, a home's data or foreign (layerfs-project#752, c5)
    if worker_root_shape(home) {
        return Ok(Layout::WorkerRoot);
    }
    match classify(home).and_then(|unmarked| Ok((unmarked, is_container(home)?))) {
        Ok((Unmarked::Empty, _)) => Ok(Layout::Empty),
        Ok((Unmarked::Data, _)) => Ok(Layout::DataWithoutMarker),
        Ok((Unmarked::Foreign, true)) => Ok(Layout::Container),
        Ok((Unmarked::Foreign, false)) => Ok(Layout::Foreign),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Layout::Empty),
        Err(error) => Err(unreadable(home, &error)),
    }
}

/// LayerFS's own top-level names in a home (the Home README's top-level
/// names): every path it builds there starts with one of them.
pub const OWN: [&str; 12] = [
    "layerfs.json",
    "layerfs.lock",
    "generation",
    "machine",
    "store",
    "sandbox",
    "backup",
    "log",
    "trace",
    "secret",
    "run",
    "tmp",
];

/// The top-level folders the home reserves for integrations (the Home
/// README's top-level names). LayerFS creates none of them, but an
/// integration may make them before the home's first call, as
/// `@layerfs/runtime` does with `runtime/`.
pub const INTEGRATION: [&str; 4] = ["runtime", "job", "stat", "preset"];

/// The top-level entries a home of this build keeps: the data the layout
/// owns. A folder with no `layerfs.json` holding any of them is a home
/// that lost its marker, not an empty or a foreign folder
/// (layerfs-project#752, c6). `generation` is a file; the rest are folders.
const DATA: [&str; 9] = [
    "store",
    "machine",
    "sandbox",
    "backup",
    "secret",
    "trace",
    "log",
    "incoming",
    "generation",
];

/// The entity folders whose records prove a home's data: a home's first call
/// writes its built-in machines' records, so a home that lost its marker
/// keeps at least one of them.
const RECORDED: [&str; 3] = ["machine", "store", "sandbox"];

/// What a folder with no `layerfs.json` holds, from one `read_dir` pass:
/// [`Unmarked::Empty`] when every entry is one a new home may hold before
/// its marker ([`own_name`]); [`Unmarked::Data`] when the entries are those
/// or a [`DATA`] entry, every data entry is a folder (`generation` may be a
/// file), and at least one entity record decodes ([`has_record`]): names
/// alone such as `log/` or `backup/` prove nothing; [`Unmarked::Foreign`]
/// otherwise. Any IO error is the caller's (a home listing the system
/// refuses is [`unreadable`]).
fn classify(home: &Path) -> std::io::Result<Unmarked> {
    let mut data = false;
    for entry in std::fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if own_name(&entry, &name) {
            continue;
        }
        if DATA.contains(&name.as_ref()) {
            if name != "generation" && !entry.path().is_dir() {
                return Ok(Unmarked::Foreign);
            }
            data = true;
            continue;
        }
        return Ok(Unmarked::Foreign);
    }
    Ok(match (data, data && has_record(home)) {
        (_, true) => Unmarked::Data,
        (true, false) => Unmarked::Foreign,
        (false, _) => Unmarked::Empty,
    })
}

/// Whether one `<kind>/<name>/record.json` of [`RECORDED`] decodes as a
/// record. Read only; a read the system refuses proves nothing.
fn has_record(home: &Path) -> bool {
    RECORDED.iter().any(|kind| {
        let Ok(entries) = std::fs::read_dir(home.join(kind)) else {
            return false;
        };
        entries
            .flatten()
            .any(|entry| matches!(read_record(&entry.path().join("record.json")), Ok(Some(_))))
    })
}

/// Whether `entry` is one a new home may hold before its `layerfs.json`:
/// the home lock [`open`] takes first, `layerfs.lock`; the temporary
/// `layerfs.json` is renamed from (`.layerfs.json.<pid>.<n>.tmp`,
/// [`write_record`]), which another process may see mid-write or a killed
/// one may leave; the [`INTEGRATION`] folders; and macOS's `.DS_Store`.
fn own_name(entry: &std::fs::DirEntry, name: &str) -> bool {
    name == "layerfs.lock"
        || name == ".DS_Store"
        || (name.starts_with(".layerfs.json.") && name.ends_with(".tmp"))
        || (INTEGRATION.contains(&name) && entry.path().is_dir())
}

/// Whether `dir` holds a machine's worker root by content (layerfs-project#752,
/// c5): at least one of `store/`, `sandbox/` and the local backends' run
/// root ([`paths::run_root`]); and either a `project.init` folder copy
/// (`incoming/init-*`) or the worker's own log ([`paths::worker_log`]); and
/// none of a home's `trace/` ([`paths::trace_dir`]), `backup/` or
/// `layerfs.json`. The entries are the ones [`paths`] names, so a moved
/// entry cannot make a home look like a worker's root. Any read the system
/// refuses answers `false`: `detect` then reports the folder as it would
/// without this check.
pub fn worker_root_shape(dir: &Path) -> bool {
    let worker_data =
        dir.join("store").is_dir() || dir.join("sandbox").is_dir() || paths::run_root(dir).is_dir();
    if !worker_data {
        return false;
    }
    if !paths::worker_log(dir).is_file() && !has_init_copy(dir) {
        return false;
    }
    !paths::trace_dir(dir).exists()
        && !dir.join("backup").exists()
        && !dir.join("layerfs.json").exists()
}

/// Whether `dir/incoming/` holds a `project.init` folder copy, `init-*`.
fn has_init_copy(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir.join("incoming")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_name().to_string_lossy().starts_with("init-") && entry.path().is_dir()
    })
}

/// The fix for a machine's worker root mistaken for a home: drop the
/// [`ROOT_ENV`](super::root::ROOT_ENV) that names it, so the call opens the
/// default root's home. It never moves or initializes the root.
pub fn worker_root_fix() -> &'static str {
    "unset LAYERFS_ROOT"
}

/// The refusal of a machine's worker root mistaken for a home:
/// `Unsupported`, with [`worker_root_fix`]. Nothing is written.
pub fn worker_root(root: &Path) -> SdkRefusal {
    let refusal = refused(
        "Unsupported",
        format!(
            "{} is a machine's worker root, not a LayerFS home; this build writes nothing in it: point LAYERFS_ROOT at your LayerFS root",
            root.display()
        ),
    );
    with_fix(refusal, worker_root_fix())
}

/// The fix for a home that lost its `layerfs.json`: write the marker for the
/// data that is already there. `--adopt` reads the records for the id, writes
/// `layerfs.json` and audits the home read only; it never moves, rewrites or
/// initializes the data.
pub fn data_without_marker_fix() -> &'static str {
    "layerfs home init --adopt"
}

/// The refusal of a home that lost its `layerfs.json`:
/// `Unsupported`, with [`data_without_marker_fix`]. Nothing is written.
pub fn data_without_marker(home: &Path) -> SdkRefusal {
    let refusal = refused(
        "Unsupported",
        format!(
            "{} holds a LayerFS home's data but no layerfs.json; this build writes nothing in it: adopt it with `layerfs home init --adopt`, or move it aside if you do not want the data",
            home.display()
        ),
    );
    with_fix(refusal, data_without_marker_fix())
}

/// Whether `home`, with no `layerfs.json`, is a LayerFS root rather than
/// a home: it holds only folders (and macOS's `.DS_Store`), at least one,
/// and none of them is one of LayerFS's own names ([`OWN`]). Its home is
/// its `home/`; its other folders are its clients' (`dsh/`, `connect/`).
fn is_container(home: &Path) -> std::io::Result<bool> {
    let mut any = false;
    for entry in std::fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".DS_Store" {
            continue;
        }
        if OWN.contains(&name.as_ref()) || !entry.file_type()?.is_dir() {
            return Ok(false);
        }
        any = true;
    }
    Ok(any)
}

/// The fix for a LayerFS root used as a home: name it as the root.
pub fn container_fix(folder: &Path) -> String {
    let root = folder.display().to_string();
    format!("export {}={}", super::root::ROOT_ENV, shell_word(&root))
}

/// The refusal of a LayerFS root used as a home: `InvalidInput`, with
/// [`container_fix`]. Nothing in it is written or moved.
pub fn container(folder: &Path) -> SdkRefusal {
    let refusal = refused(
        "InvalidInput",
        format!(
            "{} is a LayerFS root, not a home: it keeps its home in {} beside its clients' folders; \
             name it as the root",
            folder.display(),
            folder.join("home").display()
        ),
    );
    with_fix(refusal, container_fix(folder))
}

/// The fix for a folder that is not a home of this build: move it aside,
/// then make a new home at its path. A folder holding a home's data without
/// its marker is not this case ([`data_without_marker`] comes first).
pub fn foreign_fix(home: &Path) -> String {
    let shown = home.display().to_string();
    format!(
        "mv {} {} && layerfs home init",
        shell_word(&shown),
        shell_word(&format!("{shown}.old"))
    )
}

/// The refusal of a folder that is not a home of this build:
/// `Unsupported`, with [`foreign_fix`].
pub fn foreign(home: &Path) -> SdkRefusal {
    let refusal = refused(
        "Unsupported",
        format!(
            "{} is not a LayerFS 2.0 home; this build writes nothing in it: move it aside and make a new home",
            home.display()
        ),
    );
    with_fix(refusal, foreign_fix(home))
}

/// A `layerfs.json` of this layout: its id must be 32 hex digits.
fn parse(value: &SdkValue, layout: i64) -> Option<HomeFile> {
    let id = value.get_text("id")?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| HomeFile {
        layout,
        id: id.to_owned(),
    })
}

/// The home's `layerfs.json`, written for an empty home; any other folder
/// is refused ([`foreign`], or for a machine's worker root [`worker_root`],
/// or for a home that lost its marker [`data_without_marker`]).
pub fn ensure(home: &Path) -> Result<HomeFile, SdkRefusal> {
    ensure_layout::<true>(home)
}

fn ensure_layout<const ADOPT: bool>(home: &Path) -> Result<HomeFile, SdkRefusal> {
    let initial = detect(home)?;
    let expected = match initial {
        Layout::Current(file) if !ADOPT || file.layout == LAYOUT_VERSION => return Ok(file),
        Layout::Current(file) => Some(file.id),
        Layout::Foreign => return Err(foreign(home)),
        Layout::Container => return Err(container(home)),
        Layout::WorkerRoot => return Err(worker_root(home)),
        Layout::DataWithoutMarker => return Err(data_without_marker(home)),
        Layout::Empty => None,
    };
    let _lock = crate::lock::home::take(home)?;
    match detect(home)? {
        Layout::Current(mut file) if expected.as_ref().is_none_or(|id| id == &file.id) => {
            if ADOPT && file.layout != LAYOUT_VERSION {
                file.layout = LAYOUT_VERSION;
                write(home, &file)?;
            }
            Ok(file)
        }
        Layout::Empty if expected.is_none() => create(home),
        Layout::WorkerRoot => Err(worker_root(home)),
        Layout::DataWithoutMarker => Err(data_without_marker(home)),
        Layout::Foreign => Err(foreign(home)),
        Layout::Container => Err(container(home)),
        _ => Err(refused(
            "Unavailable",
            "home identity changed while opening it",
        )),
    }
}

/// The home ready for calls, as every call opens it first: created under
/// the home lock when empty, any other folder refused ([`foreign`], for a
/// machine's worker root [`worker_root`], or for a home that lost its
/// marker [`data_without_marker`]). Answers its `layerfs.json`.
/// A worker's root this process serves is not a home either: it answers
/// the id its caller sent, and nothing is written.
pub fn open(home: &Path) -> Result<HomeFile, SdkRefusal> {
    open_layout::<true>(home)
}

/// A Windows controller may be talking to an older, live owner. Keep its
/// recognized layout through both reads, including a concurrent first open.
/// An empty home still gets a current marker for the ordinary call log.
#[cfg(windows)]
pub fn open_controller(home: &Path) -> Result<HomeFile, SdkRefusal> {
    open_layout::<false>(home)
}

fn open_layout<const ADOPT: bool>(home: &Path) -> Result<HomeFile, SdkRefusal> {
    if crate::disk::guest::is_root(home) {
        return crate::disk::guest::file(home);
    }
    let file = ensure_layout::<ADOPT>(home)?;
    crate::disk::guest::opened(&file.id);
    Ok(file)
}

/// Writes a new `layerfs.json` with a new id.
pub fn create(home: &Path) -> Result<HomeFile, SdkRefusal> {
    private_dir(home)?;
    let random = crate::record::token::random()?;
    let file = HomeFile {
        layout: LAYOUT_VERSION,
        id: layerfs_protocol::sdk::hex(&random[..16]),
    };
    write(home, &file)?;
    Ok(file)
}

/// Writes `layerfs.json` as `file` says, replacing it whole.
pub fn write(home: &Path, file: &HomeFile) -> Result<(), SdkRefusal> {
    write_record(
        &home.join("layerfs.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(file.layout)),
            ("id", SdkValue::text(&file.id)),
        ]),
    )
}

/// The `layerfs.json` of a home a call has already opened: a worker's root
/// answers its caller's id (`guest`), a current home its file, and a home
/// that lost its marker is refused with the adopt fix. The entities read
/// their home's id here; opening (creating) a home is [`open`], which every
/// call runs first (layerfs-project#104).
pub fn opened(home: &Path) -> Result<HomeFile, SdkRefusal> {
    if crate::disk::guest::is_root(home) {
        return crate::disk::guest::file(home);
    }
    match detect(home)? {
        Layout::Current(file) => Ok(file),
        Layout::WorkerRoot => Err(worker_root(home)),
        Layout::DataWithoutMarker => Err(data_without_marker(home)),
        _ => Err(refused(
            "InvalidInput",
            format!(
                "{} is not an open LayerFS home; a call opens (creates) it first",
                home.display()
            ),
        )),
    }
}
