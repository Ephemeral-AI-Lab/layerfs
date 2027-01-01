//! Opt-in matching-result pages, with explicit replay, payload and reply admission.
use super::{
    super::{
        cache::{self, Cached},
        facts,
        root::{self, Snap},
        text::search,
        tree::{visibility::Visibility, walk},
    },
    boundaries::{self, Boundary, Key},
    query::{self, ResultPage, Work},
};
use crate::{history::saved, lookup as args, store::Store};
use layerfs_content::{
    compare::Memo,
    file::FileView,
    filesystem::tree::entries::{join, EntryFacts},
    filesystem::{
        name::path::PathName,
        tree::{
            directory::read::{list_after, list_after_bytes_ahead, DirectoryReadWork},
            pages::DirectoryRoot,
        },
    },
    merge::Rule,
    object::{inode_leaf::InodeKind, IdentityMap},
    AuthenticatedObjects,
};
use layerfs_protocol::sdk::SdkValue;
use std::sync::Arc;

/// Every saved read publishes its exact immutable anchor, including legacy
/// calls, built from the node's record the resolve kept (#818 R2).
pub fn pin(
    store: &Arc<Store>,
    snap: &Snap,
    record: &args::NodeRecord,
    recorded: &Option<Option<String>>,
    answer: args::Answer,
) -> args::Answer {
    super::reply::finish(pinned_fields(store, snap, record, recorded, answer)?)
}

pub fn pinned_fields(
    store: &Arc<Store>,
    snap: &Snap,
    record: &args::NodeRecord,
    recorded: &Option<Option<String>>,
    answer: args::Answer,
) -> Result<Vec<(String, SdkValue)>, layerfs_protocol::sdk::SdkRefusal> {
    let SdkValue::Map(mut fields) = answer? else {
        return Err(args::failed("saved read response must be a map"));
    };
    let at = saved::reference_of(store, snap.node, record, recorded.as_ref())?;
    fields.push(("at".into(), at));
    Ok(fields)
}

fn finish(
    snap: &Snap,
    path: &str,
    page: ResultPage,
    items: Vec<SdkValue>,
    more: bool,
    skipped: i64,
) -> args::Answer {
    let mut fields = root::header(snap, path);
    fields.extend([
        ("items", SdkValue::List(items)),
        ("hasMore", SdkValue::Bool(more)),
        ("page", SdkValue::Int(page.number as i64)),
        ("pageSize", SdkValue::Int(page.limit as i64)),
        ("skipped", SdkValue::Int(skipped)),
    ]);
    let answer = root::answer(fields)?;
    if facts::value_bytes(&answer) + 512 > super::super::text::window::BYTES {
        return Err(query::capacity(
            "matching page exceeds reply budget; reduce page_size",
        ));
    }
    Ok(answer)
}

fn exhausted(cached: &Option<Option<Boundary>>) -> bool {
    cached
        .as_ref()
        .is_some_and(|value| value.as_ref().is_none_or(|boundary| boundary.exhausted))
}

fn key(snap: &Snap, mode: &'static str, path: &str, pattern: &str, page: ResultPage) -> Key {
    Key {
        node: snap.node,
        mode,
        path: path.to_owned(),
        pattern: pattern.to_owned(),
        size: page.limit,
        page: page.number,
    }
}
struct Output {
    items: Vec<SdkValue>,
    more: bool,
    skipped: i64,
    last: Option<Boundary>,
}
impl Output {
    fn empty(skipped: i64) -> Self {
        Self {
            items: Vec::new(),
            more: false,
            skipped,
            last: None,
        }
    }
}
fn complete(
    store: &Arc<Store>,
    mut key: Key,
    snap: &Snap,
    path: &str,
    page: ResultPage,
    output: Output,
) -> args::Answer {
    let Output {
        items,
        more,
        skipped,
        last,
    } = output;
    let answer = finish(snap, path, page, items, more, skipped)?;
    key.page += 1;
    boundaries::keep(
        store,
        key,
        if more {
            last
        } else {
            Some(Boundary {
                path: String::new(),
                line: 0,
                skipped,
                exhausted: true,
            })
        },
    );
    Ok(answer)
}

/// Indexed name boundaries make sequential pages independent of preceding names.
pub fn list(
    store: &Arc<Store>,
    cached: &Cached,
    snap: &Snap,
    path: &str,
    entry: Option<EntryFacts>,
    visibility: &Visibility,
    page: ResultPage,
) -> args::Answer {
    let key = key(snap, "list", path, "", page);
    let boundary = boundaries::find(store, &key);
    let dir = root::found(snap, path, entry)?;
    if dir.value.kind != InodeKind::Directory {
        return Err(args::refuse(
            "NotDirectory",
            "expected a directory",
            SdkValue::Null,
        ));
    }
    if exhausted(&boundary) {
        return complete(store, key, snap, path, page, Output::empty(0));
    }
    let skip = if boundary.is_some() { 0 } else { page.skip };
    let mut after = boundary
        .as_ref()
        .and_then(|v| v.as_ref())
        .map(|b| PathName::new(&b.path).map_err(|_| args::invalid("cached directory boundary")))
        .transpose()?;
    let (mut work, mut seen, mut items, mut more, mut last) =
        (Work::default(), 0u64, Vec::new(), false, None);
    let wide = cached.wide();
    'windows: loop {
        let batch = if wide {
            list_after_bytes_ahead(
                cached,
                DirectoryRoot(dir.value.content_root),
                after.as_ref().map(PathName::as_bytes),
                walk::WIDE_DIRECTORY_WINDOW,
                8192,
                &mut DirectoryReadWork::default(),
            )
        } else {
            list_after(
                cached,
                DirectoryRoot(dir.value.content_root),
                after.as_ref(),
                64,
                8192,
                &mut DirectoryReadWork::default(),
            )
        }
        .map_err(args::content)?;
        let mut selected = Vec::new();
        for (name, serial) in &batch.entries {
            if visibility.hidden(&join(path, name)).is_some() {
                continue;
            }
            work.step()?;
            if seen < skip {
                seen += 1;
                continue;
            }
            if items.len() + selected.len() == page.limit {
                more = true;
                break;
            }
            selected.push((name, *serial));
        }
        let serials = selected
            .iter()
            .map(|(_, serial)| *serial)
            .collect::<Vec<_>>();
        let values = snap.tree.values(cached, &serials).map_err(args::content)?;
        for ((name, serial), value) in selected.into_iter().zip(values) {
            let value = value.ok_or_else(|| args::failed("missing bound inode"))?;
            last = Some(Boundary {
                path: name.as_str().to_owned(),
                line: 0,
                skipped: 0,
                exhausted: false,
            });
            items.push(SdkValue::map([
                ("name", SdkValue::text(name.as_str())),
                ("path", SdkValue::text(join(path, name))),
                ("type", SdkValue::text(root::kind_name(value.kind))),
                ("inode", SdkValue::Int(serial as i64)),
            ]));
        }
        if more {
            break 'windows;
        }
        match batch.continuation {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    complete(
        store,
        key,
        snap,
        path,
        page,
        Output {
            items,
            more,
            skipped: 0,
            last,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn glob<'a>(
    store: &Arc<Store>,
    memo: Memo<'a>,
    snap: &'a Snap,
    pattern: &str,
    path: &str,
    entry: Option<EntryFacts>,
    visibility: &Visibility,
    page: ResultPage,
    wide: bool,
) -> args::Answer {
    let key = key(snap, "glob", path, pattern, page);
    let cached = boundaries::find(store, &key);
    if exhausted(&cached) {
        return complete(store, key, snap, path, page, Output::empty(0));
    }
    let boundary = cached.as_ref().and_then(|v| v.as_ref());
    let narrowed =
        walk::leading(pattern).map(|folders| format!("/{}", folders.trim_end_matches('/')));
    let resume_path = narrowed
        .as_deref()
        .filter(|deeper| deeper.len() > path.len())
        .unwrap_or(path);
    let mut walker = if let Some(b) = boundary {
        if resume_path != path {
            let entry = root::existing(&memo, snap, resume_path)?;
            walk::Walker::from_entry_after(
                memo,
                snap,
                resume_path,
                entry,
                None,
                Some(&b.path),
                false,
            )?
        } else {
            let top = root::found(snap, path, entry)?;
            walk::Walker::from_entry_after(
                memo,
                snap,
                path,
                top,
                walk::leading(pattern),
                Some(&b.path),
                false,
            )?
        }
    } else {
        let top = root::found(snap, path, entry)?;
        walk::Walker::from_entry(memo, snap, path, top, walk::leading(pattern))
    };
    if wide {
        walker = walker.wide();
    }
    let rule = Rule::glob(pattern);
    let skip = if cached.is_some() { 0 } else { page.skip };
    let (mut work, mut seen, mut items, mut more, mut last) =
        (Work::default(), 0u64, Vec::new(), false, None);
    let no_excl = |_: &str| false;
    while let Some((file, entry)) = walker.next_leaving_ref(&no_excl)? {
        if visibility.hidden(file).is_some() {
            continue;
        }
        work.step()?;
        if !rule.matches_path(file) {
            continue;
        }
        if seen < skip {
            seen += 1;
            continue;
        }
        if items.len() == page.limit {
            more = true;
            break;
        }
        last = Some(Boundary {
            path: file.to_owned(),
            line: 0,
            skipped: 0,
            exhausted: false,
        });
        items.push(crate::filesystem::tree::positional::glob_item(file, &entry));
    }
    complete(
        store,
        key,
        snap,
        path,
        page,
        Output {
            items,
            more,
            skipped: 0,
            last,
        },
    )
}

fn prefetch_views(
    cached: &Cached,
    window: &[(String, EntryFacts)],
    bytes: u64,
) -> Result<IdentityMap<FileView>, layerfs_protocol::sdk::SdkRefusal> {
    let mut ids = Vec::new();
    let mut seen: IdentityMap<()> = IdentityMap::default();
    for (_, entry) in window {
        if entry.value.kind == InodeKind::RegularFile
            && seen.insert(entry.value.content_root, ()).is_none()
        {
            ids.push(entry.value.content_root);
        }
    }
    let mut out = IdentityMap::default();
    if ids.len() < 2 || !cached.room(ids.len()) {
        return Ok(out);
    }
    let Some(lengths) = cached.canonical_lengths(&ids).map_err(args::content)? else {
        return Ok(out);
    };
    let cap = bytes.min(cache::ROOT_BYTES as u64) as usize;
    let mut total = 0usize;
    let mut batch = Vec::new();
    for (id, len) in ids.into_iter().zip(lengths) {
        if total.saturating_add(len) > cap {
            break;
        }
        total += len;
        batch.push(id);
    }
    if batch.len() < 2 {
        return Ok(out);
    }
    let each = cached.read_canonical_each(&batch).map_err(args::content)?;
    for (id, read) in batch.into_iter().zip(each) {
        if let Ok(canonical) = read {
            if let Ok(view) = FileView::from_canonical(id, canonical) {
                out.insert(id, view);
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn grep<'a>(
    store: &Arc<Store>,
    cached: &'a Cached,
    memo: Memo<'a>,
    snap: &'a Snap,
    pattern: &str,
    path: &str,
    entry: Option<EntryFacts>,
    visibility: &Visibility,
    page: ResultPage,
) -> args::Answer {
    let key = key(snap, "grep", path, pattern, page);
    let boundary_cache = boundaries::find(store, &key);
    if exhausted(&boundary_cache) {
        let skipped = boundary_cache
            .as_ref()
            .and_then(|v| v.as_ref())
            .map_or(0, |b| b.skipped);
        return complete(store, key, snap, path, page, Output::empty(skipped));
    }
    let boundary = boundary_cache.as_ref().and_then(|v| v.as_ref());
    let top = root::found(snap, path, entry)?;
    let wide = cached.wide();
    let mut walker = walk::Walker::from_entry_after(
        memo,
        snap,
        path,
        top,
        None,
        boundary.map(|b| b.path.as_str()),
        boundary.is_some(),
    )?;
    if wide {
        walker = walker.wide();
    }
    let skip = if boundary_cache.is_some() {
        0
    } else {
        page.skip
    };
    let (mut work, mut found, mut items, mut more, mut skipped, mut bytes, mut last) = (
        Work::default(),
        0u64,
        Vec::new(),
        false,
        boundary.map_or(0, |b| b.skipped),
        16 * 1024 * 1024u64,
        None,
    );
    let mut window: Vec<(String, EntryFacts)> = Vec::new();
    let mut eof = false;
    let no_excl = |_: &str| false;
    while !more && !eof {
        let limit = if wide { cache::WIDE_ROOTS } else { 1 };
        while window.len() < limit {
            match walker.next_leaving_ref(&no_excl)? {
                Some((file, entry)) => {
                    if visibility.hidden(file).is_some() {
                        continue;
                    }
                    window.push((file.to_owned(), entry));
                }
                None => {
                    eof = true;
                    break;
                }
            }
        }
        if window.is_empty() {
            continue;
        }
        let prefetched = if wide && window.len() > 1 {
            prefetch_views(cached, &window, bytes)?
        } else {
            IdentityMap::default()
        };
        for (file, entry) in window.drain(..) {
            work.step()?;
            if entry.value.kind != InodeKind::RegularFile {
                continue;
            }
            let view = prefetched.get(&entry.value.content_root).cloned();
            let result = search::matches_bounded(
                cached,
                &entry,
                view,
                1024,
                pattern,
                false,
                bytes,
                |n, line| {
                    if boundary.is_some_and(|b| b.path == file && n <= b.line) {
                        return Ok(true);
                    }
                    work.step()?;
                    if found < skip {
                        found += 1;
                        return Ok(true);
                    }
                    if items.len() == page.limit {
                        more = true;
                        return Ok(false);
                    }
                    last = Some(Boundary {
                        path: file.clone(),
                        line: n,
                        skipped,
                        exhausted: false,
                    });
                    items.push(SdkValue::map([
                        ("path", SdkValue::text(&file)),
                        ("line", SdkValue::Int(n as i64)),
                        ("text", SdkValue::text(line.text)),
                        ("lineTruncated", SdkValue::Bool(line.truncated)),
                    ]));
                    Ok(true)
                },
            );
            match result {
                Err(e) if e.code == "Binary" => {
                    // Binary scans disclose actual delivered bytes, including the failing window.
                    bytes = bytes.saturating_sub(
                        e.detail.get_int("bytesScanned").unwrap_or(bytes as i64) as u64,
                    );
                    skipped += 1;
                }
                other => {
                    let scan = other?;
                    bytes = bytes.saturating_sub(scan.bytes);
                    if scan.exhausted {
                        return Err(query::capacity(
                            "grep payload query budget reached; narrow the path",
                        ));
                    }
                }
            }
            if more {
                break;
            }
        }
    }
    complete(
        store,
        key,
        snap,
        path,
        page,
        Output {
            items,
            more,
            skipped,
            last,
        },
    )
}
