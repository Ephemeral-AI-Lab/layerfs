//! Match complete logical lines and emit each context line at most once.
use super::window::{self, Line};
use crate::families::args::{flag, invalid};
use crate::filesystem::change::run::path;
use layerfs_content::{compare::EntryFacts, file::FileView, AuthenticatedObjects};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;

const DISPLAY_BYTES: usize = 1024;
const MATCH_BYTES: usize = 1024 * 1024;
pub const MAX_CONTEXT: usize = 2000;

pub struct Options {
    pub paths: Vec<String>,
    pub extended: bool,
    pub files_only: bool,
    pub count: bool,
    regex: Option<Regex>,
    before: usize,
    after: usize,
}

impl Options {
    pub fn of(args: &SdkValue, pattern: &str) -> Result<Self, SdkRefusal> {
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
        let regex = if extended && !flag(args, "fixed", false)? {
            let fold = flag(args, "ignoreCase", false)?;
            Some(
                RegexBuilder::new(pattern)
                    .case_insensitive(fold)
                    .build()
                    .map_err(|error| invalid(format!("invalid grep pattern: {error}")))?,
            )
        } else {
            None
        };
        Ok(Self {
            paths,
            extended,
            files_only,
            count,
            regex,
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

fn context(args: &SdkValue, key: &str) -> Result<usize, SdkRefusal> {
    match args.get(key) {
        None | Some(SdkValue::Null) => Ok(0),
        Some(SdkValue::Int(n)) if (0..=MAX_CONTEXT as i64).contains(n) => Ok(*n as usize),
        _ => Err(invalid(format!("{key} context must be 0 to {MAX_CONTEXT}"))),
    }
}
