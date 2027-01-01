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
pub(crate) const MATCH_BYTES: usize = 1024 * 1024;

pub(super) fn line_too_long(n: u64) -> SdkRefusal {
    invalid(format!("line {n} exceeds the 1 MiB grep line limit"))
}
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
    /// Exact literal bytes searched without compiling a regex (any length).
    Fixed(super::bytes_scan::OwnedFinder),
    /// ASCII case-folded literal bytes searched without compiling a regex (any length).
    FixedFold(super::bytes_scan::OwnedFinderFold),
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
                true if !pattern.is_empty() && !fold => Whole::Fixed(
                    super::bytes_scan::OwnedFinder::new(pattern.as_bytes().into()),
                ),
                true if !pattern.is_empty() => Whole::FixedFold(
                    super::bytes_scan::OwnedFinderFold::new(pattern.as_bytes().into()),
                ),
                _ => Whole::None,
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
        self.regex.is_none() && self.before == 0 && self.after == 0
    }

    /// Whether one search over the file's whole text shows that no line of it
    /// matches: true only of a text at hand (`view` of a whole-file root)
    /// that a scan would read to its end, so without a NUL, invalid UTF-8 or
    /// a line past the limit. An expression's line also ends before a CR,
    /// which `$` in the text does not, so a text with one goes line by line.
    pub fn absent(&self, view: Option<&FileView>) -> bool {
        let Some(Ok(Some(bytes))) = view.map(FileView::whole_file_bytes) else {
            return false;
        };
        self.absent_bytes(bytes)
    }

    /// Whole-text rejection directly over raw whole-file payload bytes.
    pub fn absent_bytes(&self, bytes: &[u8]) -> bool {
        if bytes.len() > MATCH_BYTES {
            return false;
        }
        if let Whole::Fixed(finder) = &self.whole {
            let finder = finder.as_finder();
            if super::bytes_scan::ascii_no_nul_lacks(bytes, &finder) {
                return true;
            }
            let clean = match super::bytes_scan::ascii_no_nul(bytes, false) {
                Ok(()) => true,
                Err(at) => {
                    let tail = &bytes[at..];
                    super::bytes_scan::find_byte(0, tail).is_none()
                        && std::str::from_utf8(tail).is_ok()
                }
            };
            return clean && finder.find(bytes).is_none();
        }
        if let Whole::FixedFold(finder) = &self.whole {
            let clean = match super::bytes_scan::ascii_no_nul(bytes, false) {
                Ok(()) => true,
                Err(at) => {
                    let tail = &bytes[at..];
                    super::bytes_scan::find_byte(0, tail).is_none()
                        && std::str::from_utf8(tail).is_ok()
                }
            };
            return clean && finder.as_finder().find(bytes).is_none();
        }
        let (find, cr) = match (&self.whole, &self.regex) {
            (Whole::Regex, Some(regex)) => (regex, true),
            _ => return false,
        };
        let clean = match super::bytes_scan::ascii_no_nul(bytes, cr) {
            Ok(()) => true,
            Err(at) => {
                let tail = &bytes[at..];
                super::bytes_scan::find_byte(0, tail).is_none()
                    && !(cr && super::bytes_scan::find_byte(b'\r', tail).is_some())
            }
        };
        clean && std::str::from_utf8(bytes).is_ok_and(|text| !find.is_match(text))
    }

    /// Checks whether raw whole-file payload bytes contain any matching line
    /// (for regex or context pre-sifting) without allocating a `FileView`.
    pub(super) fn has_match_bytes(
        &self,
        bytes: &[u8],
        pattern: &str,
        fold: bool,
    ) -> Result<bool, SdkRefusal> {
        if bytes.is_empty() {
            return Ok(false);
        }
        let (text, bad) = window::checked(bytes, 0, bytes.len() as u64, true);
        let raw = text.as_bytes();
        let finder = (self.regex.is_none() && !pattern.is_empty())
            .then(|| super::bytes_scan::AnyFinder::new(pattern.as_bytes(), fold));
        let mut pos = 0;
        let mut line_no = 1u64;
        while let Some(i) = super::bytes_scan::find_byte(b'\n', &raw[pos..]) {
            let line_len = i + 1;
            if line_len > MATCH_BYTES {
                return Err(line_too_long(line_no));
            }
            let line = &text[pos..pos + line_len];
            let matched = match &self.regex {
                Some(regex) => {
                    let body = line.strip_suffix('\n').unwrap_or(line);
                    let body = body.strip_suffix('\r').unwrap_or(body);
                    regex.is_match(body)
                }
                None => finder
                    .as_ref()
                    .is_none_or(|f| f.find(line.as_bytes()).is_some()),
            };
            if matched {
                return Ok(true);
            }
            line_no += 1;
            pos += line_len;
        }
        if bad {
            return Err(window::binary());
        }
        if pos < raw.len() {
            if raw.len() - pos > MATCH_BYTES {
                return Err(line_too_long(line_no));
            }
            let line = &text[pos..];
            let matched = match &self.regex {
                Some(regex) => {
                    let body = line.strip_suffix('\r').unwrap_or(line);
                    regex.is_match(body)
                }
                None => finder
                    .as_ref()
                    .is_none_or(|f| f.find(line.as_bytes()).is_some()),
            };
            return Ok(matched);
        }
        Ok(false)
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
        let finder = (self.regex.is_none() && !pattern.is_empty())
            .then(|| super::bytes_scan::AnyFinder::new(pattern.as_bytes(), fold));
        let mut pending = VecDeque::new();
        let mut following = start_following;
        window::lines_in_from_borrowed(
            reader,
            entry,
            view,
            start_offset,
            start_line,
            MATCH_BYTES,
            start_line,
            u64::MAX,
            |n, raw, full_len, end_offset, truncated| {
                if truncated {
                    return Err(line_too_long(n));
                }
                let matched = match &self.regex {
                    Some(regex) => {
                        let text = raw.strip_suffix('\n').unwrap_or(raw);
                        let text = text.strip_suffix('\r').unwrap_or(text);
                        regex.is_match(text)
                    }
                    None => finder
                        .as_ref()
                        .is_none_or(|finder| finder.find(raw.as_bytes()).is_some()),
                };
                if !matched && following == 0 && self.before == 0 {
                    return Ok(true);
                }
                let mut shown = raw;
                let mut clipped = false;
                if shown.len() > DISPLAY_BYTES {
                    let mut end = DISPLAY_BYTES;
                    while !shown.is_char_boundary(end) {
                        end -= 1;
                    }
                    shown = &shown[..end];
                    clipped = true;
                }
                let line = Line {
                    text: shown.to_owned(),
                    bytes: full_len as u64,
                    end_offset,
                    truncated: clipped,
                    matched,
                };
                if matched {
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
                    if pending.len() == self.before {
                        pending.pop_front();
                    }
                    pending.push_back((n, line));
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

fn context(args: &SdkValue, key: &str) -> Result<usize, SdkRefusal> {
    match args.get(key) {
        None | Some(SdkValue::Null) => Ok(0),
        Some(SdkValue::Int(n)) if (0..=MAX_CONTEXT as i64).contains(n) => Ok(*n as usize),
        _ => Err(invalid(format!("{key} context must be 0 to {MAX_CONTEXT}"))),
    }
}
