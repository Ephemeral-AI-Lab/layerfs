//! Repeated cases take turns (owner, 2026-12-26): the steps a fault sweep
//! breaks, the sizes, chains and seeds one check repeats. A run takes every
//! fifth case, the next turn the cases after them, and [`TURNS`] turns every
//! case, so no case is gone for good.
//!
//! `LAYERFS_TEST_TURN` names the turn, `1` to `5`, or `all` for every case in
//! one run (a long sweep can then pass the 120 s ceiling). Without it the day
//! names the turn, so runs on five days in a row take every case. Each test
//! prints its turn: `LAYERFS_TEST_TURN=<turn>` repeats a run that failed.
//! `tools/ci_tests.py` turns its lists of tests the same way.

/// How many turns take every case.
pub const TURNS: usize = 5;

/// The turn of this run, from 0; `None` for every case.
pub fn turn() -> Option<usize> {
    match std::env::var("LAYERFS_TEST_TURN") {
        Ok(text) => named(&text),
        Err(_) => {
            let now = std::time::SystemTime::now();
            let since = now.duration_since(std::time::UNIX_EPOCH).unwrap();
            Some((since.as_secs() / 86_400) as usize % TURNS)
        }
    }
}

/// The turn `LAYERFS_TEST_TURN` names.
pub fn named(text: &str) -> Option<usize> {
    if text == "all" {
        return None;
    }
    let turn = text.parse().ok().filter(|turn| (1..=TURNS).contains(turn));
    Some(turn.unwrap_or_else(|| panic!("LAYERFS_TEST_TURN={text}: 1 to {TURNS} or all")) - 1)
}

/// The cases of `label` that are due in this run, never none of some.
pub fn this_turn<T>(label: &str, cases: impl IntoIterator<Item = T>) -> Vec<T> {
    let cases: Vec<T> = cases.into_iter().collect();
    let (turn, all) = (turn(), cases.len());
    let due = due(cases, turn);
    match turn {
        Some(turn) => println!(
            "TURN {label}: {} of {all} cases; LAYERFS_TEST_TURN={} repeats them, all takes every one",
            due.len(),
            turn + 1
        ),
        None => println!("TURN {label}: all {all} cases"),
    }
    due
}

/// The cases due in `turn`. Fewer cases than turns come round more often.
pub fn due<T>(cases: Vec<T>, turn: Option<usize>) -> Vec<T> {
    let every = cases.len().clamp(1, TURNS);
    let taken = |index: usize| turn.is_none_or(|turn| index % every == turn % every);
    let cases = cases.into_iter().enumerate();
    cases
        .filter(|(index, _)| taken(*index))
        .map(|(_, case)| case)
        .collect()
}
