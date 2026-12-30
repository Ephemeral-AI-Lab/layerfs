//! A kernel request's owner job runs in the port's call, on the calling
//! thread, and a stopped mount runs none.
#[cfg(windows)]
use crate::sdk::lane;
#[cfg(unix)]
use crate::sdk::support::Fixture;
use layerfs_history::{BranchId, HistoryName, LayerStackId, WorkspaceId};
use layerfs_store_service::store::BindRequest;
use layerfs_vfs::{
    ports::{
        mount::{Fence, Fenced},
        wait::wait,
    },
    KernelReadOperation,
};
use std::sync::Arc;

#[cfg(unix)]
fn lane(label: &str, build: impl FnOnce(&std::path::Path) -> usize) -> Fixture {
    let fixture = Fixture::new(label, build);
    fixture.fork("lane");
    fixture
}

#[test]
#[cfg_attr(windows, ignore = "fresh private local NTFS test folder")]
fn a_request_runs_its_job_in_the_call_and_a_stopped_mount_runs_none() {
    let fixture = lane("port-call", |source| {
        std::fs::write(source.join("a"), "a\n").unwrap();
        1
    });
    let client = fixture.owner.client();
    let bound = fixture
        .service
        .store
        .bind(
            client.clone(),
            BindRequest {
                workspace: WorkspaceId::from_authority([97; 32]).unwrap(),
                branch: BranchId::named(
                    LayerStackId::from_authority([23; 16]),
                    &HistoryName::new("lane").unwrap(),
                ),
            },
        )
        .unwrap()
        .workspace;
    let bound = Arc::new(bound);
    let root = {
        let operation = bound.operation().unwrap();
        let base = operation.workspace().base().unwrap();
        base.root().root_inode().serial()
    };
    let mount = client.kernel_mount(bound.route(), root).unwrap();
    let jobs = || client.diagnostics().unwrap().jobs.iter().sum::<u64>();
    let fence = Fence::default();
    let services = layerfs_daemon::mount_request(&bound, &fence).unwrap();
    let getattr = |request| {
        services.observe_visit(
            mount,
            request,
            root,
            None,
            KernelReadOperation::Getattr { serial: root },
            Arc::default(),
        )
    };

    let before = jobs();
    let answer = getattr(1);
    assert_eq!(jobs(), before + 1, "the job ran before anything was polled");
    assert!(wait(answer).is_ok());
    assert_eq!(jobs(), before + 1, "and the answer runs none");

    fence.stop();
    let Err(refused) = wait(getattr(2)) else {
        panic!("a stopped mount answered");
    };
    assert!(refused.downcast_ref::<Fenced>().is_some(), "{refused}");
    assert_eq!(jobs(), before + 1, "a stopped mount runs no job");

    drop(services);
    bound.close().unwrap();
    drop(bound);
    fixture.cleanup();
}

/// #1727: two concurrent MountRequest writes to the same `[offset, end)` must
/// not stamp W1's publication revision onto W2's carried chunk in Recognizer.
#[test]
#[cfg_attr(windows, ignore = "fresh private local NTFS test folder")]
fn concurrent_same_range_writes_through_mount_request_keep_carried_chunks_isolated() {
    use layerfs_content::file::cdc::FastCdc;
    use layerfs_content::filesystem::PathName;
    use layerfs_overlay::CELL_BYTES;
    use layerfs_vfs::{
        JobOutcome, KernelInput, KernelReadDecision, KernelVisitRequest, Position, Time,
        VisitFacts, WriteData, RECOGNIZE_BYTES,
    };

    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;

    let mut state = 61_u64 | 1;
    let mut committed = Vec::with_capacity(MIB + 8);
    while committed.len() < MIB {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        committed.extend_from_slice(&state.to_le_bytes());
    }
    committed.truncate(MIB);

    let mut bounds = vec![0usize];
    FastCdc::new()
        .scan(committed.as_slice(), |chunk| {
            bounds.push(bounds.last().unwrap() + chunk.len());
            Ok(())
        })
        .unwrap();

    let k = (2..bounds.len() - 2)
        .find(|&k| bounds[k] > 64 * KIB && (bounds[k + 1] - bounds[k]) >= 2 * CELL_BYTES)
        .expect("a chunk crossing window boundary");
    let b = bounds[k];
    let h = (bounds[k + 1] - b) / 2;
    let end = b + h;

    let j = (3..bounds.len() - 4)
        .find(|&j| {
            (1..CELL_BYTES - 1).contains(&(bounds[j] % CELL_BYTES))
                && (bounds[j + 1] - bounds[j]) >= 2 * CELL_BYTES
                && bounds[j] > end + 128 * KIB
        })
        .expect("a second chunk boundary for backward Back");
    let jb = bounds[j];
    let r2 = jb + 1;
    let r2_end = bounds[j + 3];
    let r4 = r2 - RECOGNIZE_BYTES;

    let fixture = lane("port-carry-token", |source| {
        std::fs::write(source.join("big"), &committed).unwrap();
        1
    });
    let client = fixture.owner.client();
    let bound = Arc::new(
        fixture
            .service
            .store
            .bind(
                client.clone(),
                BindRequest {
                    workspace: WorkspaceId::from_authority([98; 32]).unwrap(),
                    branch: BranchId::named(
                        LayerStackId::from_authority([23; 16]),
                        &HistoryName::new("lane").unwrap(),
                    ),
                },
            )
            .unwrap()
            .workspace,
    );
    let root = {
        let operation = bound.operation().unwrap();
        let base = operation.workspace().base().unwrap();
        base.root().root_inode().serial()
    };
    let mount = client.kernel_mount(bound.route(), root).unwrap();
    let fence = Fence::default();
    let services = layerfs_daemon::mount_request(&bound, &fence).unwrap();

    let mut req_id = 1_u64;
    let serial = {
        let mut facts = Arc::new(VisitFacts::default());
        loop {
            req_id += 1;
            let reply = wait(services.observe_visit(
                mount,
                req_id,
                root,
                None,
                KernelReadOperation::Lookup {
                    parent: root,
                    name: PathName::new("big").unwrap(),
                },
                facts.clone(),
            ))
            .unwrap();
            match &reply.get().decision {
                Some(KernelReadDecision::Value(decided)) => break decided.inode.serial,
                Some(KernelReadDecision::Needs(needs)) if !needs.is_empty() => {
                    let base = wait(services.base()).unwrap();
                    Arc::make_mut(&mut facts)
                        .supply(&base, needs, None)
                        .unwrap();
                }
                other => panic!("lookup big: {other:?}"),
            }
        }
    };

    let handle = {
        let mut facts = Arc::new(VisitFacts::default());
        loop {
            req_id += 1;
            let reply = wait(services.observe_visit(
                mount,
                req_id,
                serial,
                None,
                KernelReadOperation::Open {
                    serial,
                    writable: true,
                },
                facts.clone(),
            ))
            .unwrap();
            match &reply.get().decision {
                Some(KernelReadDecision::Value(_)) => {
                    assert!(reply.get().result.is_ok());
                    break reply.get().open_candidate.expect("open handle").owner_id();
                }
                Some(KernelReadDecision::Needs(needs)) if !needs.is_empty() => {
                    let base = wait(services.base()).unwrap();
                    Arc::make_mut(&mut facts)
                        .supply(&base, needs, None)
                        .unwrap();
                }
                other => panic!("open big: {other:?}"),
            }
        }
    };

    let mut apply_write = |offset: u64, data: WriteData| {
        let mut facts = Arc::new(VisitFacts::default());
        loop {
            req_id += 1;
            let reply = wait(services.mutate_visit(KernelVisitRequest {
                mount,
                request: req_id,
                serial,
                handle: Some(handle),
                input: KernelInput::Write {
                    position: Position::At(offset),
                    data: data.clone(),
                    cached: false,
                },
                open: Some(true),
                now: Time {
                    seconds: 1,
                    nanoseconds: 0,
                },
                fresh: None,
                facts: facts.clone(),
            }))
            .unwrap();
            match &reply.get().result {
                Ok(JobOutcome::Applied { publication, .. }) => {
                    wait(services.reply_attempted(*publication)).unwrap();
                    return publication.revision();
                }
                Ok(JobOutcome::Needs(needs)) if !needs.is_empty() => {
                    let base = wait(services.base()).unwrap();
                    Arc::make_mut(&mut facts)
                        .supply(&base, needs, None)
                        .unwrap();
                }
                other => panic!("unexpected mutate_visit outcome: {other:?}"),
            }
        }
    };

    let mut source_id = 100_u64;
    let mut read_file = || -> Vec<u8> {
        source_id += 1;
        let operation = bound.operation().unwrap();
        let overlay = operation.overlay();
        let source = overlay
            .acquire_base_source(bound.route(), source_id)
            .unwrap();
        let view = operation.workspace().view_for_source(source).unwrap();
        let stat = view.stat(overlay, serial).unwrap();
        let mut out = Vec::with_capacity(stat.logical_len as usize);
        while (out.len() as u64) < stat.logical_len {
            let n = view
                .read(overlay, serial, out.len() as u64, 65536, &mut out)
                .unwrap();
            assert!(n > 0);
        }
        drop(view);
        overlay.release_base_source(bound.route(), source).unwrap();
        out
    };

    // 1. Forward Carry race through MountRequest::recognize + mutate_visit.
    let mut w1_mod = committed[..end].to_vec();
    for byte in &mut w1_mod[b..end] {
        *byte ^= 0xA5;
    }
    let w1_data = wait(services.recognize(serial, 0, WriteData::from(w1_mod.clone()))).unwrap();
    let w2_data =
        wait(services.recognize(serial, 0, WriteData::from(committed[..end].to_vec()))).unwrap();
    assert!(w1_data.carry_token().is_some());
    assert!(w2_data.carry_token().is_some());
    assert_ne!(w1_data.carry_token(), w2_data.carry_token());

    // W1 publishes modified bytes first; must not stamp W2's Carry.
    apply_write(0, w1_data);
    let w3_end = end + 64 * KIB;
    let w3_data = wait(services.recognize(
        serial,
        end as u64,
        WriteData::from(committed[end..w3_end].to_vec()),
    ))
    .unwrap();
    apply_write(end as u64, w3_data);
    assert_eq!(&read_file()[b..end], &w1_mod[b..end]);

    // 2. Backward Back race through MountRequest::recognize + mutate_visit.
    let mut wb1_mod = committed[r2..r2_end].to_vec();
    for byte in &mut wb1_mod[..(bounds[j + 1] - r2)] {
        *byte ^= 0x5A;
    }
    let wb1_data =
        wait(services.recognize(serial, r2 as u64, WriteData::from(wb1_mod.clone()))).unwrap();
    let wb2_data = wait(services.recognize(
        serial,
        r2 as u64,
        WriteData::from(committed[r2..r2_end].to_vec()),
    ))
    .unwrap();
    assert!(wb2_data.carry_token().is_some());
    assert_ne!(wb1_data.carry_token(), wb2_data.carry_token());
    apply_write(r2 as u64, wb1_data);
    let wb3_data = wait(services.recognize(
        serial,
        r4 as u64,
        WriteData::from(committed[r4..r2].to_vec()),
    ))
    .unwrap();
    apply_write(r4 as u64, wb3_data);
    assert_eq!(
        &read_file()[r2..bounds[j + 1]],
        &wb1_mod[..(bounds[j + 1] - r2)]
    );

    // 3. Unrecognized WriteData::from(...) racing with W2's Carry also cannot stamp it.
    let mut w1b_mod = committed[..end].to_vec();
    for byte in &mut w1b_mod[b..end] {
        *byte ^= 0x3C;
    }
    let w2b_data =
        wait(services.recognize(serial, 0, WriteData::from(committed[..end].to_vec()))).unwrap();
    assert!(w2b_data.carry_token().is_some());
    apply_write(0, WriteData::from(w1b_mod.clone()));
    let w3b_data = wait(services.recognize(
        serial,
        end as u64,
        WriteData::from(committed[end..w3_end].to_vec()),
    ))
    .unwrap();
    apply_write(end as u64, w3b_data);
    assert_eq!(&read_file()[b..end], &w1b_mod[b..end]);

    // 4. Positive control: normal sequential base writes still carry and claim chunks.
    let wc1 = wait(services.recognize(
        serial,
        r2 as u64,
        WriteData::from(committed[r2..r2_end].to_vec()),
    ))
    .unwrap();
    assert!(wc1.carry_token().is_some());
    apply_write(r2 as u64, wc1);
    let before = fixture.service.store.recognizer_work().passes;
    let wc2 = wait(services.recognize(
        serial,
        r4 as u64,
        WriteData::from(committed[r4..r2].to_vec()),
    ))
    .unwrap();
    // wc2 ends one byte into chunk j and is only one minimum chunk long.
    // Its only possible claim joins that byte to the tail published by wc1.
    let after = fixture.service.store.recognizer_work().passes;
    assert_eq!(after.claims - before.claims, 1, "wc2 must join wc1's tail");
    assert!(after.claimed_bytes - before.claimed_bytes >= (bounds[j + 1] - jb) as u64);
    apply_write(r4 as u64, wc2);
    assert_eq!(&read_file()[r4..r2_end], &committed[r4..r2_end]);

    // Vary the split and direction. Publish the delayed write last and
    // compare every byte against the order actually applied by the owner.
    let mut model = read_file();
    for i in 0..24 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let split = b + 1 + (state as usize % (bounds[k + 1] - b - 1));
        let left = 0..split;
        let right = split..bounds[k + 1] + RECOGNIZE_BYTES;
        let (same, next) = if i % 2 == 0 {
            (left, right)
        } else {
            (right, left)
        };
        let mut changed = committed[same.clone()].to_vec();
        let index = if i % 2 == 0 { changed.len() - 1 } else { 0 };
        changed[index] ^= 0x5a;
        let recognize = |at: usize, bytes: &[u8]| {
            wait(services.recognize(serial, at as u64, WriteData::from(bytes))).unwrap()
        };
        let first = recognize(same.start, &changed);
        let delayed = recognize(same.start, &committed[same.clone()]);
        apply_write(same.start as u64, first);
        model[same.clone()].copy_from_slice(&changed);
        let adjacent = recognize(next.start, &committed[next.clone()]);
        apply_write(next.start as u64, adjacent);
        model[next.clone()].copy_from_slice(&committed[next]);
        assert!(read_file() == model, "interleaving {i} at {split}");
        apply_write(same.start as u64, delayed);
        model[same.clone()].copy_from_slice(&committed[same]);
    }
    assert!(read_file() == model);

    wait(services.close_file(mount, serial, handle)).unwrap();
    drop(services);
    bound.close().unwrap();
    drop(bound);
    fixture.cleanup();
}
