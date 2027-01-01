//! Last-writer-wins rules from `/.lww`.
//!
//! The file holds gitignore-style patterns, one per line; a line starting
//! with `#` is a comment (a `#` later in a line is part of its pattern, and
//! a merge that meets such a rule names it, #1149), `!` negates, a trailing `/` is ignored, a pattern containing `/`
//! is anchored at the root, `*` and `?` stay within one name and `**` spans
//! names. `%include <file>` reads another file of the same tree (for example
//! `.gitignore`) in place. The last matching rule decides; a negated one
//! clears the match. A path both sides changed that a rule matches takes the
//! side with the newer modification time, ours on a tie, instead of merging.

use std::collections::BTreeMap;

use crate::error::ContentResult;
use crate::filesystem::PathName;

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
    name_only: bool,
    literal_name: bool,
    ascii: bool,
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

    /// The patterns that hold a `#` after whitespace, in rule order. As in
    /// gitignore, only a whole line starting with `#` is a comment, so a
    /// trailing `# note` is part of its pattern and such a rule most likely
    /// matches nothing; a merge names them rather than stay silent (#1149).
    pub fn trailing_comments(&self) -> Vec<&str> {
        (self.rules.iter())
            .map(|rule| rule.pattern.as_str())
            .filter(|pattern| {
                let mut previous = None;
                pattern.chars().any(|c| {
                    let after_space = c == '#' && previous.is_some_and(char::is_whitespace);
                    previous = Some(c);
                    after_space
                })
            })
            .collect()
    }

    /// Reads files once, in forward include order, to preserve admission and
    /// errors. A missing file consumes one slot and contributes no rules.
    /// Only a file's rule and include lines are kept, and its source is
    /// released before its includes are read (#273), so a load holds at
    /// most one file's source at a time.
    fn discover(
        name: &str,
        text: String,
        read: &mut dyn FnMut(&str) -> ContentResult<Option<String>>,
        files: &mut BTreeMap<String, String>,
    ) -> ContentResult<()> {
        let kept = rule_lines(&text);
        drop(text);
        let text = kept;
        files.insert(name.to_owned(), String::new());
        for include in text.split('\n').filter_map(include_name) {
            if files.len() < MAXIMUM_RULE_FILES && !files.contains_key(&include) {
                let text = read(&format!("/{include}"))?.unwrap_or_default();
                Self::discover(&include, text, read, files)?;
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
                self.append_latest_first(&include, files);
            } else {
                self.rules.push(parse(line));
            }
        }
    }

    /// The deciding rule for an absolute path, if any.
    pub fn matching(&self, path: &str) -> Option<&Rule> {
        let rel = path.trim_start_matches('/');
        // One pair of state rows serves every rule of the lookup (#273).
        let mut rows = Rows::default();
        if rel.is_ascii() {
            let bytes = rel.as_bytes();
            let mut chars_cache: Option<Vec<char>> = None;
            return self
                .rules
                .iter()
                .rfind(|rule| {
                    if rule.ascii {
                        rule.matches_any_or_parent(bytes, &mut rows)
                    } else {
                        let chars = chars_cache.get_or_insert_with(|| rel.chars().collect());
                        rule.matches_any_or_parent(chars, &mut rows)
                    }
                })
                .filter(|rule| !rule.negated);
        }
        let path: Vec<char> = rel.chars().collect();
        self.rules
            .iter()
            .rfind(|rule| rule.matches_any_or_parent(&path, &mut rows))
            .filter(|rule| !rule.negated)
    }
}

/// The trimmed lines of `text` that are neither blank nor comments, each
/// ending in `\n`: what [`Rules::append_latest_first`] reads of a file.
fn rule_lines(text: &str) -> String {
    let mut kept = String::new();
    for line in text.split('\n').map(str::trim) {
        if !line.is_empty() && !line.starts_with('#') {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// The path a `%include` line names, without empty or `.` names. A path with
/// no name left, or with one no tree can hold (`..`, `\`, over 255 bytes),
/// is no include: the line stays an ordinary rule, so it cannot fail the
/// merge that loads it. Names are checked one by one, as a lookup does.
fn include_name(line: &str) -> Option<String> {
    let rest = line.strip_prefix("%include")?;
    let include = rest.trim();
    if !rest.starts_with(char::is_whitespace) || include.contains(char::is_whitespace) {
        return None;
    }
    let names: Vec<&str> = (include.split('/'))
        .filter(|name| !name.is_empty() && *name != ".")
        .collect();
    (!names.is_empty() && names.iter().all(|name| PathName::new(name).is_ok()))
        .then(|| names.join("/"))
}

fn parse(line: &str) -> Rule {
    let negated = line.starts_with('!');
    let body = if negated { &line[1..] } else { line };
    let body = body.strip_suffix('/').unwrap_or(body);
    // `**/` before one name lets it be anywhere, as the name alone does.
    let body = (body.strip_prefix("**/"))
        .filter(|name| !name.contains('/') && !name.contains("**"))
        .unwrap_or(body);
    let anchored = body.contains('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let name_only = !anchored && !body.contains("**");
    let literal_name = name_only && !body.contains(['*', '?']);
    let ascii = body.is_ascii();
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
        name_only,
        literal_name,
        ascii,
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
        let mut path = path.trim_start_matches('/');
        if self.name_only {
            // Only the last name can reach the path end without consuming a slash.
            path = path.rsplit('/').next().unwrap_or_default();
        }
        // A match ends where the path does, so the characters that end the
        // pattern end the path: most paths of a tree are decided here.
        let mut tokens = &self.tokens[..];
        while let [before @ .., Token::Char(last)] = tokens {
            let Some(rest) = path.strip_suffix(*last) else {
                return false;
            };
            (tokens, path) = (before, rest);
        }
        if self.anchored || self.name_only {
            while let [Token::Char(first), after @ ..] = tokens {
                let Some(rest) = path.strip_prefix(*first) else {
                    return false;
                };
                (tokens, path) = (after, rest);
            }
        }
        match tokens {
            [] => path.is_empty(),
            [Token::Name] if self.name_only => true,
            _ if self.ascii && path.is_ascii() => {
                self.matches_positions(tokens, path.as_bytes(), true, &mut Rows::default())
            }
            _ => {
                let path: Vec<char> = path.chars().collect();
                self.matches_positions(tokens, &path, true, &mut Rows::default())
            }
        }
    }

    fn matches_any_or_parent<T: MatchElem>(&self, path: &[T], rows: &mut Rows) -> bool {
        if self.name_only {
            return path.split(|&c| c.is_slash()).any(|name| {
                if self.literal_name {
                    self.matches_literal(name)
                } else {
                    self.matches_positions(&self.tokens, name, true, rows)
                }
            });
        }
        self.matches_positions(&self.tokens, path, false, rows)
    }

    fn matches_literal<T: MatchElem>(&self, name: &[T]) -> bool {
        let mut iter = name.iter().copied();
        self.tokens.iter().all(
            |token| matches!(token, Token::Char(c) if iter.next().is_some_and(|x| x.eq_char(*c))),
        ) && iter.next().is_none()
    }

    /// Every one of `tokens`, the first of the rule's, advances the union of
    /// the eligible starts in two reused rows. If a token reaches no
    /// position, later tokens cannot reach one.
    fn matches_positions<T: MatchElem>(
        &self,
        tokens: &[Token],
        path: &[T],
        whole: bool,
        rows: &mut Rows,
    ) -> bool {
        let n = path.len();
        let len = n + 1;
        let Rows { current, next } = rows;
        current.reset(len);
        current.set(0);
        if !self.anchored && !self.name_only {
            for (p, &c) in path.iter().enumerate() {
                if c.is_slash() {
                    current.set(p + 1);
                }
            }
        }
        let mut first = Some(0);
        for token in tokens {
            let Some(from) = first else {
                return false;
            };
            next.reset(len);
            match token {
                Token::Char(c) => {
                    for (p, elem) in path.iter().enumerate().take(n).skip(from) {
                        if current.get(p) && elem.eq_char(*c) {
                            next.set(p + 1);
                        }
                    }
                }
                Token::One => {
                    for (p, elem) in path.iter().enumerate().take(n).skip(from) {
                        if current.get(p) && !elem.is_slash() {
                            next.set(p + 1);
                        }
                    }
                }
                Token::Name => {
                    let mut reached = false;
                    for (p, elem) in path.iter().enumerate().take(n).skip(from) {
                        reached |= current.get(p);
                        if reached {
                            next.set(p);
                        }
                        reached &= !elem.is_slash();
                    }
                    if reached || current.get(n) {
                        next.set(n);
                    }
                }
                Token::Any => next.set_range_from(from, len),
                Token::Directories => {
                    next.copy_from(current, len);
                    for (p, elem) in path.iter().enumerate().take(n).skip(from) {
                        if elem.is_slash() {
                            next.set(p + 1);
                        }
                    }
                }
            }
            std::mem::swap(current, next);
            first = current.first_set(len);
        }
        first.is_some_and(|from| {
            (from..=n).any(|p| current.get(p) && (p == n || (!whole && path[p].is_slash())))
        })
    }
}

trait MatchElem: Copy {
    fn is_slash(self) -> bool;
    fn eq_char(self, c: char) -> bool;
}

impl MatchElem for char {
    #[inline]
    fn is_slash(self) -> bool {
        self == '/'
    }
    #[inline]
    fn eq_char(self, c: char) -> bool {
        self == c
    }
}

impl MatchElem for u8 {
    #[inline]
    fn is_slash(self) -> bool {
        self == b'/'
    }
    #[inline]
    fn eq_char(self, c: char) -> bool {
        self as char == c
    }
}

/// One matcher state row: stack `[u64; 4]` bitset for paths up to 255 bytes,
/// heap `Vec<bool>` fallback beyond that.
#[derive(Default)]
struct Row {
    bits: [u64; 4],
    wide: Vec<bool>,
    use_wide: bool,
}

impl Row {
    #[inline]
    fn reset(&mut self, len: usize) {
        if len <= 256 {
            self.use_wide = false;
            self.bits = [0; 4];
        } else {
            self.use_wide = true;
            self.wide.clear();
            self.wide.resize(len, false);
        }
    }

    #[inline]
    fn get(&self, i: usize) -> bool {
        if self.use_wide {
            self.wide[i]
        } else {
            (self.bits[i >> 6] & (1u64 << (i & 63))) != 0
        }
    }

    #[inline]
    fn set(&mut self, i: usize) {
        if self.use_wide {
            self.wide[i] = true;
        } else {
            self.bits[i >> 6] |= 1u64 << (i & 63);
        }
    }

    #[inline]
    fn set_range_from(&mut self, from: usize, len: usize) {
        if self.use_wide {
            self.wide[from..len].fill(true);
        } else {
            let mut i = from;
            while i < len {
                let w = i >> 6;
                let bit = i & 63;
                let rem = len - i;
                let mask = if rem >= 64 - bit {
                    !0u64 << bit
                } else {
                    ((1u64 << rem) - 1) << bit
                };
                self.bits[w] |= mask;
                i += (64 - bit).min(rem);
            }
        }
    }

    #[inline]
    fn copy_from(&mut self, other: &Row, len: usize) {
        if self.use_wide {
            self.wide.copy_from_slice(&other.wide[..len]);
        } else {
            self.bits = other.bits;
        }
    }

    #[inline]
    fn first_set(&self, len: usize) -> Option<usize> {
        if self.use_wide {
            self.wide[..len].iter().position(|&b| b)
        } else {
            for (word_idx, &word) in self.bits.iter().enumerate() {
                if word != 0 {
                    let pos = (word_idx << 6) + word.trailing_zeros() as usize;
                    return (pos < len).then_some(pos);
                }
            }
            None
        }
    }
}

/// The matcher's two state rows: positions reached before and after a token.
#[derive(Default)]
struct Rows {
    current: Row,
    next: Row,
}
