//! Test-only helpers for the per-run `.lfs-rebuild-*` scratch files and the
//! v1 `<store>.compact-op` marker. Nothing here touches product source.
#![allow(dead_code)]
use std::path::{Path, PathBuf};

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub fn hex(bytes: &[u8]) -> String {
    layerfs_content::object::hex::hex(bytes)
}

pub fn op_path(store: &Path) -> PathBuf {
    with_suffix(store, ".compact-op")
}

pub fn read_op_text(store: &Path) -> String {
    std::fs::read_to_string(op_path(store)).expect("the .compact-op marker reads")
}

pub fn op_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (k, value) = line.split_once('=')?;
        (k == key).then_some(value)
    })
}

pub fn assert_raw_phase_compact(store: &Path) {
    let text = read_op_text(store);
    let phases: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("phase="))
        .collect();
    assert_eq!(phases, vec!["phase=compact"], "raw marker phase: {text}");
}

/// The scope is specific to the raw basename and catalog, including for
/// copies of one catalog stored beside each other under different names.
pub fn scope(store: &Path, catalog: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(catalog);
    hasher.update(store.file_name().unwrap().as_encoded_bytes());
    hex(&hasher.finalize().as_bytes()[..16])
}

/// Every scratch-shaped entry in this fixture, including malformed and
/// foreign names. Filtering to this Store would hide unintended deletions.
pub fn rebuild_entries(store: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = std::fs::read_dir(store.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .as_encoded_bytes()
                .starts_with(b".lfs-rebuild-")
        })
        .collect();
    found.sort();
    found
}

/// The `.db` fresh target candidates and `.visited` scratch candidates left beside `store`.
pub fn scratch_main(store: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut targets = Vec::new();
    let mut visits = Vec::new();
    for path in rebuild_entries(store) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".db") {
            targets.push(path);
        } else if name.ends_with(".visited") {
            visits.push(path);
        }
    }
    (targets, visits)
}

/// The single staged `.db` file of a stopped build.
pub fn staged_target(store: &Path) -> PathBuf {
    let (targets, _) = scratch_main(store);
    assert_eq!(
        targets.len(),
        1,
        "expected one staged .db target beside {}",
        store.display()
    );
    targets.into_iter().next().unwrap()
}

/// The single `.visited` scratch file of a run that reached its sink.
pub fn staged_visited(store: &Path) -> PathBuf {
    let (_, visits) = scratch_main(store);
    assert_eq!(
        visits.len(),
        1,
        "expected one .visited scratch beside {}",
        store.display()
    );
    visits.into_iter().next().unwrap()
}

pub fn nonce_of(path: &Path) -> String {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let stem = name
        .strip_suffix(".db")
        .or_else(|| name.strip_suffix(".visited"))
        .expect("scratch extension");
    stem.rsplit('-').next().expect("nonce segment").to_owned()
}

pub fn scratch_name(
    store: &Path,
    scope: &str,
    op_hex: &str,
    nonce_hex: &str,
    ext: &str,
) -> PathBuf {
    store.with_file_name(format!(".lfs-rebuild-{scope}-{op_hex}-{nonce_hex}.{ext}"))
}

/// A complete legacy v1 `<store>.compact-op` text with the given phase and no
/// `installed` block; optional lines (`owner_pid_namespace`, `returned`) are
/// present and can be removed with [`without_line`].
pub fn legacy_op_text(
    op: [u8; 16],
    generation: i64,
    phase: &str,
    catalog_id: &[u8],
    owner_pid: Option<u32>,
) -> String {
    let zeros = "00".repeat(32);
    format!(
        "version=1\nop_id={}\ngeneration={generation}\nphase={phase}\nstarted_ms=1234\n\
owner_pid={}\nowner_pid_start=\nowner_pid_boot=\nowner_pid_namespace=\n\
catalog_id={}\nnext_history_serial=5\nnext_pack_id=6\nnext_ordinal=7\n\
mark_serial=4\nmark_pack_id=6\nmark_digest={zeros}\nmark_totals=1,2,3,4\nmark_stamp=9\n\
history_rows=10\nlive_heads_digest={zeros}\nreturned=0\n",
        hex(&op),
        owner_pid.map_or_else(String::new, |pid| pid.to_string()),
        hex(catalog_id),
    )
}

pub fn without_line(text: &str, key: &str) -> String {
    let prefix = format!("{key}=");
    let mut out = String::new();
    for line in text.lines() {
        if !line.starts_with(&prefix) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn append_installed(
    text: &str,
    dead: u64,
    logical: u64,
    reusable: u64,
    shrink: u64,
    peak_temp: u64,
    total: u64,
) -> String {
    let mut out = text.to_owned();
    out.push_str(&format!(
        "installed=1\ninstalled_dead={dead}\ninstalled_logical={logical}\n\
installed_reusable={reusable}\ninstalled_shrink={shrink}\ninstalled_peak_temp={peak_temp}\n\
installed_total={total}\ninstalled_kept_dead=0\ninstalled_kept_delta=0\n\
installed_kept_inode=0\ninstalled_kept_capped=0\ninstalled_kept_refs=\n"
    ));
    out
}
