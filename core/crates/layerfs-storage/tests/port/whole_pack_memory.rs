//! A whole pack may be read into memory its reader no longer needs. What that
//! memory held before must never show: the pack's length and digest decide.
use layerfs_storage::{
    location::{PackDomain, PackInfo},
    pack::{assemble, build_group, layout::PackLane},
    port::*,
};

/// Asks for the whole pack and lends `0` for it.
struct Lend(Vec<u8>);
impl PackReadPlan for Lend {
    fn select(&mut self, _: PackInfo, _: &[u8]) -> Result<PackReadChoice, PersistenceError> {
        Ok(PackReadChoice::Whole)
    }
    fn memory(&mut self, _: usize) -> Option<Vec<u8>> {
        Some(std::mem::take(&mut self.0))
    }
}

fn pack() -> (PackInfo, Vec<u8>) {
    let records: Vec<u8> = (0..20_000).map(|n| (n * 37) as u8).collect();
    let groups = [
        build_group(PackLane::Ordinary, &[records.clone()], None).unwrap(),
        build_group(PackLane::Ordinary, &[records], None).unwrap(),
    ];
    let body = assemble(PackLane::Ordinary, &groups).unwrap();
    let info = PackInfo {
        pack_id: 1,
        domain: PackDomain::Metadata,
        length: body.len(),
        key: ObjectKey::for_bytes(&body),
    };
    (info, body)
}

#[test]
fn a_whole_pack_read_into_used_memory_is_exactly_the_pack() {
    let (info, body) = pack();
    for used in [0, 1, 100, body.len() - 1, body.len(), body.len() + 5_000] {
        let read = AcquiredPackRead::acquire(info, &mut Lend(vec![0xa5; used]), |offset, out| {
            out.copy_from_slice(&body[offset..offset + out.len()]);
            Ok(())
        })
        .unwrap();
        let AcquiredPackRead::Whole(read) = read else {
            panic!("strategy changed")
        };
        assert_eq!(read.body(), body, "memory that held {used} bytes");
    }
}

#[test]
fn bytes_left_from_the_body_before_fail_the_digest() {
    // The provider fills all but the last byte. The memory held this very
    // pack but for that byte, so only the digest can tell.
    let (info, body) = pack();
    let mut before = body.clone();
    *before.last_mut().unwrap() ^= 1;
    let read = AcquiredPackRead::acquire(info, &mut Lend(before), |offset, out| {
        let filled = out.len().min(body.len() - 1 - offset);
        out[..filled].copy_from_slice(&body[offset..offset + filled]);
        Ok(())
    });
    assert_eq!(read, Err(PersistenceError::Malformed));
}
