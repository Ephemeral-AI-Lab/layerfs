//! Line differences past the table bound (#517): the middle is matched on the
//! lines that occur once on each side, so distant edits merge cleanly and
//! blame keeps the lines between them; a middle with no such line stays one
//! block, and the gaps share one table's budget.

use layerfs_content::compare::text::{
    diff_lines, lines, match_lines_with_exactness, DiffLine, LineOp,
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
fn conflict_locations_include_line_breaks_in_marker_labels() {
    for labels in [["a\nb", "c"], ["a", "b\r\nc\n"], ["a\n", "b\nc"]] {
        let merged = merge3("1\nx\n2\ny\n3", "A\nx\nB\ny\nC", "D\nx\nE\ny\nF", labels).unwrap();
        let openings: Vec<_> = merged
            .text
            .split('\n')
            .enumerate()
            .filter_map(|(i, line)| line.starts_with("<<<<<<< ").then_some(i + 1))
            .collect();
        assert_eq!(openings.len(), 3);
        assert_eq!(
            merged.hunks.iter().map(|h| h.line).collect::<Vec<_>>(),
            openings
        );
        assert!(merged.text.contains(&format!(
            "<<<<<<< {}\nA\n=======\nD\n>>>>>>> {}",
            labels[0], labels[1]
        )));
        // The text is sized before it is written, labels included.
        assert_eq!(merged.text.capacity(), merged.text.len());
    }
}

#[test]
fn distant_edits_past_the_table_bound_merge_cleanly() {
    // Lines 200 to 1300 are a 1101-line middle: 1102² cells exceed one table.
    let base = numbered(2000);
    let ours = edited(&base, &[(200, "A"), (1300, "A")]);
    let theirs = edited(&base, &[(600, "B")]);
    let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS).unwrap();
    assert!(merged.hunks.is_empty(), "{} hunks", merged.hunks.len());
    let both = edited(&base, &[(200, "A"), (600, "B"), (1300, "A")]);
    assert_eq!(merged.text, text(&both));
}

#[test]
fn an_overlap_past_the_table_bound_is_one_line_per_side() {
    let base = numbered(2000);
    let ours = edited(&base, &[(200, "A"), (1300, "A")]);
    let theirs = edited(&base, &[(1300, "B")]);
    let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS).unwrap();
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
        let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS).unwrap();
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
    let merged = merge3(&text(&base), &text(&ours), &text(&theirs), LABELS).unwrap();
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
    let (matched, _) = match_lines_with_exactness(&refs(&base), &refs(&new));
    let unmatched: Vec<usize> = (0..matched.len())
        .filter(|&i| matched[i].is_none())
        .map(|i| i + 1)
        .collect();
    assert_eq!(unmatched, [200, 1300]);
}

#[test]
fn gaps_past_the_bound_share_one_table_budget() {
    // Three gaps a table would align almost line by line, each closed by a
    // unique line: together far past one table, so only the first is
    // compared and the rest stay blocks.
    let (mut x, mut y) = (Vec::new(), Vec::new());
    for k in 0..3 {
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
    assert!(same >= 3 + 999, "{same}: the anchors and the first gap");
    assert!(same < 3 + 2 * 999, "{same}: more than one gap compared");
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
fn exactness_discloses_only_a_true_coarse_fallback() {
    // A middle of distinct numbered lines resolves on its unique lines: exact.
    let base = numbered(2000);
    let new = edited(&base, &[(200, "A"), (1300, "A")]);
    assert!(match_lines_with_exactness(&refs(&base), &refs(&new)).1);
    // A middle with no line on both sides stays one block: coarse.
    let x: Vec<String> = (0..1100).map(|i| format!("line{i}")).collect();
    let y: Vec<String> = (0..1100).map(|i| format!("other{i}")).collect();
    assert!(!match_lines_with_exactness(&refs(&x), &refs(&y)).1);
    // Gaps share one table budget: past it the remaining gaps are coarse.
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for k in 0..3 {
        for i in 0..1000 {
            left.push(["a", "b"][i % 2].to_owned());
            right.push(["b", "a"][i % 2].to_owned());
        }
        left.push(format!("unique{k}"));
        right.push(format!("unique{k}"));
    }
    assert!(!match_lines_with_exactness(&refs(&left), &refs(&right)).1);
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

/// What the loop of `indexed_lines_answer_as_split_lines_did` hashed on
/// `fd09ad1c74`, where every text was still split into its lines.
const SPLIT_LINES: &str = "ef54810c7ca6d9af6afda23a3f69e4204a4da756f2f5e180b7bd17dbca85bd72";

/// On indexed lines, `diff_lines`, `match_lines_with_exactness`
/// and `merge3` answer as they did on split lines: texts under and past the
/// table bound, with duplicate, unique, empty and CRLF lines, with and
/// without a final newline. The merged text is sized to its bytes.
#[test]
fn indexed_lines_answer_as_split_lines_did() {
    let edges = [
        ("", "", ""),
        ("\n", "\n", "\n"),
        ("", "a\n", "b\n"),
        ("a\nb\n", "b\n", "a\nb\nc\n"),
        ("a\r\nb\r\n", "a\r\nB\r\n", "a\r\nb\r\nc\r\n"),
        (
            "a\nb\nc\nd\ne\nf\ng\n",
            "a\nB\nc\nd\ne\nf\nG\n",
            "a\nb2\nc\nd\ne\nf\nH\n",
        ),
    ];
    let mut cases: Vec<_> = edges
        .iter()
        .map(|(b, o, t)| (b.to_string(), o.to_string(), t.to_string()))
        .collect();
    let mut seed = 0x402_u64;
    let mut below = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let words = ["", "a", "b", "ab", "a\r", "é"];
    // 1,100 and 1,300 lines a side are past one table. On alternate rounds
    // every seventh line is unique, to anchor on; on the rest none is.
    for round in 0..60 {
        let unique = round % 2 == 0;
        let count = [1, 2, 9, 1100, 1300][(round / 2) % 5];
        let base: Vec<String> = (0..count)
            .map(|i| match (unique && i % 7 == 0, below(4)) {
                (true, _) => format!("u{i}"),
                (_, 0) => String::new(),
                _ => words[below(words.len() as u64) as usize].to_owned(),
            })
            .collect();
        let mut sides = [base.clone(), base.clone()];
        let [ours, theirs] = &mut sides;
        for lines in [ours, theirs] {
            for _ in 0..below(5) {
                let at = below((lines.len() + 1) as u64) as usize;
                match below(3) {
                    0 if at < lines.len() => lines[at] = format!("e{}", below(u64::MAX)),
                    1 => lines.insert(at, format!("i{}", below(u64::MAX))),
                    _ if at < lines.len() => drop(lines.remove(at)),
                    _ => (),
                }
            }
        }
        let mut case = Vec::new();
        for lines in [&base, &sides[0], &sides[1]] {
            let mut text = lines.join("\n");
            if below(2) == 0 {
                text.push('\n');
            }
            case.push(text);
        }
        cases.push((case[0].clone(), case[1].clone(), case[2].clone()));
    }
    let mut digest = blake3::Hasher::new();
    for (base, ours, theirs) in &cases {
        let (b, o, t) = (lines(base), lines(ours), lines(theirs));
        for (x, y) in [(&b, &o), (&b, &t)] {
            for line in diff_lines(x, y) {
                digest.update(&[line.op as u8]);
                digest.update(line.text.as_bytes());
                digest.update(&[0]);
            }
            let (mapping, exact) = match_lines_with_exactness(x, y);
            digest.update(&[u8::from(exact); 2]);
            for at in mapping {
                digest.update(&at.map_or(u64::MAX, |j| j as u64).to_le_bytes());
            }
        }
        let merged = merge3(base, ours, theirs, LABELS).unwrap();
        assert_eq!(merged.text.capacity(), merged.text.len());
        digest.update(merged.text.as_bytes());
        for hunk in &merged.hunks {
            digest.update(&(hunk.line as u64).to_le_bytes());
            digest.update(hunk.ours.join("\n").as_bytes());
            digest.update(&[0]);
            digest.update(hunk.theirs.join("\n").as_bytes());
            digest.update(&[1]);
        }
    }
    let digest = digest.finalize().to_hex().to_string();
    assert_eq!(digest, SPLIT_LINES);
    let (base, ours, theirs) = &cases[5];
    let hunks: Vec<_> = merge3(base, ours, theirs, LABELS)
        .unwrap()
        .hunks
        .iter()
        .map(|hunk| hunk.line)
        .collect();
    assert_eq!(hunks, [2, 11]);
}
