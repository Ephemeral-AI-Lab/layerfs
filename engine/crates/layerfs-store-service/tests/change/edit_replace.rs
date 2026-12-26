//! `file.edit` against `str::replace` (#412): texts of at most one read
//! window, which an edit searches and writes in one piece, and longer ones,
//! which it goes through window by window. Old and new texts are pieces that
//! touch, overlap, end the file or cross a line, so that the file grows,
//! shrinks and keeps its length. Each result is checked by writing the
//! expected bytes, which must change nothing (`UpToDate`).
use crate::support::Fixture;
use layerfs_overlay::READ_WINDOW;
use layerfs_protocol::sdk::SdkValue;
use std::fs;

const PIECES: [&str; 10] = ["a", "aa", "b", "ab", "ba", "\n", "\r\n", "é", "漢", " "];

/// A fixed sequence of choices.
struct Choices(u64);
impl Choices {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }
    fn text(&mut self, pieces: usize) -> String {
        (0..pieces)
            .map(|_| PIECES[self.below(PIECES.len())])
            .collect()
    }
}

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// Edits `path`, which holds `text`, and `text` as the edit must.
fn edit(fixture: &Fixture, path: &str, text: &mut String, [old, new]: [&str; 2], all: bool) {
    let answer = fixture.try_call(
        "file.edit",
        vec![
            ("branch", t("feat")),
            ("path", t(path)),
            ("oldText", t(old)),
            ("newText", t(new)),
            ("replaceAll", SdkValue::Bool(all)),
            ("showChanges", SdkValue::Bool(true)),
        ],
    );
    let answer = answer
        .map(|reply| reply.get_int("replaced"))
        .map_err(|refusal| (refusal.code, refusal.detail.get_int("matches")));
    let count = text.matches(old).count() as i64;
    let expected = match count {
        0 => Err(("NoMatch".to_owned(), Some(0))),
        2.. if !all => Err(("AmbiguousMatch".to_owned(), Some(count))),
        _ => Ok(Some(count)),
    };
    let case = format!("{path} of {} bytes: {old:?} to {new:?}", text.len());
    assert_eq!(answer, expected, "{case}");
    if expected.is_ok() {
        *text = text.replace(old, new);
    }
    let reply = fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(path)),
            ("content", t(text)),
        ],
    );
    assert_eq!(reply.get_text("kind"), Some("UpToDate"), "{case}");
}

#[test]
fn edits_of_one_window_replace_as_a_string_does() {
    let mut choices = Choices(0x9e37_79b9_7f4a_7c15);
    let mut texts: Vec<String> = (0..8).map(|n| choices.text(6 * n)).collect();
    let fixture = Fixture::new("edit-replace", |source| {
        for (n, text) in texts.iter().enumerate() {
            fs::write(source.join(format!("f{n}")), text).unwrap();
        }
        texts.len()
    });
    fixture.fork("feat");
    for round in 0..80 {
        let file = choices.below(texts.len());
        let pieces = 1 + choices.below(3);
        let old = choices.text(pieces);
        let pieces = choices.below(5);
        let new = choices.text(pieces);
        if old != new {
            let path = format!("/f{file}");
            let all = round % 3 > 0;
            edit(&fixture, &path, &mut texts[file], [&old, &new], all);
        }
    }
    // What an edit writes need not be text; the next one refuses the file.
    let mut text = String::from("one\ntwo\n");
    let file = |more: Vec<(&'static str, SdkValue)>| {
        let mut fields = vec![("branch", t("feat")), ("path", t("/n"))];
        fields.extend(more);
        fields
    };
    fixture.call("file.write", file(vec![("content", t(&text))]));
    edit(&fixture, "/n", &mut text, ["two", "\0"], false);
    let next = file(vec![("oldText", t("one")), ("newText", t("1"))]);
    let refusal = fixture.try_call("file.edit", next).unwrap_err();
    assert_eq!(refusal.code, "Binary");
    fixture.cleanup();
}

#[test]
fn edits_about_the_length_of_a_window_replace_as_a_string_does() {
    let mut texts = [READ_WINDOW - 1, READ_WINDOW, READ_WINDOW + 1].map(|length| {
        let mut text = String::from("<at>");
        for n in 0.. {
            let line = format!("{n} – {}\n", if n == 2000 { "<at>" } else { "漢" });
            if text.len() + line.len() + 4 > length {
                break;
            }
            text.push_str(&line);
        }
        let rest = length - 4 - text.len();
        text + &"-".repeat(rest) + "<at>"
    });
    let fixture = Fixture::new("edit-replace-window", |source| {
        for (n, text) in texts.iter().enumerate() {
            fs::write(source.join(format!("f{n}")), text).unwrap();
        }
        texts.len()
    });
    fixture.fork("feat");
    for (n, text) in texts.iter_mut().enumerate() {
        let path = format!("/f{n}");
        edit(&fixture, &path, text, ["<at>", "-"], false);
        for change in [
            ["<at>", "<TA>"],
            ["<TA>", "<somewhere>"],
            ["<somewhere>", "<a>"],
            ["<a>", "<at>\n"],
            ["<at>\n", ""],
        ] {
            edit(&fixture, &path, text, change, true);
        }
        edit(&fixture, &path, text, ["\n2000 – ", "漢\n"], false);
    }
    fixture.cleanup();
}

fn write(fixture: &Fixture, path: &str, text: &str) {
    let file = vec![
        ("branch", t("feat")),
        ("path", t(path)),
        ("content", t(text)),
    ];
    fixture.call("file.write", file);
}

/// Short and long old texts in texts that repeat, of one window and longer:
/// they touch, and they nearly occur where they do not, there so often that
/// the search goes over to one that compares no byte twice, before the first
/// match or between two. A new text of the same length shows the last place.
#[test]
fn old_texts_of_every_length_replace_as_a_string_does() {
    let text = |unit: &str, n: usize| unit.repeat(3_000 * n) + "." + &unit.repeat(700 * n);
    let fixture = Fixture::new("edit-replace-length", |source| {
        fs::write(source.join("f"), "").unwrap();
        1
    });
    fixture.fork("feat");
    for unit in ["a", "ab", "a漢", "\r\n", " a\n"] {
        for (length, times) in [(6, 1), (60, 1), (250, 1), (700, 1), (4_000, 1), (4_000, 50)] {
            let old = unit.repeat(length / unit.len());
            for old in [old.clone() + ".", old.clone() + "x", old] {
                for new in ["漢".to_owned(), "b".repeat(old.len())] {
                    let mut text = text(unit, times);
                    write(&fixture, "/f", &text);
                    edit(&fixture, "/f", &mut text, [&old, &new], true);
                }
            }
        }
    }
    fixture.cleanup();
}

/// An old text that nearly occurs at every byte of a long file: compared
/// whole at each of them, it takes longer than a test may.
#[test]
fn a_long_old_text_of_one_letter_is_sought_in_one_pass() {
    let mut text = "a".repeat(8 << 20);
    let fixture = Fixture::new("edit-replace-letter", |source| {
        fs::write(source.join("f"), &text).unwrap();
        1
    });
    fixture.fork("feat");
    let old = "a".repeat(2 << 20) + "b";
    edit(&fixture, "/f", &mut text, [&old, "c"], false);
    let mut text = text + "b" + &"a".repeat(1 << 20);
    write(&fixture, "/f", &text);
    edit(&fixture, "/f", &mut text, [&old, "c"], false);
    assert_eq!(text.len(), (7 << 20) + 1);
    fixture.cleanup();
}
