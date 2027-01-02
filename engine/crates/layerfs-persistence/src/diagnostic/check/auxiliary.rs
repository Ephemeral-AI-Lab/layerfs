//! Complete auxiliary-block and whole-file-digest verification.
use super::super::{emit, reader::Reader, view::View, Observation, Options, Outcome};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use layerfs_content::ObjectId;
use layerfs_storage::{port::PersistenceError, StorageError};
use layerfs_telemetry::timer::Timing;

pub(super) fn run(
    view: &dyn View,
    reader: Option<&Reader<'_>>,
    mut pipeline: Option<&mut super::super::pipeline::Pipeline<'_>>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let (mut group, mut sequence, mut checked, mut failed) = (-1i64, -1i64, 0u64, 0u64);
    loop {
        options.check()?;
        let rows=view.query("SELECT grp,seq,CASE WHEN blob_length(body) BETWEEN 0 AND 4000 THEN body ELSE NULL END FROM binding_hint_block WHERE grp>?1 OR (grp=?1 AND seq>?2) ORDER BY grp,seq LIMIT 64",vec![Param::I64(group),Param::I64(sequence)])?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            group = row.get(0)?;
            sequence = row.get(1)?;
            checked += 1;
            let result = row
                .get::<Vec<u8>>(2)
                .and_then(|body| crate::storage::blocks::hints::decode(group, &body));
            if result.is_err() {
                failed += 1;
                emit(observer,"store.advisory.binding_hints",Outcome::Fail,format!("binding hint block {group}/{sequence}: invalid framing/checksum; advisory hint damage does not establish namespace loss"));
            }
        }
    }
    emit(observer,"store.advisory.binding_hints.summary",if failed==0{Outcome::Pass}else{Outcome::Fail},format!("{checked} standalone binding hint blocks checked, including unused hints; {failed} failed"));
    signatures(view, options, observer)?;
    let (mut after, mut length, mut digests, mut stale, mut damaged) =
        (Vec::<u8>::new(), -1i64, 0u64, 0u64, 0u64);
    let mut incomplete = false;
    super::catalog::check(view,options,observer,"store.advisory.file_digests.shape","SELECT count(*) FROM file_digest WHERE blob_length(digest)!=32 OR blob_length(root)!=32 OR length<0","malformed digest-hint key/root/length rows; invalid widths are counted before extraction")?;
    loop {
        options.check()?;
        let rows=view.query("SELECT digest,length,root FROM file_digest WHERE blob_length(digest)=32 AND blob_length(root)=32 AND (digest>?1 OR (digest=?1 AND length>?2)) ORDER BY digest,length LIMIT 64",vec![Param::Bytes(after.clone()),Param::I64(length)])?;
        if rows.is_empty() {
            break;
        }
        let mut parsed = Vec::with_capacity(rows.len());
        let mut root_ids = Vec::with_capacity(rows.len());
        for row in rows {
            after = row.get(0)?;
            length = row.get(1)?;
            let root = row.get::<Vec<u8>>(2)?;
            let oid = ObjectId::from_bytes(&root).ok();
            if let Some(id) = oid {
                root_ids.push(id);
            }
            parsed.push((after.clone(), length, root, oid));
        }
        // Batch locate via per-row diagnostic lookup so one bad row does not abort the page.
        let mut locations = super::super::reader::Locations::default();
        if !root_ids.is_empty() {
            let mut unique = root_ids.clone();
            unique.sort_unstable();
            unique.dedup();
            locations.fetch_shared(
                view.content(),
                &unique,
                options,
                reader.and_then(|r| r.shared_locations()).as_ref(),
            );
        }
        let mut outcomes: Vec<Option<Result<(), StorageError>>> =
            (0..parsed.len()).map(|_| None).collect();
        let mut live = Vec::new();
        for (idx, (digest, len, _, oid)) in parsed.iter().enumerate() {
            options.check()?;
            digests += 1;
            if digest.len() != 32 || *len < 0 {
                outcomes[idx] = Some(Err(StorageError::Integrity(
                    "digest/length fields malformed",
                )));
                continue;
            }
            let Some(id) = *oid else {
                outcomes[idx] = Some(Err(StorageError::Integrity("digest root malformed")));
                continue;
            };
            match locations.get(&id) {
                Some(Err(PersistenceError::Malformed)) => {
                    options.check()?;
                    // PG diagnostic_rows LEFT JOINs pack, so probe via ordinary
                    // INNER JOIN locate only on Malformed to keep missing-pack rows stale.
                    let mut probe = Vec::new();
                    if let Err(err) = view.locate(&[id], &mut probe) {
                        outcomes[idx] = Some(Err(StorageError::from(err)));
                        continue;
                    }
                    if probe.is_empty() {
                        stale += 1;
                        outcomes[idx] = Some(Ok(()));
                        continue;
                    }
                }
                Some(Err(err)) => {
                    outcomes[idx] = Some(Err(StorageError::from(err.clone())));
                    continue;
                }
                None | Some(Ok(super::super::reader::LocatorMatch { first: None, .. })) => {
                    stale += 1;
                    outcomes[idx] = Some(Ok(()));
                    continue;
                }
                Some(Ok(_)) => {}
            }
            if reader.is_some() {
                live.push((idx, digest.clone(), *len, id));
            } else {
                outcomes[idx] = Some(Ok(()));
            }
        }
        let check_digest =
            |r: &Reader<'_>, digest: &[u8], len: i64, id: ObjectId| -> Result<(), StorageError> {
                let (actual, bytes) = Timing::disabled("diagnostic.digest", |timing| {
                    layerfs_content::file::content_digest(r, id, timing.child("read"))
                })
                .0?;
                if actual.as_slice() != digest || bytes != len as u64 {
                    return Err(StorageError::Integrity(
                        "whole-content digest or logical length differs from referenced file",
                    ));
                }
                Ok(())
            };
        if let (Some(p), Some(_)) = (pipeline.as_deref_mut(), reader) {
            if p.is_remote() && !live.is_empty() {
                let mut pending = std::collections::VecDeque::new();
                for chunk in live.chunks(8) {
                    options.check()?;
                    let window = super::super::pipeline::Window::default();
                    p.poll_ready(&mut pending);
                    while !pending.is_empty()
                        && (pending.len() >= super::super::pipeline::MAX_PENDING
                            || !p.can_fit(&window))
                    {
                        let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
                        for (idx, res) in p.receive(ticket)? {
                            outcomes[idx] = Some(res);
                        }
                    }
                    let chunk = chunk.to_vec();
                    pending.push_back(p.submit(window, move |state, _, options| {
                        let mut out = Vec::with_capacity(chunk.len());
                        for (idx, digest, len, id) in chunk {
                            options.check()?;
                            let res = check_digest(state.reader, &digest, len, id);
                            options.check()?;
                            out.push((idx, res));
                        }
                        Ok(out)
                    })?);
                }
                for ticket in pending {
                    for (idx, res) in p.receive(ticket)? {
                        outcomes[idx] = Some(res);
                    }
                }
            } else if let Some(reader) = reader {
                for (idx, digest, len, id) in live {
                    options.check()?;
                    outcomes[idx] = Some(check_digest(reader, &digest, len, id));
                }
            }
        } else if let Some(reader) = reader {
            for (idx, digest, len, id) in live {
                options.check()?;
                outcomes[idx] = Some(check_digest(reader, &digest, len, id));
            }
        }
        for ((_, _, root, _), outcome) in parsed.iter().zip(outcomes) {
            options.check()?;
            if let Some(Err(error)) = outcome {
                let outcome = super::super::observation::storage_outcome(&error);
                if outcome == Outcome::Fail {
                    damaged += 1;
                } else {
                    incomplete = true;
                }
                observer(
                    Observation::new(
                        "store.advisory.file_digests",
                        outcome,
                        format!("file digest root {}: {error}", hex(root)),
                    )
                    .for_object(root, None),
                );
            }
        }
    }
    emit(observer,"store.advisory.file_digests.summary",if damaged>0{Outcome::Fail}else if incomplete{Outcome::Unknown}else{Outcome::Pass},format!("{digests} digest records {}; {stale} legitimately stale/unsaved roots; {damaged} damaged hints",if reader.is_some(){"fully streamed and compared where root exists"}else{"metadata checked; quick mode excludes logical-byte digest recomputation"}));
    Ok(())
}
use layerfs_content::object::hex::hex;

fn signatures(
    view: &dyn View,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    options.check()?;
    let rows=match view.query("SELECT slot,stamp,CASE WHEN blob_length(object_id)=32 THEN object_id END,CASE WHEN blob_length(signature)=32 THEN signature END FROM content_signature ORDER BY slot LIMIT 8193",vec![]){
        Ok(rows)=>rows,Err(error)=>{emit(observer,"store.advisory.signatures",if error==BackendError::Integrity{Outcome::Fail}else{Outcome::Unknown},"signature accelerator could not be decoded/read; typed availability failures do not establish corruption");return Ok(());}
    };
    let mut failed = 0;
    if rows.len() > 8192 {
        failed += 1;
    }
    for row in &rows {
        options.check()?;
        let valid = (|| -> Result<(), BackendError> {
            let slot: i64 = row.get(0)?;
            let stamp: i64 = row.get(1)?;
            let id: Vec<u8> = row.get(2)?;
            let signature: Vec<u8> = row.get(3)?;
            if !(0..8192).contains(&slot)
                || stamp <= 0
                || (stamp - 1) % 8192 != slot
                || id.len() != 32
                || signature.len() != 32
            {
                return Err(BackendError::Integrity);
            }
            Ok(())
        })();
        if valid.is_err() {
            failed += 1;
        }
    }
    emit(observer,"store.advisory.signatures",if failed==0{Outcome::Pass}else{Outcome::Fail},format!("{} bounded signature-ring rows decoded; {failed} invalid; fixed-width blobs bounded inside SQL",rows.len()));
    Ok(())
}
