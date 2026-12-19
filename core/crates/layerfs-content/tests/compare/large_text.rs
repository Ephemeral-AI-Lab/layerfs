//! Line differences past the table bound (#517): the middle is matched on the
//! lines that occur once on each side, so distant edits merge cleanly and
//! blame keeps the lines between them; a middle with no such line stays one
//! block, and the gaps share one table's budget.

use layerfs_content::compare::text::{
    diff_exact, diff_lines, match_lines, match_lines_with_exactness, DiffLine, LineOp,
};
use layerfs_content::merge::merge3;

const LABELS: [&str; 2] = ["ours", "theirs"];

/// `line1` … `line<n>`.
fn numbered(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("line{i}")).collect()
}

/// The lines, each ended by a newline.
fn text(lines: &[String]) -> String {
    lines.join("\n") + "\n"
}

fn refs(lines: &[String]) -> Vec<&str> {
    lines.iter().map(String::as_str).collect()
}

/// A copy with line `k` (1-based) of each edit tagged with its author.
fn edited(base: &[String], edits: &[(usize, &str)]) -> Vec<String> {
    let mut lines = base.to_vec();
    for &(k, who) in edits {
        lines[k - 1] = format!("{}-by-{who}", lines[k - 1]);
    }
    lines
}

/// The side a difference rebuilds when lines of `skip` are left out.
fn side(diff: &[DiffLine], skip: LineOp) -> Vec<&str> {
    diff.iter()
        .filter(|line| line.op != skip)
        .map(|line| line.text.as_str())
        .collect()
}

#[test]
fn distant_edits_past_the_table_bound_merge_cleanly() {
    // Lines 200 to 1300 are a 1101-line middle: 1102² cells exceed one table.
    let base = numbered(2000);
    let ours = edited(&base, &[(200, "A"), (1300, "A")]);
    let theirs = edited(&base, &[(600, "B")]);
    let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS);
    assert!(merged.hunks.is_empty(), "{} hunks", merged.hunks.len());
    let both = edited(&base, &[(200, "A"), (600, "B"), (1300, "A")]);
    assert_eq!(merged.text, text(&both));
}

#[test]
fn an_overlap_past_the_table_bound_is_one_line_per_side() {
    let base = numbered(2000);
    let ours = edited(&base, &[(200, "A"), (1300, "A")]);
    let theirs = edited(&base, &[(1300, "B")]);
    let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS);
    assert_eq!(merged.hunks.len(), 1);
    assert_eq!(merged.hunks[0].ours, ["line1300-by-A"]);
    assert_eq!(merged.hunks[0].theirs, ["line1300-by-B"]);
}

#[test]
fn a_moved_or_copied_line_keeps_a_distant_edit() {
    let base = numbered(2000);
    let theirs = edited(&base, &[(900, "B")]);
    let mut moved = edited(&base, &[(200, "A"), (1300, "A")]);
    let line = moved.remove(499);
    moved.insert(1499, line);
    let mut copied = edited(&base, &[(200, "A"), (1300, "A")]);
    copied.insert(1600, "line700".to_owned());
    for (label, ours) in [("moved", moved), ("copied", copied)] {
        let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS);
        assert!(
            merged.hunks.is_empty(),
            "{label}: {} hunks",
            merged.hunks.len()
        );
        let mut expected = ours.clone();
        let at = expected
            .iter()
            .position(|l| l == "line900")
            .expect("line900");
        expected[at] = "line900-by-B".to_owned();
        assert_eq!(merged.text, text(&expected), "{label}");
    }
}

#[test]
fn a_middle_with_no_unique_line_stays_one_block_and_loses_no_edit() {
    let shapes = ["{", "x", "}", ""];
    let base: Vec<String> = (0..3000).map(|i| shapes[i % 4].to_owned()).collect();
    let ours = edited(&base, &[(200, "A"), (2500, "A")]);
    let theirs = edited(&base, &[(1300, "B")]);
    let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS);
    assert_eq!(merged.hunks.len(), 1);
    let hunk = &merged.hunks[0];
    let by = |lines: &[String], who: &str| lines.iter().filter(|l| l.ends_with(who)).count();
    assert_eq!(by(&hunk.ours, "-by-A"), 2);
    assert_eq!(by(&hunk.theirs, "-by-B"), 1);
}

#[test]
fn blame_keeps_the_lines_between_distant_edits() {
    // `file.blame` gives an unmatched old line to the newer version.
    let base = numbered(2000);
    let new = edited(&base, &[(200, "A"), (1300, "A")]);
    let matched = match_lines(&refs(&base), &refs(&new));
    let unmatched: Vec<usize> = (0..matched.len())
        .filter(|&i| matched[i].is_none())
        .map(|i| i + 1)
        .collect();
    assert_eq!(unmatched, [200, 1300]);
}

#[test]
fn gaps_past_the_bound_share_one_table_budget() {
    // 500 gaps a table would align almost line by line, each closed by a
    // unique line: together far past one table, so only the first is
    // compared and the rest stay blocks.
    let (mut x, mut y) = (Vec::new(), Vec::new());
    for k in 0..500 {
        for i in 0..1000 {
            x.push(["a", "b"][i % 2].to_owned());
            y.push(["b", "a"][i % 2].to_owned());
        }
        x.push(format!("unique{k}"));
        y.push(format!("unique{k}"));
    }
    let diff = diff_lines(&refs(&x), &refs(&y));
    assert_eq!(side(&diff, LineOp::Added), refs(&x));
    assert_eq!(side(&diff, LineOp::Removed), refs(&y));
    let same = diff.iter().filter(|l| l.op == LineOp::Same).count();
    assert!(same >= 500 + 999, "{same}: the anchors and the first gap");
    assert!(same < 500 + 2 * 999, "{same}: more than one gap compared");
}

#[test]
fn differences_past_the_bound_rebuild_both_sides() {
    let mut seed = 0x517_u64;
    let mut below = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for round in 0..60 {
        let n = 1100 + (round % 4) * 600;
        let base: Vec<String> = (0..n)
            .map(|_| match below(10) {
                0..=2 => format!("d{}", below(6)),
                _ => format!("u{}", below(u64::MAX)),
            })
            .collect();
        let mut other = base.clone();
        for _ in 0..=below(12) {
            let at = below(other.len() as u64) as usize;
            let len = 1 + below(40) as usize;
            let end = (at + len).min(other.len());
            match below(3) {
                0 => other[at..end]
                    .iter_mut()
                    .for_each(|l| *l = format!("e{}", below(u64::MAX))),
                1 => other
                    .splice(at..at, (0..len).map(|i| format!("i{round}.{i}")))
                    .for_each(drop),
                _ => other.drain(at..end).for_each(drop),
            }
        }
        let (x, y) = (refs(&base), refs(&other));
        let diff = diff_lines(&x, &y);
        assert_eq!(side(&diff, LineOp::Added), x, "round {round}: left side");
        assert_eq!(side(&diff, LineOp::Removed), y, "round {round}: right side");
    }
}

/// A table of more than 4,096 cells compares the lines' numbers, a smaller
/// one the lines (#1265). On both sides of that size, and at it, the diff
/// rebuilds both inputs and keeps as many lines as their longest common
/// subsequence. Lines from four long values give many equal choices.
#[test]
fn a_table_is_minimal_whether_it_compares_lines_or_numbers() {
    let mut seed = 0x1265_u64;
    let mut below = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    // (m + 1) * (n + 1) cells: 3,968 and 3,920 compare lines, 4,096 is the
    // last that does, 4,160, 4,224 and 4,200 compare numbers.
    for (m, n) in [(61, 63), (39, 97), (63, 63), (64, 63), (63, 65), (99, 41)] {
        for round in 0..20 {
            let mut text = |count: usize| -> Vec<String> {
                (0..count)
                    .map(|_| format!("{}{}", "line ".repeat(40), below(4)))
                    .collect()
            };
            let (x, y) = (text(m), text(n));
            let diff = diff_lines(&refs(&x), &refs(&y));
            assert_eq!(
                side(&diff, LineOp::Added),
                refs(&x),
                "{m}x{n} round {round}"
            );
            assert_eq!(
                side(&diff, LineOp::Removed),
                refs(&y),
                "{m}x{n} round {round}"
            );
            let same = diff.iter().filter(|l| l.op == LineOp::Same).count();
            assert_eq!(same, common(&x, &y), "{m}x{n} round {round}: not minimal");
        }
    }
}

/// The length of the longest common subsequence of `x` and `y`.
fn common(x: &[String], y: &[String]) -> usize {
    let mut row = vec![0usize; y.len() + 1];
    for a in x {
        let mut diagonal = 0;
        for (j, b) in y.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if a == b {
                diagonal + 1
            } else {
                above.max(row[j])
            };
            diagonal = above;
        }
    }
    row[y.len()]
}

#[test]
fn diff_exact_discloses_only_a_true_coarse_fallback() {
    // A middle of distinct numbered lines resolves on its unique lines: exact.
    let base = numbered(2000);
    let new = edited(&base, &[(200, "A"), (1300, "A")]);
    assert!(diff_exact(&refs(&base), &refs(&new)));
    // A middle with no line on both sides stays one block: coarse.
    let x: Vec<String> = (0..1100).map(|i| format!("line{i}")).collect();
    let y: Vec<String> = (0..1100).map(|i| format!("other{i}")).collect();
    assert!(!diff_exact(&refs(&x), &refs(&y)));
    // Gaps share one table budget: past it the remaining gaps are coarse.
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for k in 0..500 {
        for i in 0..1000 {
            left.push(["a", "b"][i % 2].to_owned());
            right.push(["b", "a"][i % 2].to_owned());
        }
        left.push(format!("unique{k}"));
        right.push(format!("unique{k}"));
    }
    assert!(!diff_exact(&refs(&left), &refs(&right)));
}

#[test]
fn mapping_reports_exactness_at_and_beyond_the_table_budget() {
    let old = numbered(1990);
    for last in [1222, 1223, 1300] {
        let new = edited(&old, &[(200, "A"), (last, "A")]);
        let (mapping, exact) = match_lines_with_exactness(&refs(&old), &refs(&new));
        assert!(exact, "last edit at {last}");
        let expected: Vec<_> = (0..old.len())
            .map(|i| (i + 1 != 200 && i + 1 != last).then_some(i))
            .collect();
        assert_eq!(mapping, expected);
    }
}

#[test]
fn a_coarse_gap_does_not_hide_later_matches() {
    let mut old = vec!["old"; 1024];
    let mut new = vec!["new"; 1024];
    // Only "anchor" is unique. The final gap still has a small table available.
    old.extend(["anchor", "left", "same", "same", "end"]);
    new.extend(["anchor", "right", "same", "same", "other"]);
    let (mapping, exact) = match_lines_with_exactness(&old, &new);
    assert!(!exact);
    assert!(mapping[..1024].iter().all(Option::is_none));
    assert_eq!(
        &mapping[1024..],
        &[Some(1024), None, Some(1026), Some(1027), None]
    );
}

#[test]
fn one_sided_gaps_stay_exact_after_spending_the_table_budget() {
    // The 1023-by-1023 gap spends exactly 2^20 cells. Only the trailing gap changes.
    let mut old = vec!["old"; 1023];
    let mut new = vec!["new"; 1023];
    old.push("anchor");
    new.extend(["anchor", "added"]);
    for (a, b) in [(&old, &new), (&new, &old)] {
        let (mapping, exact) = match_lines_with_exactness(a, b);
        assert!(exact);
        assert_eq!(mapping[1023], Some(1023));
        assert_eq!(mapping.iter().flatten().count(), 1);
    }
    old.push("removed");
    let (_, exact) = match_lines_with_exactness(&old, &new);
    assert!(!exact);
}
