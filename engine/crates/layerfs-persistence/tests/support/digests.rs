//! The same ordered file-digest checks on SQLite and PostgreSQL.
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectId, ObjectRole};
use layerfs_persistence::diagnostic::{Observation, Options, Outcome};
use layerfs_storage::port::PersistenceError;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn file() -> FinalizedObject {
    FinalizedObject::new(
        ObjectRole::WholeFile,
        encode_whole_file_payload(b"digest fixture").unwrap(),
    )
    .unwrap()
}

/// Two invalid roles in reverse object order, a missing pack, an absent
/// root, and a repeat of the first error just past the 64-row boundary.
/// The caller has saved one file and disabled constraints for this fixture.
pub fn rows(blob: impl Fn(u8) -> String) -> String {
    let mut sql = format!(
        "INSERT INTO object_location(object_id,role,canonical_length,pack_id,group_number,record_number)
         SELECT {},99,1,pack_id,0,0 FROM pack UNION ALL
         SELECT {},99,1,pack_id,0,0 FROM pack UNION ALL
         SELECT {},1,1,9223372036854775807,0,0;
         INSERT INTO file_digest(digest,length,root) SELECT {},0,object_id FROM object_location WHERE role<>99 AND pack_id<>9223372036854775807;",
        blob(9), blob(7), blob(8), blob(4)
    );
    for n in 1..=65 {
        let root = match n {
            1 => 8,
            3 | 65 => 9,
            4 => continue, // The saved file with an incorrect digest.
            64 => 7,
            _ => 6,
        };
        sql.push_str(&format!(
            "INSERT INTO file_digest VALUES({},{n},{});",
            blob(n.min(64)),
            blob(root)
        ));
    }
    sql
}

pub fn check(
    diagnose: impl Fn(Options<'_>, &mut dyn FnMut(Observation)) -> Result<(), PersistenceError>,
) {
    for (quick, stop) in [(true, false), (false, false), (false, true)] {
        let cancelled = AtomicBool::new(false);
        let mut failures = Vec::new();
        let mut summary = None;
        let options = Options {
            quick,
            cancelled: Some(&cancelled),
            deadline: None,
        };
        let result = diagnose(options, &mut |item| match item.id {
            "store.advisory.file_digests" => {
                assert_eq!(item.outcome, Outcome::Fail);
                failures.push(item.object.unwrap());
                if stop {
                    cancelled.store(true, Ordering::Relaxed);
                }
            }
            "store.advisory.file_digests.summary" => {
                assert!(summary.replace(item).is_none());
            }
            _ => {}
        });
        let id = |n| ObjectId::from_bytes(&[n; 32]).unwrap();
        if stop {
            assert_eq!(
                result,
                Err(PersistenceError::Refused {
                    status: "Cancelled".into()
                })
            );
            assert_eq!(failures, [id(9)]);
            assert!(summary.is_none());
            continue;
        }
        result.unwrap();
        let summary = summary.unwrap();
        assert_eq!(summary.outcome, Outcome::Fail);
        assert!(summary.message.starts_with("65 digest records "));
        let count = if quick { 3 } else { 4 };
        let end = format!("61 legitimately stale/unsaved roots; {count} damaged hints");
        assert!(summary.message.ends_with(&end), "{summary:?}");
        if quick {
            assert_eq!(failures, [id(9), id(7), id(9)]);
        } else {
            assert_eq!(failures, [id(9), file().id(), id(7), id(9)]);
        }
    }
}
