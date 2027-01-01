//! `file.grep`.
use crate::families::args::{
    invalid, optional_path, paging, snapshot_in, snapshot_target, text, Answer,
};
use crate::filesystem::cache::Cached;
use crate::{
    filesystem::{
        paged::{continuation, query, results},
        root::Snap,
        text::{grep::Options, search},
        tree::{positional, visibility},
    },
    StoreService,
};
use layerfs_content::compare::memo::Memo;
use layerfs_protocol::sdk::SdkValue;

/// `grep(pattern, { branch, commit?, path?, pageSize?, pagePos? })`: literal matches per line in text files.
pub fn grep(service: &StoreService, args: &SdkValue) -> Answer {
    let (stack, reader, name) = snapshot_target(service, args)?;
    // The call's caches, from the root's open on (#818 R4).
    let cached = Cached::new(&reader)?;
    let (snap, saved) = snapshot_in(service, &stack, &cached, name)?;
    let pattern = text(args, "pattern")?;
    if pattern.is_empty() {
        return Err(invalid("pattern is empty"));
    }
    // Most files have no line for the page: each is searched as a whole first.
    let options = Options::of(args, pattern, true)?;
    let path =
        if options.paths.is_empty() || args.get_text("path").is_some_and(|path| !path.is_empty()) {
            Some(optional_path(args)?)
        } else {
            None
        };
    let seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    // One path walk for the call (#818 R3), through its caches and memo.
    let memo = Memo::new(&cached);
    let first = path
        .as_deref()
        .map(|path| visibility::checked(&memo, &snap, path, &seen))
        .transpose()?;
    let filters = search::Filters::of(args)?;
    if args.get("page").is_some() {
        if filters.any() || options.extended {
            return Err(crate::families::args::invalid(
                "page cannot be combined with include, exclude or ignoreCase",
            ));
        }
        let (target_path, target_entry) = match (&path, first) {
            (Some(path), Some(entry)) => (path.as_str(), entry),
            _ => ("/", visibility::checked(&memo, &snap, "/", &seen)?),
        };
        return results::pin(
            &service.store,
            &snap,
            &saved.record,
            &saved.recorded,
            results::grep(
                &service.store,
                &cached,
                memo,
                &snap,
                pattern,
                target_path,
                target_entry,
                &seen,
                query::result_page(args)?,
            ),
        );
    }
    let mut roots = std::collections::BTreeMap::new();
    if let Some((path, entry)) = path.as_ref().zip(first) {
        roots.insert(
            path.clone(),
            crate::filesystem::root::found(&snap, path, entry)?,
        );
    }
    if cached.wide() && options.paths.len() > 1 {
        resolve_paths(&memo, &snap, &seen, &options.paths, &mut roots)?;
    } else {
        for path in &options.paths {
            if roots.contains_key(path) {
                continue;
            }
            let entry = visibility::checked(&memo, &snap, path, &seen)?;
            roots.insert(
                path.clone(),
                crate::filesystem::root::found(&snap, path, entry)?,
            );
        }
    }
    let (limit, pos) = paging(args)?;
    // The keyset fields only continue after a path; without one they would
    // silently restart at the first page.
    let given = |name: &str| {
        args.get(name)
            .is_some_and(|value| !matches!(value, SdkValue::Null | SdkValue::Bool(false)))
    };
    const KEYED: [&str; 8] = [
        "afterRoot",
        "afterSkip",
        "afterSkipped",
        "afterOffset",
        "afterLine",
        "afterFollowing",
        "afterProof",
        "afterDone",
    ];
    if args.get_text("afterPath").is_none() && KEYED.into_iter().any(given) {
        return Err(invalid("afterPath is required with a grep continuation"));
    }
    let resume = match args.get_text("afterPath") {
        Some(after_path) => {
            let skip = match args.get("afterSkip") {
                None | Some(SdkValue::Null) => 0,
                Some(SdkValue::Int(n)) if *n >= 0 => *n as u64,
                Some(_) => return Err(invalid("afterSkip must be a non-negative integer")),
            };
            let skipped = match args.get("afterSkipped") {
                None | Some(SdkValue::Null) => 0,
                Some(SdkValue::Int(n)) if *n >= 0 => *n,
                Some(_) => return Err(invalid("afterSkipped must be a non-negative integer")),
            };
            let offset = match args.get("afterOffset") {
                None | Some(SdkValue::Null) => None,
                Some(SdkValue::Int(n)) if *n >= 0 => Some(*n as u64),
                Some(_) => return Err(invalid("afterOffset must be a non-negative integer")),
            };
            let line = match args.get("afterLine") {
                None | Some(SdkValue::Null) => None,
                Some(SdkValue::Int(n)) if *n >= 1 => Some(*n as u64),
                Some(_) => return Err(invalid("afterLine must be a positive integer")),
            };
            let following = match args.get("afterFollowing") {
                None | Some(SdkValue::Null) => 0,
                Some(SdkValue::Int(n))
                    if (0..=crate::filesystem::text::grep::MAX_CONTEXT as i64).contains(n) =>
                {
                    *n as usize
                }
                Some(_) => {
                    return Err(invalid(format!(
                        "afterFollowing must be 0 to {}",
                        crate::filesystem::text::grep::MAX_CONTEXT
                    )))
                }
            };
            let done = match args.get("afterDone") {
                None | Some(SdkValue::Null) => false,
                Some(SdkValue::Bool(done)) => *done,
                Some(_) => return Err(invalid("afterDone must be a boolean")),
            };
            if offset.is_some() != line.is_some() {
                return Err(invalid("afterOffset and afterLine must be given together"));
            }
            if following > 0 && offset.is_none() {
                return Err(invalid("afterFollowing requires afterOffset and afterLine"));
            }
            if done && (offset.is_some() || following > 0) {
                return Err(invalid(
                    "afterDone cannot be combined with in-file offset resume",
                ));
            }
            if given("afterSkip") && (done || offset.is_some()) {
                return Err(invalid(
                    "afterSkip cannot be combined with afterOffset or afterDone",
                ));
            }
            if offset.is_none() && given("afterProof") {
                return Err(invalid("afterProof requires afterOffset and afterLine"));
            }
            if let (Some(offset), Some(line)) = (offset, line) {
                let proof = args
                    .get_text("afterProof")
                    .ok_or_else(|| invalid("in-file grep continuation requires afterProof"))?;
                let state = SdkValue::map([
                    ("path", SdkValue::text(after_path)),
                    ("root", SdkValue::opt_text(args.get_text("afterRoot"))),
                    ("skipped", SdkValue::Int(skipped)),
                    ("offset", SdkValue::Int(offset as i64)),
                    ("line", SdkValue::Int(line as i64)),
                    ("following", SdkValue::Int(following as i64)),
                ]);
                if !continuation::verified(
                    &service.store,
                    &proof_input(&snap, args, &state),
                    proof,
                )? {
                    return Err(invalid("afterProof does not match the grep continuation"));
                }
            }
            Some(positional::GrepResume {
                root: args.get_text("afterRoot"),
                path: after_path,
                skip,
                skipped,
                offset,
                line,
                following,
                done,
            })
        }
        None => None,
    };
    let mut answer = positional::grep(
        &cached,
        memo,
        &snap,
        pattern,
        path.as_deref(),
        roots,
        &seen,
        &filters,
        &options,
        limit,
        pos,
        resume,
    )?;
    if let SdkValue::Map(fields) = &mut answer {
        if let Some((_, state)) = fields.iter_mut().find(|(name, _)| name == "nextResume") {
            if state.get_int("offset").is_some() {
                let proof = continuation::sign(&service.store, &proof_input(&snap, args, state))?;
                if let SdkValue::Map(fields) = state {
                    fields.push(("proof".to_owned(), SdkValue::Text(proof)));
                }
            }
        }
    }
    results::pin(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
        Ok(answer),
    )
}

/// Resolves multiple grep root paths level-by-level in one directory wave per
/// depth while preserving sequential `paths` refusal precedence.
fn resolve_paths(
    memo: &Memo<'_>,
    snap: &Snap,
    seen: &visibility::Visibility,
    paths: &[String],
    roots: &mut std::collections::BTreeMap<
        String,
        layerfs_content::filesystem::tree::entries::EntryFacts,
    >,
) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
    use layerfs_content::filesystem::name::path::PathName;
    use layerfs_content::filesystem::tree::directory::read::{
        lookup_directories, DirectoryReadWork,
    };
    use layerfs_content::filesystem::tree::entries::EntryFacts;
    use layerfs_content::filesystem::tree::pages::DirectoryRoot;
    use layerfs_content::object::inode_leaf::InodeKind;
    use std::collections::HashSet;

    let mut todo: Vec<&str> = Vec::new();
    let mut queued: HashSet<&str> = HashSet::new();
    for p in paths {
        if !roots.contains_key(p.as_str()) && queued.insert(p.as_str()) {
            todo.push(p.as_str());
        }
    }
    if todo.is_empty() {
        return Ok(());
    }
    let root_serial = snap.tree.root_serial();
    let root_value = snap
        .tree
        .value(memo, root_serial)
        .map_err(crate::lookup::content)?
        .ok_or_else(|| crate::lookup::failed("bound inode record"))?;
    let parts: Vec<Vec<&str>> = todo
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let mut results: Vec<
        Option<
            Result<
                Option<layerfs_content::filesystem::tree::entries::EntryFacts>,
                layerfs_protocol::sdk::SdkRefusal,
            >,
        >,
    > = (0..todo.len()).map(|_| None).collect();
    let mut active: Vec<(usize, DirectoryRoot)> = Vec::new();
    for (idx, &p) in todo.iter().enumerate() {
        if parts[idx].is_empty() {
            let entry = EntryFacts {
                serial: root_serial,
                value: root_value,
            };
            results[idx] = Some(match visibility::refuse(p, seen) {
                Some(refusal) => Err(refusal),
                None => Ok(Some(entry)),
            });
        } else if root_value.kind != InodeKind::Directory {
            results[idx] = Some(Ok(None));
        } else {
            active.push((idx, DirectoryRoot(root_value.content_root)));
        }
    }
    let mut first_open = 0usize;
    let mut depth = 0usize;
    loop {
        while first_open < todo.len() && results[first_open].is_some() {
            let p = todo[first_open];
            match results[first_open].take().unwrap() {
                Ok(entry) => {
                    roots.insert(
                        p.to_owned(),
                        crate::filesystem::root::found(snap, p, entry)?,
                    );
                    first_open += 1;
                }
                Err(refusal) => return Err(refusal),
            }
        }
        if first_open == todo.len() || active.is_empty() {
            break;
        }
        let mut demands: Vec<(DirectoryRoot, PathName)> = Vec::with_capacity(active.len());
        let mut asked: Vec<(usize, PathName, bool)> = Vec::with_capacity(active.len());
        let mut next_active: Vec<(usize, DirectoryRoot)> = Vec::new();
        for (idx, dir_root) in active.drain(..) {
            let p = todo[idx];
            let comp = parts[idx][depth];
            let more = depth + 1 < parts[idx].len();
            match PathName::new(comp) {
                Err(_) => results[idx] = Some(Err(invalid(format!("`{p}` is not valid")))),
                Ok(name) => {
                    demands.push((dir_root, name.clone()));
                    asked.push((idx, name, more));
                }
            }
        }
        if !demands.is_empty() {
            let bound = lookup_directories(memo, &demands, &mut DirectoryReadWork::default())
                .map_err(crate::lookup::content)?;
            let serials: Vec<u64> = bound.iter().copied().flatten().collect();
            let mut values = snap
                .tree
                .values(memo, &serials)
                .map_err(crate::lookup::content)?
                .into_iter();
            for ((idx, name, more), child) in asked.into_iter().zip(bound) {
                let p = todo[idx];
                let Some(serial) = child else {
                    results[idx] = Some(Ok(None));
                    continue;
                };
                let value = values
                    .next()
                    .flatten()
                    .ok_or_else(|| crate::lookup::failed("bound inode record"))?;
                if more {
                    if value.kind == InodeKind::Symlink {
                        results[idx] = Some(Err(invalid(format!(
                            "`{}` is a symlink; `{p}` cannot be resolved",
                            name.as_str()
                        ))));
                    } else if value.kind != InodeKind::Directory {
                        results[idx] = Some(Ok(None));
                    } else {
                        next_active.push((idx, DirectoryRoot(value.content_root)));
                    }
                } else {
                    let entry = EntryFacts { serial, value };
                    results[idx] = Some(match visibility::refuse(p, seen) {
                        Some(refusal) => Err(refusal),
                        None => Ok(Some(entry)),
                    });
                }
            }
        }
        active = next_active;
        depth += 1;
    }
    Ok(())
}

/// The bytes a grep offset proof authenticates: a BLAKE3 digest of the
/// snapshot, the call's filters and the position. Neither the control record
/// limit nor the authenticator's 16 KiB payload limit applies to the filters,
/// so a request with many `paths` can still resume inside a file.
fn proof_input(snap: &Snap, args: &SdkValue, state: &SdkValue) -> Vec<u8> {
    const FILTERS: [&str; 12] = [
        "path",
        "paths",
        "pattern",
        "exclude",
        "include",
        "ignoreCase",
        "fixed",
        "filesOnly",
        "count",
        "extended",
        "before",
        "after",
    ];
    let positions = ["root", "path", "skipped", "offset", "line", "following"];
    let mut out = b"file.grep.offset.v3".to_vec();
    canonical(&SdkValue::Bytes(snap.node.as_slice().to_vec()), &mut out);
    for name in FILTERS {
        canonical(args.get(name).unwrap_or(&SdkValue::Null), &mut out);
    }
    for name in positions {
        let value = match name {
            "following" => SdkValue::Int(state.get_int(name).unwrap_or(0)),
            _ => state.get(name).cloned().unwrap_or_default(),
        };
        canonical(&value, &mut out);
    }
    // The digest only compresses the input under the authenticator's 16 KiB
    // payload limit; the keyed query MAC gives the proof its authenticity.
    let mut digest = b"file.grep.offset.v3".to_vec();
    digest.extend_from_slice(layerfs_content::ObjectId::for_bytes(&out).as_bytes());
    digest
}

/// One unambiguous encoding of a value: a type byte, then lengths before contents.
fn canonical(value: &SdkValue, out: &mut Vec<u8>) {
    fn bytes(tag: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(body);
    }
    match value {
        SdkValue::Null => out.push(0),
        SdkValue::Bool(flag) => out.extend_from_slice(&[1, u8::from(*flag)]),
        SdkValue::Int(n) => bytes(2, &n.to_le_bytes(), out),
        SdkValue::Text(text) => bytes(3, text.as_bytes(), out),
        SdkValue::Bytes(raw) => bytes(4, raw, out),
        SdkValue::List(items) => {
            bytes(5, &[], out);
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            items.iter().for_each(|item| canonical(item, out));
        }
        SdkValue::Map(fields) => {
            bytes(6, &[], out);
            out.extend_from_slice(&(fields.len() as u64).to_le_bytes());
            for (name, item) in fields {
                bytes(3, name.as_bytes(), out);
                canonical(item, out);
            }
        }
    }
}
