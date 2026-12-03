use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use std::cell::RefCell;

/// Serves `present`; any other object is missing. Records each demand.
struct Objects {
    present: Vec<ObjectId>,
    demands: RefCell<Vec<Vec<ObjectId>>>,
}

impl AuthenticatedObjects for Objects {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demands.borrow_mut().push(ids.to_vec());
        ids.iter()
            .map(|id| {
                if self.present.contains(id) {
                    Ok(id.as_bytes().to_vec())
                } else {
                    Err(ContentError::MissingObject)
                }
            })
            .collect()
    }
}

/// The default reads each object alone: a missing one is its own error,
/// the others are served, and nothing is read twice.
#[test]
fn each_object_is_its_own_result() {
    let ids: Vec<ObjectId> = (0..4u8).map(|n| ObjectId::for_bytes(&[n])).collect();
    let objects = Objects {
        present: vec![ids[0], ids[1], ids[3]],
        demands: RefCell::new(Vec::new()),
    };
    let each = objects.read_canonical_each(&ids).unwrap();
    assert_eq!(each[0].as_deref().unwrap(), ids[0].as_bytes());
    assert_eq!(each[2], Err(ContentError::MissingObject));
    assert_eq!(each[3].as_deref().unwrap(), ids[3].as_bytes());
    let demands = objects.demands.into_inner();
    assert_eq!(demands, ids.iter().map(|id| vec![*id]).collect::<Vec<_>>());
    assert!(!objects_at_once());
}

fn objects_at_once() -> bool {
    Objects {
        present: Vec::new(),
        demands: RefCell::new(Vec::new()),
    }
    .reads_each_at_once()
}
