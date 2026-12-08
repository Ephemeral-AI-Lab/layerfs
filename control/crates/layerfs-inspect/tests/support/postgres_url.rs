//! `LAYERFS_TEST_POSTGRES_URL` as a URL, whichever form it is given in: a
//! `postgres://` URL is kept as it is; libpq keywords (`host=… port=5432
//! user=postgres dbname=… sslmode=disable`, the form the lab's test runner
//! gives, appending a `dbname` of its own) become the same URL. The
//! fixtures that take the URL apart (a login given apart from its address,
//! a relay in place of the server) read it in that one form.

/// `connection` as a `postgresql://` URL: its user and password, host and
/// port, database, and every other keyword as a query parameter. A keyword
/// given twice takes its last value, as libpq does.
pub fn as_url(connection: &str) -> String {
    if connection.contains("://") {
        return connection.to_owned();
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    for (key, value) in keywords(connection) {
        fields.retain(|(seen, _)| *seen != key);
        fields.push((key, value));
    }
    let login = match (take(&mut fields, "user"), take(&mut fields, "password")) {
        (Some(user), Some(password)) => format!("{}:{}@", encode(&user), encode(&password)),
        (Some(user), None) => format!("{}@", encode(&user)),
        (None, Some(password)) => {
            // no user to put it beside: it goes with the other keywords
            fields.push(("password".to_owned(), password));
            String::new()
        }
        (None, None) => String::new(),
    };
    let host = match take(&mut fields, "host") {
        Some(host) if host.contains(':') => format!("[{host}]"),
        Some(host) => host,
        None => "localhost".to_owned(),
    };
    let port = take(&mut fields, "port").map_or(String::new(), |port| format!(":{port}"));
    let database = take(&mut fields, "dbname");
    let database = database.map_or(String::new(), |name| format!("/{}", encode(&name)));
    let query: Vec<String> = (fields.iter())
        .map(|(key, value)| format!("{key}={}", encode(value)))
        .collect();
    let query = match query.is_empty() {
        true => String::new(),
        false => format!("?{}", query.join("&")),
    };
    format!("postgresql://{login}{host}{port}{database}{query}")
}

/// The value of keyword `name`, taken out of `fields`.
fn take(fields: &mut Vec<(String, String)>, name: &str) -> Option<String> {
    let at = fields.iter().position(|(key, _)| key == name)?;
    Some(fields.remove(at).1)
}

/// The `keyword=value` pairs of a libpq connection string: spaces may stand
/// around `=`, and a value is a word or a single-quoted text in which `\`
/// escapes the next character.
fn keywords(connection: &str) -> Vec<(String, String)> {
    let mut chars = connection.chars().peekable();
    let mut pairs = Vec::new();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return pairs;
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && !c.is_whitespace()) {
            key.push(c);
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        assert_eq!(
            chars.next(),
            Some('='),
            "LAYERFS_TEST_POSTGRES_URL: `{key}` has no `=` in {connection:?}"
        );
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut value = String::new();
        if chars.next_if_eq(&'\'').is_some() {
            loop {
                match chars.next() {
                    Some('\\') => value.extend(chars.next()),
                    Some('\'') => break,
                    Some(c) => value.push(c),
                    None => {
                        panic!("LAYERFS_TEST_POSTGRES_URL: an unclosed quote in {connection:?}")
                    }
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                match c {
                    '\\' => value.extend(chars.next()),
                    c => value.push(c),
                }
            }
        }
        pairs.push((key, value));
    }
}

/// `text` percent-encoded but for the characters a URL never reserves.
fn encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        match byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            true => encoded.push(byte as char),
            false => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[test]
fn libpq_keywords_become_the_same_url() {
    assert_eq!(
        as_url("host=10.0.0.5 port=5432 user=pg dbname=postgres sslmode=disable dbname=x"),
        "postgresql://pg@10.0.0.5:5432/x?sslmode=disable"
    );
    assert_eq!(
        as_url("host = ::1 user='a b' password='it\\'s' application_name=t"),
        "postgresql://a%20b:it%27s@[::1]?application_name=t"
    );
    let url = "postgresql://u:p@db:5433/d?sslmode=disable";
    assert_eq!(as_url(url), url);
}
