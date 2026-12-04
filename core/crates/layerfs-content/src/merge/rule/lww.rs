//! Last-writer-wins rules from `/.lww`.
//!
//! The file holds gitignore-style patterns, one per line; `#` starts a
//! comment, `!` negates, a trailing `/` is ignored, a pattern containing `/`
//! is anchored at the root, `*` and `?` stay within one name and `**` spans
//! names. `%include <file>` reads another file of the same tree (for example
//! `.gitignore`) in place. The last matching rule decides; a negated one
//! clears the match. A path both sides changed that a rule matches takes the
//! side with the newer modification time, ours on a tie, instead of merging.

use std::collections::BTreeMap;

use crate::error::ContentResult;

/// Path of the rules file.
pub const RULES_FILE: &str = "/.lww";
/// Distinct rules paths one load may read, including `/.lww`.
pub const MAXIMUM_RULE_FILES: usize = 16;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Token {
    Char(char),
    /// `?`: one character other than `/`.
    One,
    /// `*`: any run without `/`.
    Name,
    /// `**`: any run.
    Any,
    /// `**/` at a name boundary: zero or more complete directory names.
    Directories,
}

/// One parsed rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rule {
    /// The rule line as written.
    pub pattern: String,
    negated: bool,
    anchored: bool,
    tokens: Vec<Token>,
}

/// An ordered rule list.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Rules {
    rules: Vec<Rule>,
}

impl Rules {
    /// Loads `/.lww` and its includes through `read`, which returns a file's
    /// text or `None` when the path is absent or not a text file.
    pub fn load(
        read: &mut dyn FnMut(&str) -> ContentResult<Option<String>>,
    ) -> ContentResult<Self> {
        let mut rules = Self::default();
        let Some(text) = read(RULES_FILE)? else {
            return Ok(rules);
        };
        let root = RULES_FILE.trim_start_matches('/');
        let mut files = BTreeMap::new();
        Self::discover(root, text, read, &mut files)?;
        rules.append_latest_first(root, &mut files);
        rules.rules.reverse();
        Ok(rules)
    }

    /// One group of patterns in the rules-file syntax, in order: the last
    /// matching pattern decides and a negated one clears the match (#352
    /// F-057 merge units).
    pub fn of(patterns: &[String]) -> Self {
        Self {
            rules: patterns.iter().map(|pattern| parse(pattern)).collect(),
        }
    }

    /// True when no rule exists.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Reads files once, in forward include order, to preserve admission and
    /// errors. A missing file consumes one slot and contributes no rules.
    fn discover(
        name: &str,
        text: String,
        read: &mut dyn FnMut(&str) -> ContentResult<Option<String>>,
        files: &mut BTreeMap<String, String>,
    ) -> ContentResult<()> {
        files.insert(name.to_owned(), String::new());
        for include in text.split('\n').map(str::trim).filter_map(include_name) {
            if files.len() < MAXIMUM_RULE_FILES && !files.contains_key(include) {
                let text = read(&format!("/{include}"))?.unwrap_or_default();
                Self::discover(include, text, read, files)?;
            }
        }
        files.insert(name.to_owned(), text);
        Ok(())
    }

    /// In reverse expansion order the first visit supplies each rule's
    /// deciding occurrence. A repeated visit can only reach already visited
    /// files or an active ancestor that the include cycle would skip.
    fn append_latest_first(&mut self, name: &str, files: &mut BTreeMap<String, String>) {
        let Some(text) = files.remove(name) else {
            return;
        };
        for line in text.rsplit('\n').map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(include) = include_name(line) {
                self.append_latest_first(include, files);
            } else {
                self.rules.push(parse(line));
            }
        }
    }

    /// The deciding rule for an absolute path, if any.
    pub fn matching(&self, path: &str) -> Option<&Rule> {
        let path: Vec<char> = path.trim_start_matches('/').chars().collect();
        self.rules
            .iter()
            .rfind(|rule| rule.matches(&path, false))
            .filter(|rule| !rule.negated)
    }
}

fn include_name(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("%include")?;
    let include = rest.trim();
    (rest.starts_with(char::is_whitespace)
        && !include.is_empty()
        && !include.contains(char::is_whitespace))
    .then(|| include.trim_start_matches('/'))
}

fn parse(line: &str) -> Rule {
    let negated = line.starts_with('!');
    let body = if negated { &line[1..] } else { line };
    let body = body.strip_suffix('/').unwrap_or(body);
    let anchored = body.contains('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let mut tokens = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                if matches!(
                    tokens.last(),
                    None | Some(Token::Char('/') | Token::Directories)
                ) && chars.peek() == Some(&'/')
                {
                    chars.next();
                    Token::Directories
                } else {
                    Token::Any
                }
            }
            '*' => Token::Name,
            '?' => Token::One,
            other => Token::Char(other),
        });
    }
    Rule {
        pattern: line.to_owned(),
        negated,
        anchored,
        tokens,
    }
}

impl Rule {
    /// One pattern in the rules-file syntax, used as a path glob.
    pub fn glob(pattern: &str) -> Self {
        parse(pattern)
    }

    /// True when the pattern matches the whole absolute path, not only one
    /// of its parent directories.
    pub fn matches_path(&self, path: &str) -> bool {
        let path: Vec<char> = path.trim_start_matches('/').chars().collect();
        self.matches(&path, true)
    }

    /// Matches a whole run of names: starting at the path start (anchored) or
    /// after any `/`, ending at the path end or, unless `whole`, before a `/`.
    fn matches(&self, path: &[char], whole: bool) -> bool {
        let starts = std::iter::once(0).chain(if self.anchored {
            Vec::new()
        } else {
            (0..path.len())
                .filter(|&i| path[i] == '/')
                .map(|i| i + 1)
                .collect()
        });
        starts
            .into_iter()
            .any(|start| self.matches_from(path, start, whole))
    }

    fn matches_from(&self, path: &[char], start: usize, whole: bool) -> bool {
        let n = path.len();
        let mut current = vec![false; n + 1];
        current[start] = true;
        for token in &self.tokens {
            let mut next = vec![false; n + 1];
            match token {
                Token::Char(c) => {
                    for p in 0..n {
                        next[p + 1] = current[p] && path[p] == *c;
                    }
                }
                Token::One => {
                    for p in 0..n {
                        next[p + 1] = current[p] && path[p] != '/';
                    }
                }
                Token::Name => {
                    for p in 0..=n {
                        if current[p] {
                            next[p] = true;
                            let mut q = p;
                            while q < n && path[q] != '/' {
                                q += 1;
                                next[q] = true;
                            }
                        }
                    }
                }
                Token::Any => {
                    if let Some(first) = current.iter().position(|reached| *reached) {
                        next[first..].iter_mut().for_each(|reached| *reached = true);
                    }
                }
                Token::Directories => {
                    if let Some(first) = current.iter().position(|reached| *reached) {
                        next.clone_from(&current);
                        for p in first..n {
                            if path[p] == '/' {
                                next[p + 1] = true;
                            }
                        }
                    }
                }
            }
            current = next;
        }
        (0..=n).any(|p| current[p] && (p == n || (!whole && path[p] == '/')))
    }
}
