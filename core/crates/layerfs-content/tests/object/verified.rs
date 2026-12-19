//! A `VerifiedObject` carries the identity its bytes hash to, and the
//! verified reads of a provider that answers bytes check every answer
//! against the id demanded for it (layerfs-project#392).
use layerfs_content::policy::MAX_CANONICAL_OBJECT_BYTES;
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, VerifiedObject,
};
use std::cell::{Cell, RefCell};

use crate::support;

/// `length` bytes whose first byte is `tag`, unlike those of every other tag.
fn bytes(tag: u8, length: usize) -> Vec<u8> {
    (0..length).map(|n| tag ^ (n as u8)).collect()
}

/// Answers bytes only: the trait's verified reads are their defaults.
struct Answered {
    objects: Vec<(ObjectId, Vec<u8>)>,
    /// The one id answered with damaged bytes.
    damaged: Cell<Option<ObjectId>>,
    /// Answers added to every batch.
    extra: Cell<usize>,
    /// Each budgeted demand's ids and budget.
    budgets: RefCell<Vec<(usize, usize)>>,
}
impl Answered {
    fn new(objects: &[(u8, usize)]) -> Self {
        Self {
            objects: objects
                .iter()
                .map(|&(tag, length)| {
                    let value = bytes(tag, length);
                    (ObjectId::for_bytes(&value), value)
                })
                .collect(),
            damaged: Cell::new(None),
            extra: Cell::new(0),
            budgets: RefCell::new(Vec::new()),
        }
    }
    fn id(&self, tag: u8) -> ObjectId {
        self.objects
            .iter()
            .find(|(_, value)| value[0] == tag)
            .unwrap()
            .0
    }
    fn value(&self, id: ObjectId) -> &[u8] {
        &self.objects.iter().find(|(held, _)| *held == id).unwrap().1
    }
    fn answer(&self, id: ObjectId) -> Vec<u8> {
        let mut value = self.value(id).to_vec();
        if self.damaged.get() == Some(id) {
            let last = value.len() - 1;
            value[last] ^= 1;
        }
        value
    }
}
impl AuthenticatedObjects for Answered {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let mut values: Vec<_> = ids.iter().map(|id| self.answer(*id)).collect();
        values.extend((0..self.extra.get()).map(|_| Vec::new()));
        Ok(values)
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        budget: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.budgets.borrow_mut().push((ids.len(), budget));
        self.read_canonical_batch(ids)
    }
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        let mut values: Vec<_> = ids.iter().map(|id| Ok(self.answer(*id))).collect();
        values.extend((0..self.extra.get()).map(|_| Ok(Vec::new())));
        Ok(values)
    }
    fn reads_each_at_once(&self) -> bool {
        true
    }
}

#[test]
fn hash_keeps_the_bytes_with_their_identity() {
    let value = bytes(7, 300);
    let id = ObjectId::for_bytes(&value);
    let object = VerifiedObject::hash(value.clone());
    assert_eq!(object.id(), id);
    assert_eq!(object.as_bytes(), value.as_slice());
    assert_eq!(object.len(), 300);
    assert!(!object.is_empty());
    let kept = object.clone();
    assert_eq!(object.into_bytes(), value);
    assert_eq!(kept.id(), id);
    assert_eq!(kept.as_bytes(), value.as_slice());
    let empty = VerifiedObject::hash(Vec::new());
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.id(), ObjectId::for_bytes(&[]));
}

#[test]
fn verify_refuses_damaged_misnamed_and_oversized_bytes() {
    let value = bytes(9, 200);
    let id = ObjectId::for_bytes(&value);
    let object = VerifiedObject::verify(id, value.clone()).unwrap();
    assert_eq!((object.id(), object.as_bytes()), (id, value.as_slice()));

    let mut damaged = value.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0x80;
    assert_eq!(
        VerifiedObject::verify(id, damaged).unwrap_err(),
        ContentError::IdentityMismatch
    );
    assert_eq!(
        VerifiedObject::verify(ObjectId::for_bytes(b"another object"), value).unwrap_err(),
        ContentError::IdentityMismatch
    );

    let at_ceiling = vec![0_u8; MAX_CANONICAL_OBJECT_BYTES];
    let ceiling_id = ObjectId::for_bytes(&at_ceiling);
    assert_eq!(
        VerifiedObject::verify(ceiling_id, at_ceiling)
            .unwrap()
            .len(),
        MAX_CANONICAL_OBJECT_BYTES
    );
    assert_eq!(
        VerifiedObject::verify(ceiling_id, vec![0_u8; MAX_CANONICAL_OBJECT_BYTES + 1]).unwrap_err(),
        ContentError::ObjectLimitExceeded {
            limit: MAX_CANONICAL_OBJECT_BYTES,
            actual: MAX_CANONICAL_OBJECT_BYTES + 1,
        }
    );
}

#[test]
fn the_default_verified_reads_check_each_answer_against_its_id() {
    let provider = Answered::new(&[(1, 100), (2, 200), (3, 300)]);
    let (a, damaged, c) = (provider.id(1), provider.id(2), provider.id(3));
    let within = |ids: &[ObjectId], budget: usize| {
        support::disabled_scope(|scope| {
            provider.read_verified_batch_within(ids, budget, scope.child("read"))
        })
    };

    // Every answer comes back as the object demanded in its position, a
    // repeated id included, and the budget reaches the provider.
    let read = provider.read_verified_batch(&[a, c, damaged, a]).unwrap();
    assert_eq!(
        read.iter().map(VerifiedObject::id).collect::<Vec<_>>(),
        [a, c, damaged, a]
    );
    assert_eq!(read[1].as_bytes(), provider.value(c));
    assert_eq!(read[1].len(), 300);
    assert_eq!(within(&[damaged, a], usize::MAX).unwrap().len(), 2);
    assert_eq!(*provider.budgets.borrow(), [(2, usize::MAX)]);
    assert_eq!(
        provider
            .read_verified_each(&[c, a])
            .unwrap()
            .into_iter()
            .map(|read| read.map(|object| object.id()))
            .collect::<Vec<_>>(),
        [Ok(c), Ok(a)]
    );

    // One damaged answer fails its batch, alone or among healthy ones.
    provider.damaged.set(Some(damaged));
    assert_eq!(
        provider.read_verified_batch(&[damaged]).unwrap_err(),
        ContentError::IdentityMismatch
    );
    assert_eq!(
        provider.read_verified_batch(&[a, damaged]).unwrap_err(),
        ContentError::IdentityMismatch
    );
    assert_eq!(
        within(&[damaged, a], 1_024).unwrap_err(),
        ContentError::IdentityMismatch
    );
    // Read one by one, it is its own object's error and the others are served.
    assert_eq!(
        provider
            .read_verified_each(&[a, damaged, c])
            .unwrap()
            .into_iter()
            .map(|read| read.map(|object| object.id()))
            .collect::<Vec<_>>(),
        [Ok(a), Err(ContentError::IdentityMismatch), Ok(c)]
    );

    // A batch of the wrong size is refused before any answer is checked:
    // the damaged one among them is not what refuses it.
    provider.extra.set(1);
    assert_eq!(
        provider.read_verified_batch(&[a, damaged]).unwrap_err(),
        ContentError::BatchCardinality {
            requested: 2,
            returned: 3
        }
    );
    assert_eq!(
        within(&[damaged], 1_024).unwrap_err(),
        ContentError::BatchCardinality {
            requested: 1,
            returned: 2
        }
    );
    assert_eq!(
        provider.read_verified_each(&[damaged]).unwrap_err(),
        ContentError::BatchCardinality {
            requested: 1,
            returned: 2
        }
    );
}

/// Hashes what it returns and overrides the verified reads, so nothing
/// asks it for bare bytes.
struct Hashed(Vec<(ObjectId, Vec<u8>)>);
impl AuthenticatedObjects for Hashed {
    fn read_canonical_batch(&self, _: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        panic!("a provider that overrides the verified reads is not asked for bytes")
    }
    fn read_verified_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<VerifiedObject>> {
        Ok(ids
            .iter()
            .map(|id| {
                let value = &self.0.iter().find(|(held, _)| held == id).unwrap().1;
                VerifiedObject::hash(value.clone())
            })
            .collect())
    }
}

#[test]
fn a_provider_that_hashes_what_it_returns_hands_its_own_objects_on() {
    let value = bytes(5, 400);
    let id = ObjectId::for_bytes(&value);
    let provider = Hashed(vec![(id, value.clone())]);
    let read = provider.read_verified_batch(&[id, id]).unwrap();
    assert_eq!(read.len(), 2);
    assert_eq!(read[0].id(), id);
    assert_eq!(read[1].as_bytes(), value.as_slice());
}
