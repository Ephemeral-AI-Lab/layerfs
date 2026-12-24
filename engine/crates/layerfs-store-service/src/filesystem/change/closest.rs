//! A missing edit may quote one close match from its existing before-image.
//! This never opens a file, changes a match or decides whether an edit runs.
use std::cmp::Ordering;
use std::fmt::Write;
use std::ops::Range;

const MAX_CHARS: usize = 256;
const MAX_DISTANCE: usize = 8;
const MAX_HITS: usize = 32;

/// Keep only seeds we could check in full. Common indentation can hit
/// thousands of times. Never let it crowd out a rare identifier.
fn seeds(text: &str, needle: &[char], parts: usize) -> Vec<Seed> {
    let mut seeds = Vec::new();
    for part in 0..parts {
        let from = part * needle.len() / parts;
        let to = (part + 1) * needle.len() / parts;
        let seed: String = needle[from..to].iter().collect();
        let mut hits = Vec::new();
        let mut next = 0;
        while let Some(at) = text[next..].find(&seed) {
            let start = next + at;
            hits.push(start);
            if hits.len() > MAX_HITS {
                break;
            }
            // Advance one character, not one seed: hits may overlap.
            next = start + needle[from].len_utf8();
        }
        if hits.len() <= MAX_HITS {
            seeds.push(Seed {
                from,
                to,
                bytes: seed.len(),
                hits,
            });
        }
    }
    seeds.sort_unstable_by_key(|seed| seed.hits.len());
    seeds
}

struct Seed {
    from: usize,
    to: usize,
    bytes: usize,
    hits: Vec<usize>,
}

/// A span at distance d or less must retain at least one of any d+1
/// disjoint seeds. Once that many have been checked in full, no unchecked
/// span can tie or beat the best score. Otherwise omit the suggestion.
fn closest(text: &str, old: &str) -> Option<Range<usize>> {
    let needle: Vec<char> = old.chars().take(MAX_CHARS + 1).collect();
    let len = needle.len();
    if !(6..=MAX_CHARS).contains(&len) || old.trim().is_empty() {
        return None;
    }
    let limit = (len / 5).min(MAX_DISTANCE);
    let mut remaining = MAX_HITS;
    let mut best = None;
    let mut score = limit + 1;
    let mut tied = false;
    for (checked, seed) in seeds(text, &needle, limit + 1).into_iter().enumerate() {
        remaining = remaining.checked_sub(seed.hits.len())?;
        for start in seed.hits {
            let end = start + seed.bytes;
            let budget = limit.min(score);
            let Some(left) = extend(
                needle[..seed.from].iter().rev().copied(),
                text[..start].chars().rev(),
                budget,
            ) else {
                continue;
            };
            let Some(right) = extend(
                needle[seed.to..].iter().copied(),
                text[end..].chars(),
                budget - left.distance,
            ) else {
                continue;
            };
            let span = start - left.bytes..end + right.bytes;
            let distance = left.distance + right.distance;
            match distance.cmp(&score) {
                Ordering::Less => {
                    score = distance;
                    best = Some(span);
                    tied = left.tied || right.tied;
                }
                Ordering::Equal => {
                    tied |= left.tied || right.tied || best.as_ref() != Some(&span);
                }
                Ordering::Greater => {}
            }
        }
        if checked + 1 > score {
            return best.filter(|_| !tied);
        }
    }
    None
}

#[derive(Default)]
struct Extension {
    distance: usize,
    bytes: usize,
    tied: bool,
}

/// Find the closest prefix on one side, starting at the seed and going
/// outwards. Different endpoints can tie even when the seed is unique.
fn extend(
    pattern: impl ExactSizeIterator<Item = char>,
    side: impl Iterator<Item = char>,
    limit: usize,
) -> Option<Extension> {
    let len = pattern.len();
    if len == 0 {
        return Some(Extension::default());
    }
    let chars: Vec<char> = side.take(len + limit).collect();
    if chars.len() + limit < len {
        return None;
    }

    // Row i holds only columns j within limit of i. Two sentinel cells
    // keep insertions and deletions outside the band out of the minimum.
    let outside = limit + 1;
    let center = limit + 1;
    let mut previous = [outside; 2 * MAX_DISTANCE + 3];
    for j in 0..=limit.min(chars.len()) {
        previous[center + j] = j;
    }
    for (index, c) in pattern.enumerate() {
        let i = index + 1;
        let mut row = [outside; 2 * MAX_DISTANCE + 3];
        let mut lowest = outside;
        for j in i.saturating_sub(limit)..=(i + limit).min(chars.len()) {
            let b = center + j - i;
            row[b] = if j == 0 {
                i
            } else {
                let replace = previous[b] + usize::from(c != chars[j - 1]);
                replace.min(previous[b + 1] + 1).min(row[b - 1] + 1)
            };
            lowest = lowest.min(row[b]);
        }
        if lowest > limit {
            return None;
        }
        previous = row;
    }
    let lengths = len.saturating_sub(limit)..=chars.len();
    let cost = |j: usize| previous[center + j - len];
    let distance = lengths.clone().map(cost).min()?;
    let mut nearest = lengths.filter(|&j| cost(j) == distance);
    let used = nearest.next()?;
    let bytes = chars[..used].iter().map(|c| c.len_utf8()).sum();
    Some(Extension {
        distance,
        bytes,
        tied: nearest.next().is_some(),
    })
}

/// Center up to three numbered lines on the first difference, even if
/// the text the caller supplied starts several lines earlier.
pub(super) fn append(message: &mut String, text: &str, old: &str) {
    let Some(span) = closest(text, old) else {
        return;
    };
    let common: usize = text[span.clone()]
        .chars()
        .zip(old.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let at = span.start + common;
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let number = 1 + text[..start].bytes().filter(|&b| b == b'\n').count();
    message.push_str("\nclosest match");
    message.push_str(endings(&text[span], old));
    if start != 0 {
        let previous = &text[..start - 1];
        line(
            message,
            number - 1,
            previous.rsplit('\n').next().unwrap_or(""),
            0,
        );
    }
    let mut lines = text[start..].splitn(3, '\n');
    line(message, number, lines.next().unwrap_or(""), at - start);
    if let Some(next) = lines.next() {
        if !next.is_empty() || lines.next().is_some() {
            line(message, number + 1, next, 0);
        }
    }
}

/// The excerpt leaves line endings out. Name them when they differ, or the
/// quoted lines can look the same as the text that was refused.
fn endings(found: &str, old: &str) -> &'static str {
    let crlf = |text: &str| text.contains("\r\n");
    let lf = |text: &str| text.split('\n').rev().skip(1).any(|l| !l.ends_with('\r'));
    if crlf(found) && lf(old) {
        " (its lines end in CRLF)"
    } else if lf(found) && crlf(old) {
        " (its lines end in LF)"
    } else {
        ""
    }
}

/// Keep the new message suffix below 512 bytes, including line labels.
/// Escape terminal controls before measuring the displayed text. A tab
/// stays a tab, so that a quoted line can be used as the next old text.
fn line(message: &mut String, number: usize, text: &str, focus: usize) {
    let _ = write!(message, "\n{number}| ");
    let text = text.strip_suffix('\r').unwrap_or(text);
    if text.len() <= 128 && !text.chars().any(escape) {
        message.push_str(text);
        return;
    }
    let mut start = focus.min(text.len());
    let mut room = 48usize;
    for (at, c) in text[..start].char_indices().rev() {
        let size = if escape(c) {
            c.escape_debug().map(char::len_utf8).sum()
        } else {
            c.len_utf8()
        };
        let Some(left) = room.checked_sub(size) else {
            break;
        };
        room = left;
        start = at;
    }
    if start > 0 {
        message.push('…');
    }
    let begin = message.len();
    for c in text[start..].chars() {
        let mark = message.len();
        if escape(c) {
            message.extend(c.escape_debug());
        } else {
            message.push(c);
        }
        if message.len() - begin > 128 {
            message.truncate(mark);
            message.push('…');
            break;
        }
    }
}

fn escape(c: char) -> bool {
    (c != '\t' && c.is_control()) || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}
