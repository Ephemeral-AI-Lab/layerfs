//! `support/take.rs`: which steps a long test takes.
use crate::take::{listed, part, Take, EVERY};

fn sorted(mut steps: Vec<usize>) -> Vec<usize> {
    steps.sort_unstable();
    steps
}

#[test]
fn a_list_is_the_first_step_every_fifth_and_the_last() {
    assert_eq!(listed((0..14).collect()), [0, 5, 10, 13]);
    assert_eq!(listed((0..11).collect()), [0, 5, 10]);
    assert_eq!(listed(vec![7, 8]), [7, 8]);
    assert_eq!(listed(vec![7]), [7]);
    assert_eq!(listed(Vec::<u8>::new()), []);
}

#[test]
fn a_whole_sweep_takes_every_step_once_and_in_order() {
    for count in 1..60usize {
        let all: Vec<_> = (0..count).collect();
        assert_eq!(Take::Whole.of("whole", 0..count), all);
    }
}

#[test]
#[should_panic(expected = "gone: no step to take")]
fn a_sweep_that_found_no_step_fails() {
    Take::Listed.of("gone", 0..0);
}

/// The one switch, given to a program of its own: the environment of this one is
/// shared by its tests.
#[test]
fn all_steps_takes_every_step_of_a_listed_sweep_once_and_in_order() {
    let probe = "fixed_lists::listed_steps_for_the_switch";
    let run = |switch: Option<&str>| {
        let mut one = std::process::Command::new(std::env::current_exe().unwrap());
        one.args(["--exact", probe, "--ignored", "--nocapture"]);
        one.env_remove("LAYERFS_TEST_ALL_STEPS");
        if let Some(value) = switch {
            one.env("LAYERFS_TEST_ALL_STEPS", value);
        }
        let done = one.output().unwrap();
        let said = String::from_utf8(done.stdout).unwrap();
        (done.status.success(), said)
    };
    let (passed, said) = run(None);
    assert!(passed && said.contains("STEPS probe: 13 of 58, 45 left out; --all-steps"));
    assert!(said.contains(&format!("TAKEN {:?}", listed((0..58).collect()))));
    let (passed, said) = run(Some("1"));
    assert!(passed && said.contains("STEPS probe: all 58"), "{said}");
    assert!(said.contains(&format!("TAKEN {:?}", (0..58).collect::<Vec<_>>())));
    for wrong in ["0", "all", ""] {
        assert!(!run(Some(wrong)).0, "{wrong:?} is refused");
    }
}

#[test]
#[ignore = "run by the test above it, in a program of its own"]
fn listed_steps_for_the_switch() {
    println!("TAKEN {:?}", Take::Listed.of("probe", 0..58));
}

#[test]
fn two_parts_take_every_step_and_their_lists_the_whole_list() {
    for count in 0..60usize {
        let parts = |count| [part(1, 0..count), part(2, 0..count)];
        assert_eq!(
            sorted(parts(count).concat()),
            (0..count).collect::<Vec<_>>()
        );
        let lists = sorted(parts(count).map(listed).concat());
        for step in listed((0..count).collect()) {
            assert!(lists.contains(&step), "{step} of {count}");
        }
        // each part has a last step of its own
        assert!(
            lists.len() <= count.div_ceil(EVERY) + 2,
            "{count}: {lists:?}"
        );
        // the other test met more steps: none up to the shorter count is missing
        let met = [part(1, 0..count), part(2, 0..count + 7)].concat();
        assert!((0..count).all(|step| met.contains(&step)), "{count}");
    }
}
