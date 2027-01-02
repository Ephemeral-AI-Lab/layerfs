//! `NEXT_FIELDS` holds every field the control crates give with `with_next`:
//! one that is missing is left out of a refusal from a machine's worker.
use layerfs_home::reply::outcome::NEXT_FIELDS;
use std::path::Path;

fn sources(folder: &Path, text: &mut String) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, text);
        } else if path.extension().is_some_and(|kind| kind == "rs") {
            text.push_str(&std::fs::read_to_string(&path).unwrap());
        }
    }
}

/// The second argument of the call whose arguments `text` begins with.
fn second(text: &str) -> &str {
    let (mut depth, mut quoted, mut start) = (0, false, None);
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' if quoted => drop(chars.next()),
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => match start {
                None => start = Some(at + 1),
                Some(start) => return text[start..at].trim(),
            },
            _ => {}
        }
    }
    panic!("no second argument");
}

#[test]
fn every_field_for_the_next_call_is_listed() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut text = String::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let source = entry.unwrap().path().join("src");
        if source.is_dir() {
            sources(&source, &mut text);
        }
    }
    let calls: Vec<&str> = (text.split("with_next(").skip(1)).map(second).collect();
    assert!(calls.len() > 30, "{calls:?}");
    for name in calls {
        let given: &[&str] = match name {
            // its own definition
            "name: &str" => &[],
            "ATTEMPTED" => &["attempted"],
            "STEP" | "check::STEP" => &["step"],
            "op::FIELD" => &["op"],
            // `next_fields`, and the holders of a machine
            "next" => &["commit", "matches"],
            "field" => &["stores", "sandboxes", "machines"],
            literal => &[literal
                .strip_prefix('"')
                .and_then(|name| name.strip_suffix('"'))
                .unwrap_or_else(|| panic!("say here what `{literal}` gives"))],
        };
        for field in given {
            assert!(NEXT_FIELDS.contains(field), "{field} is not listed");
        }
    }
}
