//! Read the union of the two original change streams, in component order.
//! A missing pair in a planned walk means equality to the base, including
//! its binding. A missing hint falls back to the complete comparison.

use super::units::is_directory;
use crate::compare::changes::{ChangeWalk, Pair, Plan};
use crate::compare::tree::{EntryFacts, TreeTable};
use crate::error::{ContentError, ContentResult};
use crate::merge::serial::walk::Ctx;
use crate::object::AuthenticatedObjects;
use std::cmp::Ordering;

pub(super) type Entries = [Option<EntryFacts>; 3];

pub(super) struct Inputs<'a> {
    reader: &'a dyn AuthenticatedObjects,
    trees: [TreeTable; 3],
    plans: [Option<Plan>; 2],
}

impl<'a> Inputs<'a> {
    pub(super) fn new(ctx: &Ctx<'a, '_>) -> ContentResult<Self> {
        let trees = ctx.resolver.trees;
        let plan = |side: usize| match ctx.hints {
            Some(h) => Plan::together(ctx.reader, h, &trees[0], &trees[side]),
            None => Ok(None),
        };
        Ok(Self {
            reader: ctx.reader,
            trees,
            plans: [plan(1)?, plan(2)?],
        })
    }

    pub(super) fn walk(
        &self,
        mut visit: impl FnMut(&str, Entries) -> ContentResult<()>,
    ) -> ContentResult<()> {
        let open = |index: usize| {
            let (base, side) = (&self.trees[0], &self.trees[index + 1]);
            match &self.plans[index] {
                Some(p) => ChangeWalk::planned(self.reader, base, side, p, None),
                None => ChangeWalk::full(self.reader, base, side, None),
            }
        };
        let (mut a, mut b) = (open(0)?, open(1)?);
        let (mut left, mut right) = (a.next_pair()?, b.next_pair()?);
        loop {
            let order = match (&left, &right) {
                (Some(l), Some(r)) => l.0.split('/').cmp(r.0.split('/')),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => return Ok(()),
            };
            match order {
                Ordering::Less => {
                    let pair = left.take().expect("left pair");
                    visit(&pair.0, [pair.1, pair.2, pair.1])?;
                    left = next(&mut a, &pair)?;
                }
                Ordering::Greater => {
                    let pair = right.take().expect("right pair");
                    visit(&pair.0, [pair.1, pair.1, pair.2])?;
                    right = next(&mut b, &pair)?;
                }
                Ordering::Equal => {
                    let l = left.take().expect("both present");
                    let r = right.take().expect("both present");
                    if l.1 != r.1 {
                        return Err(ContentError::InvalidRecord("merge unit base mismatch"));
                    }
                    visit(&l.0, [l.1, l.2, r.2])?;
                    left = next(&mut a, &l)?;
                    right = next(&mut b, &r)?;
                }
            }
        }
    }
}

fn next(walk: &mut ChangeWalk<'_>, pair: &Pair) -> ContentResult<Option<Pair>> {
    if is_directory(pair.1) || is_directory(pair.2) {
        walk.enter(pair)?;
    }
    walk.next_pair()
}
