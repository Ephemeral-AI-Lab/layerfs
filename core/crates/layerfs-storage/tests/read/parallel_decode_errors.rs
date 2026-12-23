//! Regression tests for the parallel independent-record decode path in
//! `ReadState::read`: pack/group and decode failures must propagate directly
//! without silently falling back to `Resolver`, while `PREFIX` delta records
//! continue to use `Resolver`.

use crate::metadata;
use layerfs_content::file::mapping::encode_chunk_object;
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    encoding::delta::record,
    pack::layout::{self, PackLane},
    port::ObjectKey,
    Storage, StorageError,
};
use std::sync::Arc;

const CHUNK_COUNT: usize = 10;
const CHUNK_PAYLOAD_BYTES: usize = 32 * 1024;

fn noise_chunk(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa076_1d64_78bd_642f;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn compressible_chunk(tag: u8, len: usize) -> Vec<u8> {
    let mut out = vec![tag; len];
    for (idx, byte) in out.iter_mut().enumerate().step_by(257) {
        *byte = tag.wrapping_add((idx / 257) as u8);
    }
    out
}

fn save_chunks(
    payloads: Vec<Vec<u8>>,
) -> (
    Arc<metadata::MemoryMetadata>,
    Vec<FinalizedObject>,
    Vec<ObjectId>,
) {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let writer = Storage::new(metadata.clone()).unwrap();
    let objects: Vec<_> = payloads
        .into_iter()
        .map(|payload| {
            let canonical = encode_chunk_object(&payload).unwrap();
            FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
        })
        .collect();
    let save = writer.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    let ids = objects.iter().map(FinalizedObject::id).collect();
    (metadata, objects, ids)
}

fn record_span(body: &[u8], group_number: usize, record_number: usize) -> (usize, usize) {
    let header = layout::parse_header(body).unwrap();
    assert_eq!(header.lane, PackLane::Chunk);
    let view = layout::group_view(body, header, group_number).unwrap();
    let group = &body[view.start..view.end];
    let count = u32::from_le_bytes(group[..4].try_into().unwrap()) as usize;
    let ends = &group[4..4 + 4 * count];
    let (start, end) = layout::record_range(count, ends, group.len(), record_number).unwrap();
    (view.start + start, view.start + end)
}

#[test]
fn parallel_decode_canonical_length_error_does_not_fall_back_to_resolver() {
    let payloads = (0..CHUNK_COUNT)
        .map(|i| noise_chunk(100 + i as u64, CHUNK_PAYLOAD_BYTES))
        .collect();
    let (metadata, objects, ids) = save_chunks(payloads);

    let healthy_store = Storage::new(metadata.clone()).unwrap();
    let got = healthy_store.reader().unwrap().read_objects(&ids).unwrap();
    assert_eq!(got.len(), objects.len());
    let healthy_diag = healthy_store.diagnostics();

    // Tamper one Chunk locator's canonical_length: `stored_base` ignores it for
    // PackLane::Chunk, so prefetch succeeds and the parallel decoder must fail
    // with `independent record length` instead of falling back to Resolver
    // (which would re-read the group and fail with `chunk record length`).
    {
        let mut state = metadata.state.lock().unwrap();
        let loc = state.objects.get_mut(&ids[5]).unwrap();
        loc.canonical_length += 1;
    }

    let corrupt_store = Storage::new(metadata.clone()).unwrap();
    let err = corrupt_store
        .reader()
        .unwrap()
        .read_objects(&ids)
        .expect_err("tampered canonical length must fail");
    let corrupt_diag = corrupt_store.diagnostics();

    assert!(
        matches!(err, StorageError::Integrity("independent record length")),
        "expected parallel decode error `independent record length`, got {err:?}"
    );
    assert_eq!(
        corrupt_diag.pack_hits, healthy_diag.pack_hits,
        "Resolver fallback re-acquired cached groups after parallel decode error"
    );
    assert_eq!(
        corrupt_diag.directory_validations, healthy_diag.directory_validations,
        "Resolver fallback re-validated pack directory after parallel decode error"
    );
}

#[test]
fn parallel_decode_corrupt_payload_and_zstd_errors_do_not_fall_back_to_resolver() {
    // Part 1: STORED incompressible chunk with flipped payload byte (hash mismatch).
    let stored_payloads = (0..CHUNK_COUNT)
        .map(|i| noise_chunk(200 + i as u64, CHUNK_PAYLOAD_BYTES))
        .collect();
    let (stored_meta, _, stored_ids) = save_chunks(stored_payloads);
    let healthy_store = Storage::new(stored_meta.clone()).unwrap();
    healthy_store
        .reader()
        .unwrap()
        .read_objects(&stored_ids)
        .unwrap();
    let healthy_diag = healthy_store.diagnostics();
    {
        let mut state = stored_meta.state.lock().unwrap();
        let loc = state.objects[&stored_ids[3]];
        let pack = state.packs.get_mut(&loc.pack_id).unwrap();
        let (start, end) = record_span(&pack.body, loc.group_number, loc.record_number);
        assert_eq!(pack.body[start], record::STORED_TAG);
        let body = Arc::make_mut(&mut pack.body);
        body[end - 1] ^= 0xff;
        pack.info.key = ObjectKey::for_bytes(body);
    }
    let corrupt_store = Storage::new(stored_meta).unwrap();
    let err = corrupt_store
        .reader()
        .unwrap()
        .read_objects(&stored_ids)
        .expect_err("corrupted stored payload must fail");
    let corrupt_diag = corrupt_store.diagnostics();
    assert!(
        matches!(err, StorageError::Integrity("dependency identity")),
        "expected `dependency identity`, got {err:?}"
    );
    assert_eq!(
        corrupt_diag.pack_hits, healthy_diag.pack_hits,
        "STORED decode error must not fall back to Resolver"
    );
    assert_eq!(
        corrupt_diag.directory_validations, healthy_diag.directory_validations,
        "STORED decode error must not re-validate directory in Resolver"
    );

    // Part 2: FULL zstd-compressed chunk with corrupted frame byte.
    let full_payloads = (0..CHUNK_COUNT)
        .map(|i| compressible_chunk(10 + i as u8, CHUNK_PAYLOAD_BYTES))
        .collect();
    let (full_meta, _, full_ids) = save_chunks(full_payloads);
    let healthy_full = Storage::new(full_meta.clone()).unwrap();
    healthy_full
        .reader()
        .unwrap()
        .read_objects(&full_ids)
        .unwrap();
    let healthy_full_diag = healthy_full.diagnostics();
    {
        let mut state = full_meta.state.lock().unwrap();
        let loc = state.objects[&full_ids[7]];
        let pack = state.packs.get_mut(&loc.pack_id).unwrap();
        let (start, end) = record_span(&pack.body, loc.group_number, loc.record_number);
        assert_eq!(pack.body[start], record::FULL_TAG);
        let body = Arc::make_mut(&mut pack.body);
        body[end - 1] ^= 0xff;
        pack.info.key = ObjectKey::for_bytes(body);
    }
    let corrupt_full = Storage::new(full_meta).unwrap();
    let err = corrupt_full
        .reader()
        .unwrap()
        .read_objects(&full_ids)
        .expect_err("corrupted zstd frame must fail");
    let corrupt_full_diag = corrupt_full.diagnostics();
    assert!(
        matches!(err, StorageError::Integrity(_)),
        "expected zstd integrity error, got {err:?}"
    );
    assert_eq!(
        corrupt_full_diag.pack_hits, healthy_full_diag.pack_hits,
        "FULL zstd decode error must not fall back to Resolver"
    );
    assert_eq!(
        corrupt_full_diag.directory_validations, healthy_full_diag.directory_validations,
        "FULL zstd decode error must not re-validate directory in Resolver"
    );
}

#[test]
fn parallel_decode_leaves_delta_records_for_resolver_and_fails_on_independent_error() {
    use layerfs_storage::{
        encoding::{encode_full, encode_prefix, raw_payload, CompressionWorkspace},
        location::{ObjectLocation, PackDomain},
        pack::{assemble, build_group},
        policy::{StorageCapacities, StoragePolicy},
        port::{PackPersistence, Publication, PublishedPack},
        save::SaveProfile,
    };
    let payloads: Vec<Vec<u8>> = (0..CHUNK_COUNT)
        .map(|i| noise_chunk(300 + i as u64, CHUNK_PAYLOAD_BYTES))
        .collect();
    let mut delta_payload = payloads[0].clone();
    delta_payload[16..24].copy_from_slice(b"DELTA123");

    let mut objects: Vec<_> = payloads
        .into_iter()
        .chain(std::iter::once(delta_payload))
        .map(|payload| {
            let canonical = encode_chunk_object(&payload).unwrap();
            FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
        })
        .collect();
    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    let capacities = StorageCapacities::from_policy(StoragePolicy::frozen_default()).unwrap();
    let mut workspace = CompressionWorkspace::new().unwrap();
    let mut profile = SaveProfile::default();

    let mut records = Vec::with_capacity(objects.len());
    for obj in &objects[..CHUNK_COUNT] {
        records.push(
            encode_full(
                obj.canonical(),
                ObjectRole::Chunk,
                &capacities,
                &mut workspace,
                &mut profile,
            )
            .unwrap()
            .record,
        );
    }
    let prefix = encode_prefix(
        objects[CHUNK_COUNT].canonical(),
        ObjectRole::Chunk,
        objects[0].id(),
        raw_payload(objects[0].canonical(), ObjectRole::Chunk).unwrap(),
        &capacities,
        &mut workspace,
        &mut profile,
    )
    .unwrap();
    assert_eq!(prefix.record[0], record::PREFIX_TAG);
    records.push(prefix.record);

    // Split into two packs so each stays under PACK_LIMIT while both fit in one cohort.
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let mut locations = Vec::with_capacity(objects.len());
    let mut packs = Vec::new();
    for (pack_idx, chunk) in records.chunks(6).enumerate() {
        let pack_id = (pack_idx + 1) as i64;
        let groups: Vec<_> = chunk
            .iter()
            .map(|rec| build_group(PackLane::Chunk, std::slice::from_ref(rec), None).unwrap())
            .collect();
        let body = assemble(PackLane::Chunk, &groups).unwrap();
        packs.push(PublishedPack::seal(
            pack_id,
            PackDomain::Payload,
            Arc::new(body),
        ));
        let base_idx = pack_idx * 6;
        for (group_number, obj) in objects[base_idx..base_idx + chunk.len()].iter().enumerate() {
            locations.push(ObjectLocation {
                object_id: obj.id(),
                role: obj.role(),
                canonical_length: obj.canonical_len(),
                pack_id,
                group_number,
                record_number: 0,
                base: None,
            });
        }
    }
    metadata
        .publish(&Publication {
            packs,
            objects: locations,
            ..Publication::default()
        })
        .unwrap();

    // Healthy read: parallel workers return Ok(None) for PREFIX and Resolver finishes it.
    let healthy_store = Storage::new(metadata.clone()).unwrap();
    let got = healthy_store.reader().unwrap().read_objects(&ids).unwrap();
    assert_eq!(
        got,
        objects
            .drain(..)
            .map(|o| o.canonical().to_vec())
            .collect::<Vec<_>>()
    );
    let healthy_diag = healthy_store.diagnostics();

    // Corrupt an independent chunk's canonical_length: must fail immediately from
    // parallel decode before Resolver runs for either the corrupt chunk or the PREFIX chunk.
    {
        let mut state = metadata.state.lock().unwrap();
        let loc = state.objects.get_mut(&ids[2]).unwrap();
        loc.canonical_length += 1;
    }
    let corrupt_store = Storage::new(metadata).unwrap();
    let err = corrupt_store
        .reader()
        .unwrap()
        .read_objects(&ids)
        .expect_err("tampered independent chunk must fail");
    let corrupt_diag = corrupt_store.diagnostics();
    assert!(
        matches!(err, StorageError::Integrity("independent record length")),
        "expected `independent record length`, got {err:?}"
    );
    assert!(
        corrupt_diag.pack_hits < healthy_diag.pack_hits,
        "corrupt independent record should abort before Resolver runs for PREFIX record: corrupt={} healthy={}",
        corrupt_diag.pack_hits,
        healthy_diag.pack_hits
    );
}
