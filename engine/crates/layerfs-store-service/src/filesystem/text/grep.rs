//! Match complete logical lines and emit each context line at most once.
use super::window::{self, Line};
use crate::families::args::{flag, invalid};
use crate::filesystem::path::path;
use layerfs_content::{
    file::FileView, filesystem::tree::entries::EntryFacts, AuthenticatedObjects,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;

const DISPLAY_BYTES: usize = 1024;
const MATCH_BYTES: usize = 1024 * 1024;
/// Bytes of the longest literal a whole text is searched for: to compile it
/// for that takes about 300 KiB at this length where its letters may have
/// either case, and for a longer one a thousand times its bytes.
const WHOLE_LITERAL: usize = 256;
pub const MAX_CONTEXT: usize = 2000;

pub struct Options {
    pub paths: Vec<String>,
    pub extended: bool,
    pub files_only: bool,
    pub count: bool,
    regex: Option<Regex>,
    /// What a file's whole text is searched for first ([`Self::absent`]).
    whole: Whole,
    before: usize,
    after: usize,
}

/// The search that shows at once that a file's text has no matching line.
enum Whole {
    /// The lines' own expression: a line matches it only where the text does.
    Regex,
    /// The literal, for lines that must contain it.
    Literal(Regex),
    /// None: the lines alone show it.
    None,
}

impl Options {
    /// The options of the call `args`. Only with `whole` does
    /// [`Self::absent`] search whole texts, and is a literal compiled for it.
    pub fn of(args: &SdkValue, pattern: &str, whole: bool) -> Result<Self, SdkRefusal> {
        let paths = match args.get("paths") {
            None | Some(SdkValue::Null) => Vec::new(),
            Some(SdkValue::List(paths)) => paths
                .iter()
                .map(|value| match value {
                    SdkValue::Text(value) => path(value),
                    _ => Err(invalid("paths must be a list of absolute paths")),
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(invalid("paths must be a list of absolute paths")),
        };
        let extended = flag(args, "extended", false)?;
        let files_only = flag(args, "filesOnly", false)?;
        let count = flag(args, "count", false)?;
        let before = context(args, "before")?;
        let after = context(args, "after")?;
        if files_only && count {
            return Err(invalid(
                "--files-only and --count select different output modes",
            ));
        }
        if (files_only || count) && (before > 0 || after > 0) {
            return Err(invalid("context requires line output"));
        }
        let (regex, whole) = if extended && !flag(args, "fixed", false)? {
            let fold = flag(args, "ignoreCase", false)?;
            // `^` and `$` at every line are a line's two ends, as without
            // the flag, since it holds no LF, and in a file's whole text
            // the ends of each of its lines.
            let by_line = by_line(pattern);
            let regex = RegexBuilder::new(pattern)
                .case_insensitive(fold)
                .multi_line(by_line)
                .build()
                .map_err(|error| invalid(format!("invalid grep pattern: {error}")))?;
            let whole = match whole && by_line {
                true => Whole::Regex,
                false => Whole::None,
            };
            (Some(regex), whole)
        } else {
            let fold = matches!(args.get("ignoreCase"), Some(SdkValue::Bool(true)));
            let whole = match whole {
                true => literal(pattern, fold),
                false => Whole::None,
            };
            (None, whole)
        };
        Ok(Self {
            paths,
            extended,
            files_only,
            count,
            regex,
            whole,
            before,
            after,
        })
    }

    pub fn summary(&self) -> bool {
        self.files_only || self.count
    }

    pub fn uses_literal_scan(&self) -> bool {
        self.regex.is_none() && self.before == 0 && self.after == 0 && !self.summary()
    }

    /// Whether one search over the file's whole text shows that no line of it
    /// matches: true only of a text at hand (`view` of a whole-file root)
    /// that a scan would read to its end, so without a NUL, invalid UTF-8 or
    /// a line past the limit. An expression's line also ends before a CR,
    /// which `$` in the text does not, so a text with one goes line by line.
    pub fn absent(&self, view: Option<&FileView>) -> bool {
        let (find, cr) = match (&self.whole, &self.regex) {
            (Whole::Regex, Some(regex)) => (regex, true),
            (Whole::Literal(literal), _) => (literal, false),
            _ => return false,
        };
        let Some(Ok(Some(bytes))) = view.map(FileView::whole_file_bytes) else {
            return false;
        };
        bytes.len() <= MATCH_BYTES
            && memchr::memchr(0, bytes).is_none()
            && !(cr && memchr::memchr(b'\r', bytes).is_some())
            && std::str::from_utf8(bytes).is_ok_and(|text| !find.is_match(text))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn scan_from(
        &self,
        reader: &dyn AuthenticatedObjects,
        entry: &EntryFacts,
        view: Option<FileView>,
        pattern: &str,
        fold: bool,
        start_offset: u64,
        start_line: u64,
        start_following: usize,
        mut emit: impl FnMut(u64, Line, usize) -> bool,
    ) -> Result<(), SdkRefusal> {
        let pattern = if fold {
            pattern.to_ascii_lowercase()
        } else {
            pattern.to_owned()
        };
        let mut pending = VecDeque::new();
        let mut following = start_following;
        window::lines_in_from(
            reader,
            entry,
            view,
            start_offset,
            start_line,
            MATCH_BYTES,
            start_line,
            u64::MAX,
            |n, mut line| {
                if line.truncated {
                    return Err(invalid(format!(
                        "line {n} exceeds the 1 MiB grep line limit"
                    )));
                }
                line.matched = match &self.regex {
                    Some(regex) => {
                        let text = line.text.strip_suffix('\n').unwrap_or(&line.text);
                        let text = text.strip_suffix('\r').unwrap_or(text);
                        regex.is_match(text)
                    }
                    None if fold => line.text.to_ascii_lowercase().contains(&pattern),
                    None => line.text.contains(&pattern),
                };
                if line.text.len() > DISPLAY_BYTES {
                    let mut end = DISPLAY_BYTES;
                    while !line.text.is_char_boundary(end) {
                        end -= 1;
                    }
                    line.text.truncate(end);
                    line.truncated = true;
                }
                if line.matched {
                    for (n, before) in pending.drain(..) {
                        if !emit(n, before, 0) {
                            return Ok(false);
                        }
                    }
                    following = self.after;
                    Ok(emit(n, line, following))
                } else if following > 0 {
                    following -= 1;
                    Ok(emit(n, line, following))
                } else {
                    if self.before > 0 {
                        if pending.len() == self.before {
                            pending.pop_front();
                        }
                        pending.push_back((n, line));
                    }
                    Ok(true)
                }
            },
        )?;
        Ok(())
    }
}

/// Whether a line on its own matches `pattern`, `^` and `$` at every line,
/// only where the text around it does: every other part of an expression
/// reads characters or word boundaries, which a line's end is in both. Not so
/// when it names the text's own ends, or may turn that flag off or a CR into
/// a line's end. Flags stand right behind a `(?`, but where `x` is on blanks
/// and comments may lie between the two characters: an expression that turns
/// `x` on is not read further.
fn by_line(pattern: &str) -> bool {
    let flags = |group: &str| group.find([')', ':', '<']).map_or(group.len(), |end| end);
    let other = |group: &str| group[..flags(group)].contains(['-', 'R', 'x']);
    !pattern.contains("\\A") && !pattern.contains("\\z") && !pattern.split("(?").skip(1).any(other)
}

/// A literal, its ASCII letters in either case with `fold`, as the search of
/// a whole text; none when it is longer than [`WHOLE_LITERAL`].
fn literal(pattern: &str, fold: bool) -> Whole {
    if pattern.len() > WHOLE_LITERAL {
        return Whole::None;
    }
    let either = |c: char| match c.is_ascii_alphabetic() {
        true => format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()),
        false => regex::escape(&c.to_string()),
    };
    let text = match fold {
        true => pattern.chars().map(either).collect(),
        false => regex::escape(pattern),
    };
    Regex::new(&text).map_or(Whole::None, Whole::Literal)
}

fn context(args: &SdkValue, key: &str) -> Result<usize, SdkRefusal> {
    match args.get(key) {
        None | Some(SdkValue::Null) => Ok(0),
        Some(SdkValue::Int(n)) if (0..=MAX_CONTEXT as i64).contains(n) => Ok(*n as usize),
        _ => Err(invalid(format!("{key} context must be 0 to {MAX_CONTEXT}"))),
    }
}
