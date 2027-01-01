//! Which steps a long test takes. Some tests repeat one check at many steps, sizes
//! or seeds: a fault sweep breaks a Commit at each of its messages. The source of
//! each says how much of them a run takes, so the same code always runs the same
//! steps (owner, 2026-12-30):
//!
//! * [`Take::Whole`]: every step, in every run;
//! * [`Take::Listed`]: the first, every fifth after it, and the last. It prints how
//!   many it left out. `tools/run_tests.py default --all-steps` takes those too;
//!   for one program run by hand that is `LAYERFS_TEST_ALL_STEPS=1`.
//!
//! No clock, number or measured time chooses. A sweep that takes over about 15 s
//! with every step is `Listed`, but cases picked by hand, such as the sizes at a
//! limit, are `Whole`: a list would always leave the same limit out. A sweep that
//! comes near the limit of 120 s a test is two tests, each with one [`part`].

/// A listed test takes every one of this many steps.
pub const EVERY: usize = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Take {
    Whole,
    Listed,
}

impl Take {
    /// The steps of `label` that this run takes, in their order.
    pub fn of<T>(self, label: &str, steps: impl IntoIterator<Item = T>) -> Vec<T> {
        let steps: Vec<T> = steps.into_iter().collect();
        let all = steps.len();
        assert!(all > 0, "{label}: no step to take");
        let taken = if self == Take::Whole || all_steps() {
            steps
        } else {
            listed(steps)
        };
        match all - taken.len() {
            0 => println!("STEPS {label}: all {all}"),
            left => println!(
                "STEPS {label}: {} of {all}, {left} left out; --all-steps takes them \
                 (one program: LAYERFS_TEST_ALL_STEPS=1)",
                taken.len()
            ),
        }
        taken
    }
}

/// Whether this run takes every step of the listed tests too.
fn all_steps() -> bool {
    match std::env::var("LAYERFS_TEST_ALL_STEPS") {
        Ok(set) if set == "1" => true,
        Ok(set) => panic!("LAYERFS_TEST_ALL_STEPS={set}: 1, or not set"),
        Err(_) => false,
    }
}

/// The first of `steps`, every [`EVERY`]th after it, and the last.
pub fn listed<T>(steps: Vec<T>) -> Vec<T> {
    let last = steps.len().saturating_sub(1);
    let steps = steps.into_iter().enumerate();
    steps
        .filter(|(at, _)| at % EVERY == 0 || *at == last)
        .map(|(_, step)| step)
        .collect()
}

/// Part 1 or 2 of the steps of a sweep that is too long for one test: every other
/// block of [`EVERY`]. The two tests take every step between them, also when one
/// meets a few steps more than the other, and their lists hold the list of the whole.
pub fn part<T>(part: usize, steps: impl IntoIterator<Item = T>) -> Vec<T> {
    assert!(part == 1 || part == 2, "part {part} of 2");
    let steps = steps.into_iter().enumerate();
    steps
        .filter(|(at, _)| at / EVERY % 2 == part - 1)
        .map(|(_, step)| step)
        .collect()
}
