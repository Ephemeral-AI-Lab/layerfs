//! The host worker's file writes: each one `file.*` method on a host-machine
//! sqlite Store, or on a PostgreSQL Store whose record holds a login
//! revision (#819 P-B writes), its content or changes streamed in bounded
//! frames.
//!
//! The CLI defers a `file write` or `file apply` input it would read whole
//! (stdin or `--from`) when the Store looks eligible ([`likely`]). At the
//! call boundary the route is chosen before anything is sent: an eligible
//! call streams the deferred input to the worker, any other call reads it
//! whole and runs directly as before. Single-change writes (`edit`, `mkdir`,
//! `rm`, `cp`, `mv`) go as one request frame when it fits, else directly.
//!
//! A PostgreSQL write's request carries the Store's saved password and the
//! record's login revision, as a PostgreSQL read's does
//! ([`crate::admin::host_worker::postgresql`]): every copy of the request the CLI makes is
//! overwritten once sent or dropped, and the worker dials with it and reads
//! no secret itself. A PostgreSQL Store whose record holds no login
//! revision, or whose host machine is stopped, keeps its writes direct.
use crate::admin::route::resolve::Target;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::cell::RefCell;
use std::io::Read;
use std::path::Path;

/// One native worker call runs one Store write method.
pub const OP: &str = "store.write";

const METHODS: [&str; 7] = [
    "file.write",
    "file.edit",
    "file.mkdir",
    "file.rm",
    "file.cp",
    "file.mv",
    "file.apply",
];

/// Non-streaming metadata writes routed through the SQLite host worker;
/// PostgreSQL host worker writes stay on [`METHODS`].
const SQLITE_METADATA_METHODS: [&str; 5] = [
    "branch.fork",
    "branch.remove",
    "branch.merge",
    "branch.publish",
    "project.hide_path",
];

/// The fields a file write request's header may carry; content and changes
/// never travel in it.
const FIELDS: [&str; 12] = [
    "branch",
    "path",
    "from",
    "to",
    "mode",
    "message",
    "expected",
    "oldText",
    "newText",
    "replaceAll",
    "recursive",
    "streamed",
];

/// What a deferred CLI input holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// `file write`'s content.
    Content,
    /// `file apply`'s JSON list of changes.
    Changes,
}

/// A CLI input not yet read: stdin or an opened `--from` file.
pub struct Input {
    /// What it holds.
    pub kind: InputKind,
    /// Where it is read from, once.
    pub source: Box<dyn Read + Send>,
    /// The same open file when the input is a regular file, sharing its
    /// offset: a `file apply` list is checked against the worker's budget
    /// through it before anything is sent, and the offset restored. Any
    /// other input gets one when the route is chosen (its spool file).
    pub file: Option<std::fs::File>,
}

thread_local! {
    static INPUT: RefCell<Option<Input>> = const { RefCell::new(None) };
}

/// Runs `call` with the CLI's deferred `input`, taken by the first write
/// whose route is chosen; an input nothing took is dropped unread.
pub fn with_input<T>(input: Option<Input>, call: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            INPUT.with(|held| held.borrow_mut().take());
        }
    }
    INPUT.with(|held| *held.borrow_mut() = input);
    let _clear = Clear;
    call()
}

/// Whether this thread's call has a deferred input not yet taken.
pub fn deferred() -> bool {
    INPUT.with(|held| held.borrow().is_some())
}

/// Reads a deferred input whole, as the direct route takes it: content as
/// text when UTF-8 else bytes; changes as the Store's list.
fn materialize(input: Input, args: &mut Vec<(String, SdkValue)>) -> Result<(), SdkRefusal> {
    let mut bytes = Vec::new();
    let Input {
        kind,
        mut source,
        file,
    } = input;
    // a spool file is freed once read, before the call runs
    drop(file);
    let read = source.read_to_end(&mut bytes).map_err(input_error);
    drop(source);
    read?;
    match kind {
        InputKind::Content => {
            args.retain(|(name, _)| name != "content" && name != "bytes");
            args.push(match String::from_utf8(bytes) {
                Ok(text) => ("content".to_owned(), SdkValue::Text(text)),
                Err(raw) => ("bytes".to_owned(), SdkValue::Bytes(raw.into_bytes())),
            });
        }
        InputKind::Changes => {
            let text = String::from_utf8(bytes).map_err(|_| not_json("it is not UTF-8"))?;
            let list = match layerfs_home::json::parse(&text) {
                Ok(SdkValue::List(list)) => list,
                Ok(_) => {
                    return Err(refused(
                        "InvalidInput",
                        "`changes` must be a list of changes",
                    ))
                }
                Err(error) => return Err(not_json(&error.0)),
            };
            drop(text);
            let changes = list
                .into_iter()
                .map(store_change)
                .collect::<Result<Vec<_>, _>>()?;
            args.retain(|(name, _)| name != "changes");
            args.push(("changes".to_owned(), SdkValue::List(changes)));
        }
    }
    Ok(())
}

fn input_error(error: std::io::Error) -> SdkRefusal {
    refused("InvalidInput", format!("cannot read the input: {error}"))
}

fn not_json(why: &str) -> SdkRefusal {
    refused("InvalidInput", format!("the input is not JSON: {why}"))
}

/// One public change record as the Store takes it.
pub(crate) fn store_change(change: SdkValue) -> Result<SdkValue, SdkRefusal> {
    match change {
        SdkValue::Map(fields) => crate::data::file::owned_change(fields),
        _ => Err(refused("InvalidInput", "each change is a record")),
    }
}

/// Whether the CLI should defer reading the input of a write to `project`
/// (`<store>/<project>`): its Store is a sqlite Store on the in-process host
/// machine whose worker endpoint fits. A wrong guess is still correct: the
/// call reads the input whole and runs directly.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn likely(home: &Path, project: &str) -> bool {
    let Ok(target) = crate::admin::route::resolve::target(home, project) else {
        return false;
    };
    (host_sqlite(&target) || host_postgresql(home, &target))
        && layerfs_machine::route::HostPaths::new(home).is_ok_and(|paths| paths.fits())
}

/// No host worker on this platform.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn likely(_home: &Path, _project: &str) -> bool {
    false
}

fn host_sqlite(target: &Target) -> bool {
    matches!(
        &target.store_ref,
        crate::admin::record::store::StoreRef::Sqlite { machine, .. }
            if layerfs_machine::in_process() == Some(machine.as_str())
    ) && target.record.unblocked().is_ok()
}

/// Whether `target` is a PostgreSQL Store whose writes go to the host
/// worker: its record holds a login revision (a record connected before
/// login revisions stays direct), it is unblocked, and the host machine is
/// not stopped (§8.1).
fn host_postgresql(home: &Path, target: &Target) -> bool {
    matches!(
        &target.store_ref,
        crate::admin::record::store::StoreRef::Postgres { .. }
    ) && layerfs_machine::in_process().is_some()
        && target.record.login_revision().is_some()
        && target.record.unblocked().is_ok()
        && layerfs_machine::record::machine::MachineRecord::admit_host(
            home,
            layerfs_home::names::HOST_MACHINE,
        )
        .is_ok()
}

/// The route of one CLI write, chosen before anything is sent: the host
/// worker's outcome, or None for the direct route with `args` complete.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn routed(
    home: &Path,
    target: &Target,
    method: &str,
    args: &mut Vec<(String, SdkValue)>,
) -> Option<Outcome> {
    use layerfs_machine::route::HostPaths;

    let mut input = take(method);
    let direct = |args: &mut Vec<(String, SdkValue)>, input: Option<Input>| {
        input.and_then(|input| materialize(input, args).err().map(Err))
    };
    let postgresql = crate::admin::host_worker::read::cli() && host_postgresql(home, target);
    let allowed = METHODS.contains(&method)
        || (!postgresql && SQLITE_METADATA_METHODS.contains(&method));
    if !crate::admin::host_worker::read::cli() || !allowed {
        return direct(args, input);
    }
    if !postgresql && !host_sqlite(target) {
        return direct(args, input);
    }
    let body = match (method, input.as_ref().map(|input| input.kind)) {
        ("file.write", Some(InputKind::Content)) => "content",
        ("file.apply", Some(InputKind::Changes)) => "changes",
        // content already read (a scoped apply): the direct route takes it
        ("file.write" | "file.apply", _) => return direct(args, input),
        (_, None) => "none",
        (_, Some(_)) => return direct(args, input),
    };
    let mut fields: Vec<_> = args
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "content" | "bytes" | "changes"))
        .cloned()
        .collect();
    if body == "content" {
        fields.push(("streamed".to_owned(), SdkValue::Bool(true)));
    }
    let mut header = vec![
        ("method".to_owned(), SdkValue::text(method)),
        ("store".to_owned(), SdkValue::text(&target.store)),
        ("project".to_owned(), SdkValue::text(&target.project)),
        ("body".to_owned(), SdkValue::text(body)),
        ("fields".to_owned(), SdkValue::Map(fields)),
    ];
    if let (true, Some(revision)) = (postgresql, target.record.login_revision()) {
        let saved = match crate::backend::postgresql::login::saved(&target.record) {
            Ok(saved) => saved,
            Err(refusal) => return Some(Err(refusal)),
        };
        header.push(("login_revision".to_owned(), SdkValue::text(revision)));
        header.push(("password".to_owned(), SdkValue::text(saved.password())));
    }
    // a header that goes direct takes its copy of the password with it
    let header = layerfs_home::secret::wipe::Guard::new(SdkValue::Map(header), postgresql);
    let paths = match HostPaths::new(home) {
        Ok(paths) => paths,
        Err(error) => return Some(Err(error)),
    };
    if !paths.request_fits(OP, header.get()) {
        return direct(args, input);
    }
    // An input that is not a regular file (a pipe, FIFO or terminal) is
    // first copied into a private unnamed file: the worker then reads it at
    // disk speed, never at its producer's, and a list is checked before
    // anything is sent. When that copy cannot be made the call runs direct,
    // and so does a write whose worker is not ready, before any copy (#833).
    if input.as_ref().is_some_and(|held| held.file.is_none()) {
        match paths.direct_unless_published(OP) {
            Ok(true) => return direct(args, input),
            Ok(false) => {}
            Err(refusal) => return Some(Err(refusal)),
        }
    }
    if let Some(held) = input.as_mut().filter(|held| held.file.is_none()) {
        let source = std::mem::replace(&mut held.source, Box::new(std::io::empty()));
        let (source, file) = crate::admin::host_worker::stream::spool(home, source);
        held.source = source;
        held.file = file;
        if held.file.is_none() {
            return direct(args, input);
        }
    }
    if body == "changes" {
        // a change past the worker's budget runs direct: a route, not a
        // refusal (a list that cannot be checked runs direct too)
        let file = input.as_ref().and_then(|held| held.file.as_ref());
        let fits = match file.map(std::fs::File::try_clone) {
            Some(Ok(mut file)) => crate::admin::host_worker::stream::fits_worker(&mut file),
            _ => false,
        };
        if !fits {
            return direct(args, input);
        }
    }
    let header = header.take();
    // None from the worker: none was ready, nothing was sent, and the
    // write goes direct with its input unread (#833)
    match input {
        None => paths.call_validated(OP, header, |value| valid_answer_for(method, value)),
        Some(Input { kind, source, file }) => {
            // the source alone reads the input from here: the spool's
            // other descriptor goes now, and the file with the source, once
            // its last byte is read, never after the answer
            drop(file);
            let mut source = Some(source);
            let mut send = |sender: &mut layerfs_machine::route::StreamSender<'_>| {
                crate::admin::host_worker::stream::send(kind, &mut source, sender)
            };
            let routed = paths.call_streamed(OP, header, &mut send, |value| {
                valid_answer_for(method, value)
            });
            match (routed, source) {
                (None, Some(source)) => {
                    let input = Input {
                        kind,
                        source,
                        file: None,
                    };
                    direct(args, Some(input))
                }
                (routed, _) => routed,
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn routed(
    _home: &Path,
    _target: &Target,
    method: &str,
    args: &mut Vec<(String, SdkValue)>,
) -> Option<Outcome> {
    let input = take(method);
    input.and_then(|input| materialize(input, args).err().map(Err))
}

/// The deferred input, for the one method that reads it.
fn take(method: &str) -> Option<Input> {
    matches!(method, "file.write" | "file.apply")
        .then(|| INPUT.with(|held| held.borrow_mut().take()))
        .flatten()
}

/// A write's success as the Store answers it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn valid_answer_for(method: &str, value: &SdkValue) -> bool {
    match method {
        "branch.fork" => {
            value.get_text("kind") == Some("Forked")
                && value.get_text("branch").is_some()
                && value.get_text("commit").is_some()
        }
        "branch.remove" => {
            value.get_text("kind") == Some("Removed") && value.get_text("branch").is_some()
        }
        "branch.merge" => {
            value.get_text("kind") == Some("Merged")
                && value.get_text("branch").is_some()
                && value.get_text("commit").is_some()
        }
        "branch.publish" => matches!(
            value.get_text("kind"),
            Some("Added" | "UpToDate" | "NoChanges")
        ),
        "project.hide_path" => {
            matches!(value.get_text("kind"), Some("Removed" | "UpToDate"))
                && value.get_text("path").is_some()
        }
        _ => {
            matches!(value.get_text("kind"), Some("Committed" | "UpToDate"))
                && value.get_text("branch").is_some()
                && matches!(value.get("head"), Some(SdkValue::Null | SdkValue::Text(_)))
        }
    }
}

fn merge_unit(value: &SdkValue) -> bool {
    match value {
        SdkValue::Text(_) => true,
        SdkValue::Map(fields) => {
            fields.len() == 2
                && value.get_text("name").is_some()
                && matches!(
                    value.get("patterns"),
                    Some(SdkValue::List(patterns))
                        if patterns.len() <= 256
                            && patterns.iter().all(|p| matches!(p, SdkValue::Text(_)))
                )
        }
        _ => false,
    }
}

/// Checks the method, body and fields of one bounded worker request.
/// File contents and apply lists arrive in body frames. Edit pairs fit
/// in the bounded header and carry only their known scalar fields.
///
/// A PostgreSQL Store's write also carries its non-empty `login_revision`
/// and `password` (#819 P-B writes); SQLite Stores may also name a
/// non-streaming metadata write in [`SQLITE_METADATA_METHODS`].
pub fn header(request: &SdkValue) -> Result<(&str, &str, &str, &str, &SdkValue), SdkRefusal> {
    let invalid = || refused("InvalidInput", "invalid native Store write request");
    let login = ["login_revision", "password"]
        .map(|name| request.get_text(name).is_some_and(|text| !text.is_empty()));
    let is_pg = match request {
        SdkValue::Map(envelope) if envelope.len() == 5 => false,
        SdkValue::Map(envelope) if envelope.len() == 7 && login == [true, true] => true,
        _ => return Err(invalid()),
    };
    let text = |name| request.get_text(name).ok_or_else(invalid);
    let (method, store, project, body) = (
        text("method")?,
        text("store")?,
        text("project")?,
        text("body")?,
    );
    let fields = request.get("fields").ok_or_else(invalid)?;
    let SdkValue::Map(listed) = fields else {
        return Err(invalid());
    };
    let expected = match method {
        "file.write" => "content",
        "file.apply" => "changes",
        _ if METHODS.contains(&method) => "none",
        _ if !is_pg && SQLITE_METADATA_METHODS.contains(&method) => "none",
        _ => {
            return Err(refused(
                "Unsupported",
                "the host worker serves only file reads and file writes",
            ))
        }
    };
    let scalar = |value: &SdkValue| {
        matches!(
            value,
            SdkValue::Null | SdkValue::Bool(_) | SdkValue::Int(_) | SdkValue::Text(_)
        )
    };
    let field = |(name, value): &(String, SdkValue)| match method {
        "branch.fork" => matches!(name.as_str(), "name" | "from" | "at")
            && matches!(value, SdkValue::Text(_)),
        "branch.remove" => name == "branch" && matches!(value, SdkValue::Text(_)),
        "branch.merge" => match name.as_str() {
            "branch" | "with" | "name" | "expected" | "message" => {
                matches!(value, SdkValue::Text(_))
            }
            "units" => matches!(
                value,
                SdkValue::List(units) if units.len() <= 256 && units.iter().all(merge_unit)
            ),
            _ => false,
        },
        "branch.publish" => match name.as_str() {
            "branch" | "at" | "expected" => matches!(value, SdkValue::Text(_)),
            "force" => matches!(value, SdkValue::Bool(_)),
            _ => false,
        },
        "project.hide_path" => name == "path" && matches!(value, SdkValue::Text(_)),
        _ => match name.as_str() {
            "parentFloor" => matches!(value, SdkValue::Text(_)),
            "showChanges" if matches!(method, "file.edit" | "file.apply") => {
                matches!(value, SdkValue::Bool(_))
            }
            "createParents" if method == "file.apply" => matches!(value, SdkValue::Bool(_)),
            "edits" if method == "file.edit" => matches!(value, SdkValue::List(edits)
                if !edits.is_empty() && edits.iter().all(edit_pair)),
            name => FIELDS.contains(&name) && scalar(value),
        },
    };
    if body != expected || !listed.iter().all(field) {
        return Err(invalid());
    }
    Ok((method, store, project, body, fields))
}

fn edit_pair(value: &SdkValue) -> bool {
    matches!(value, SdkValue::Map(fields) if fields.len() == 5)
        && value.get_text("op") == Some("edit")
        && ["path", "oldText", "newText"]
            .iter()
            .all(|name| value.get_text(name).is_some())
        && matches!(value.get("replaceAll"), Some(SdkValue::Bool(_)))
}


#[cfg(test)]
mod tests {
    use super::{header, SQLITE_METADATA_METHODS};
    use layerfs_protocol::sdk::SdkValue;

    fn pg_request(method: &str, fields: SdkValue) -> SdkValue {
        SdkValue::map([
            ("method", SdkValue::text(method)),
            ("store", SdkValue::text("bench")),
            ("project", SdkValue::text("app")),
            ("body", SdkValue::text("none")),
            ("fields", fields),
            ("login_revision", SdkValue::text("rev-1")),
            ("password", SdkValue::text("secret")),
        ])
    }

    fn sqlite_request(method: &str, fields: SdkValue) -> SdkValue {
        SdkValue::map([
            ("method", SdkValue::text(method)),
            ("store", SdkValue::text("bench")),
            ("project", SdkValue::text("app")),
            ("body", SdkValue::text("none")),
            ("fields", fields),
        ])
    }

    #[test]
    fn ws1_pg_metadata_writes_accepted_for_pg_and_refused_for_sqlite() {
        let cases: &[(&str, SdkValue)] = &[
            (
                "branch.fork",
                SdkValue::map([
                    ("name", SdkValue::text("feat")),
                    ("from", SdkValue::text("main")),
                ]),
            ),
            (
                "branch.remove",
                SdkValue::map([("branch", SdkValue::text("feat"))]),
            ),
            (
                "branch.merge",
                SdkValue::map([
                    ("branch", SdkValue::text("main")),
                    ("with", SdkValue::text("feat")),
                    (
                        "units",
                        SdkValue::List(vec![
                            SdkValue::text("*.rs"),
                            SdkValue::map([
                                ("name", SdkValue::text("docs")),
                                ("patterns", SdkValue::List(vec![SdkValue::text("docs/**")])),
                            ]),
                        ]),
                    ),
                ]),
            ),
            (
                "branch.publish",
                SdkValue::map([
                    ("branch", SdkValue::text("main")),
                    ("force", SdkValue::Bool(false)),
                ]),
            ),
            (
                "project.hide_path",
                SdkValue::map([("path", SdkValue::text("/secret"))]),
            ),
        ];
        assert_eq!(cases.len(), SQLITE_METADATA_METHODS.len());
        for (method, fields) in cases {
            let sq = sqlite_request(method, fields.clone());
            assert!(header(&sq).is_ok(), "SQLite should accept {method}");

            let pg = pg_request(method, fields.clone());
            let err = header(&pg).expect_err(&format!("PG must stay on METHODS for {method}"));
            assert_eq!(err.code, "Unsupported", "{method}: {err:?}");
        }

        // Unknown field on a SQLite metadata write is rejected as InvalidInput
        let bad = sqlite_request(
            "branch.fork",
            SdkValue::map([
                ("name", SdkValue::text("feat")),
                ("unknown", SdkValue::text("x")),
            ]),
        );
        assert_eq!(header(&bad).unwrap_err().code, "InvalidInput");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn ws1_metadata_write_answer_shapes() {
        use super::valid_answer_for;
        assert!(valid_answer_for(
            "branch.fork",
            &SdkValue::map([
                ("kind", SdkValue::text("Forked")),
                ("branch", SdkValue::text("feat")),
                ("commit", SdkValue::text("c1")),
            ])
        ));
        assert!(valid_answer_for(
            "branch.remove",
            &SdkValue::map([
                ("kind", SdkValue::text("Removed")),
                ("branch", SdkValue::text("feat")),
            ])
        ));
        assert!(valid_answer_for(
            "branch.merge",
            &SdkValue::map([
                ("kind", SdkValue::text("Merged")),
                ("branch", SdkValue::text("main")),
                ("commit", SdkValue::text("c2")),
            ])
        ));
        assert!(valid_answer_for(
            "branch.publish",
            &SdkValue::map([("kind", SdkValue::text("Added"))])
        ));
        assert!(valid_answer_for(
            "project.hide_path",
            &SdkValue::map([
                ("kind", SdkValue::text("Removed")),
                ("path", SdkValue::text("/secret")),
            ])
        ));
        assert!(!valid_answer_for(
            "branch.fork",
            &SdkValue::map([("kind", SdkValue::text("Committed"))])
        ));
    }
}
