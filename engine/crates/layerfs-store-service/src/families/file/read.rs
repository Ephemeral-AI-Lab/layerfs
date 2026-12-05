//! `file.read`.
use crate::families::args::{invalid, line, path, snapshot_in, snapshot_target, Answer};
use crate::filesystem::cache::Cached;
use crate::{
    filesystem::{
        paged::{continuation, reply, results},
        root::{Kind, Snap},
        tree::{positional, visibility},
    },
    StoreService,
};
use layerfs_content::compare::memo::Memo;
use layerfs_protocol::sdk::SdkValue;

// Conservative wire/JSON framing for a named field with a 64-character tag.
const NEXT_OFFSET_PROOF_BYTES: usize = "nextOffsetProof".len() + 4 + 5 + 64;

/// One window of a Branch, Commit or Layer's file. The offset proof authenticates
/// the earlier text validation, not just the byte's position after a newline.
pub fn read(service: &StoreService, args: &SdkValue) -> Answer {
    let (stack, reader, name) = snapshot_target(service, args)?;
    // The call's caches, from the root's open on (#818 R4).
    let cached = Cached::new(&reader)?;
    let (snap, saved) = snapshot_in(service, &stack, &cached, name)?;
    let path = path(args, "path")?;
    let start_offset = match args.get("startOffset") {
        None | Some(SdkValue::Null) => None,
        Some(SdkValue::Int(n)) if *n >= 0 => Some(*n as u64),
        Some(_) => return Err(invalid("startOffset must be a non-negative integer")),
    };
    if start_offset.is_some()
        && args.get_text("commit").is_none()
        && !matches!(snap.kind, Kind::Commit | Kind::Layer)
    {
        return Err(invalid("startOffset requires a pinned commit"));
    }
    let proof = match args.get("offsetProof") {
        None | Some(SdkValue::Null) => None,
        Some(SdkValue::Text(value)) => Some(value.as_str()),
        Some(_) => return Err(invalid("offsetProof must be text")),
    };
    match (start_offset, proof) {
        (None | Some(0), None) => {}
        (Some(offset), Some(proof)) if offset > 0 => {
            let line = line(args, "startLine", 1)?;
            if !continuation::verified(
                &service.store,
                &proof_input(&snap, &path, line, offset),
                proof,
            )? {
                return Err(invalid("offsetProof does not match the read continuation"));
            }
        }
        _ => {
            return Err(invalid(
                "positive startOffset and offsetProof must be given together",
            ))
        }
    }
    let seen = visibility::Visibility::load(&service.store, &stack, &snap, saved.removals)?;
    // One path walk for the call (#818 R3), through its caches and memo.
    let memo = Memo::new(&cached);
    let entry = visibility::checked(&memo, &snap, &path, &seen)?;
    let answer = positional::read(
        &cached,
        &snap,
        &path,
        entry,
        line(args, "startLine", 1),
        line(args, "endLine", 9_007_199_254_740_991),
        start_offset,
        crate::families::args::flag(args, "binary", false)?,
    );
    let fields = results::pinned_fields(
        &service.store,
        &snap,
        &saved.record,
        &saved.recorded,
        answer,
    )?;
    // A 64-character tag plus its field name and framing. Authenticate the
    // final continuation after reply admission can shorten the text window.
    let mut answer = reply::finish_reserved(fields, NEXT_OFFSET_PROOF_BYTES)?;
    if let (Some(next), Some(offset)) = (answer.get_int("nextLine"), answer.get_int("nextOffset")) {
        let proof = continuation::sign(
            &service.store,
            &proof_input(&snap, &path, next as u64, offset as u64),
        )?;
        if let SdkValue::Map(fields) = &mut answer {
            fields.push(("nextOffsetProof".into(), SdkValue::Text(proof)));
        }
    }
    Ok(answer)
}

fn proof_input(snap: &Snap, path: &str, line: u64, offset: u64) -> Vec<u8> {
    [
        b"file.read.offset.v1".as_slice(),
        snap.node.as_slice(),
        &line.to_le_bytes(),
        &offset.to_le_bytes(),
        path.as_bytes(),
    ]
    .concat()
}
