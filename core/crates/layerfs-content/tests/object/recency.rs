//! The order of use a cache evicts by: exact for every sequence of uses, with
//! places that have no gaps.
use layerfs_content::object::Recency;
use std::collections::{BTreeMap, HashMap};

/// A cache's part: the place of each key, kept as [`Recency`] tells it.
#[derive(Default)]
struct Owner {
    order: Recency<u32>,
    places: HashMap<u32, u32>,
}
impl Owner {
    fn add(&mut self, key: u32) {
        let place = self.order.add(key);
        assert_eq!(place as usize, self.places.len());
        assert_eq!(self.places.insert(key, place), None);
    }
    fn touch(&mut self, key: u32) {
        self.order.touch(self.places[&key]);
    }
    fn pop(&mut self) -> Option<u32> {
        let places = &mut self.places;
        let oldest = self
            .order
            .pop_oldest(|key, to| *places.get_mut(&key).unwrap() = to)?;
        self.places.remove(&oldest).unwrap();
        // The places left are 0 and up, each one's once.
        assert!(
            self.places.len() > 64 || {
                let mut taken: Vec<u32> = self.places.values().copied().collect();
                taken.sort_unstable();
                taken.into_iter().eq(0..self.places.len() as u32)
            }
        );
        Some(oldest)
    }
}

#[test]
fn a_few_keys_leave_in_the_order_of_their_last_use() {
    let mut owner = Owner::default();
    assert_eq!(owner.pop(), None);
    owner.add(1);
    owner.touch(1);
    assert_eq!((owner.pop(), owner.pop()), (Some(1), None));

    for key in 1..=4 {
        owner.add(key);
    }
    // The oldest, one between two others, the newest twice.
    for key in [1, 3, 3] {
        owner.touch(key);
    }
    // 2 4 1 3. The key at the last place is 4, then it is the oldest itself.
    assert_eq!((owner.pop(), owner.pop()), (Some(2), Some(4)));
    owner.add(5);
    owner.touch(1);
    let left = [owner.pop(), owner.pop(), owner.pop(), owner.pop()];
    assert_eq!(left, [Some(3), Some(5), Some(1), None]);
}

/// Every key against an ordered map of ages, through several times as many
/// keys as one block holds, and back to none.
#[test]
fn every_key_leaves_in_the_order_of_its_last_use() {
    let mut owner = Owner::default();
    let (mut ages, mut used) = (BTreeMap::new(), HashMap::new());
    let (mut seed, mut clock, mut key) = (7_u64, 0_u64, 0_u32);
    let mut keys = Vec::new();
    let mut largest = 0;
    for step in 0..120_000_u32 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let random = (seed >> 33) as usize;
        clock += 1;
        // Grows for a while, then shrinks for a while.
        let adds = if step / 20_000 % 2 == 0 { 60 } else { 10 };
        match random % 100 {
            percent if percent < adds => {
                key += 1;
                owner.add(key);
                keys.push(key);
                ages.insert(clock, key);
                used.insert(key, clock);
            }
            percent if percent < 70 && !keys.is_empty() => {
                let key = keys[random / 100 % keys.len()];
                if let Some(age) = used.get_mut(&key) {
                    owner.touch(key);
                    ages.remove(age);
                    *age = clock;
                    ages.insert(clock, key);
                }
            }
            _ => {
                let oldest = ages.pop_first().map(|(_, key)| key);
                assert_eq!(owner.pop(), oldest, "step {step}");
                oldest.map(|key| used.remove(&key));
            }
        }
        if keys.len() > 2 * used.len() {
            keys.retain(|key| used.contains_key(key));
        }
        largest = largest.max(used.len());
    }
    assert!(largest > 4 * 1_024, "{largest}");
    while let Some((_, oldest)) = ages.pop_first() {
        assert_eq!(owner.pop(), Some(oldest));
    }
    assert_eq!(owner.pop(), None);
}
