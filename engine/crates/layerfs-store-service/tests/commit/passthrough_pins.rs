//! Which pinned serials a merged install refuses for read passthrough
//! (layerfs-project#413): a content change, a kind change and a serial the
//! merge brings back do; a metadata change and a removal do not.
use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::ObjectId;
use layerfs_store_service::workspace::commit::content_differs;

fn value(kind: InodeKind, content: u8, mode: u32) -> InodeValue {
    InodeValue {
        kind,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(&[content; 4]),
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode,
            mtime_seconds: 1_700_000_000,
            mtime_nanoseconds: 0,
        }),
    }
}

#[test]
fn only_a_content_change_or_a_resurrection_refuses() {
    let file = value(InodeKind::RegularFile, 1, 0o644);
    // Mode or times alone: the reader's copy is still the content.
    let chmod = value(InodeKind::RegularFile, 1, 0o600);
    assert!(!content_differs(Some(&file), Some(&chmod)));
    // Another content root, or another kind.
    let written = value(InodeKind::RegularFile, 2, 0o644);
    assert!(content_differs(Some(&file), Some(&written)));
    let link = value(InodeKind::Symlink, 1, 0o777);
    assert!(content_differs(Some(&file), Some(&link)));
    // Removed by the merge: the reader keeps an unlinked file's bytes.
    assert!(!content_differs(Some(&file), None));
    assert!(!content_differs(None, None));
    // Our Workspace removed it while a reader held it, and the merge brings
    // it back with the other side's value: a new lookup would reach the
    // inode the kernel still reads from the old copy.
    assert!(content_differs(None, Some(&written)));
    assert!(content_differs(None, Some(&file)));
}

/// Fences of merged installs against readers that keep pinning: whatever
/// they do, the install is fenced or refused, never left unfenced.
mod fences {
    use layerfs_store_service::workspace::commit::{fence_judged, Fenced};
    use layerfs_vfs::{KernelPins, Pin};
    use std::{convert::Infallible, sync::Arc};

    const CHANGED: [u64; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];

    #[test]
    fn readers_that_pinned_and_closed_through_every_round_leave_a_fence() {
        let pins = Arc::new(KernelPins::default());
        let mut held: Vec<Pin> = vec![pins.pin(1).unwrap()];
        let mut calls = 0;
        // Each round's judgement sees only metadata-only pins, while a new
        // reader pins another serial; the last round's readers then close.
        let fenced = fence_judged(&pins, &CHANGED, |_| {
            calls += 1;
            if calls < 4 {
                held.push(pins.pin(calls + 1).expect("not fenced yet"));
            } else {
                held.clear();
            }
            Ok::<_, Infallible>(Vec::new())
        })
        .unwrap();
        assert_eq!(calls, 4);
        let Fenced::Held(fence) = fenced else {
            panic!("an install left unfenced: {fenced:?}");
        };
        // A content-changed serial no reader held is fenced.
        assert!(pins.pin(9).is_none(), "an unfenced serial of the merge");
        drop(fence);
        assert!(pins.pin(9).is_some());
    }

    #[test]
    fn readers_that_keep_pinning_past_the_rounds_refuse_the_install() {
        let pins = Arc::new(KernelPins::default());
        let mut held: Vec<Pin> = vec![pins.pin(1).unwrap()];
        let mut next = 1;
        let fenced = fence_judged(&pins, &CHANGED, |_| {
            next += 1;
            held.push(pins.pin(next).expect("not fenced"));
            Ok::<_, Infallible>(Vec::new())
        })
        .unwrap();
        match fenced {
            Fenced::Refused(serials) => assert!(!serials.is_empty()),
            Fenced::Held(_) => panic!("fenced while a judged-late pin is held"),
        }
        assert!(pins.pinned_fenced().is_empty(), "a fence left behind");
        drop(held);
    }

    #[test]
    fn a_pinned_serial_whose_content_changes_is_named() {
        let pins = Arc::new(KernelPins::default());
        let (_exempt, _changed) = (pins.pin(2).unwrap(), pins.pin(5).unwrap());
        let fenced = fence_judged(&pins, &CHANGED, |pinned| {
            Ok::<_, Infallible>(
                pinned
                    .iter()
                    .copied()
                    .filter(|serial| *serial == 5)
                    .collect(),
            )
        })
        .unwrap();
        match fenced {
            Fenced::Refused(serials) => assert_eq!(serials, vec![5]),
            Fenced::Held(_) => panic!("fenced over a content change"),
        }
    }
}
