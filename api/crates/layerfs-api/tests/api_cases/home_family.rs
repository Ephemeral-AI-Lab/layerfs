//! `home.init` and `home.get`: a home is set up on purpose, and read without
//! being changed. `home.get` answers for a home that does not exist, creates
//! nothing and writes no log line; `home.init` says whether it created the
//! home and leaves a current one alone; a folder that is not a LayerFS 2.0
//! home is refused with the fix that moves it aside, and never written.
//! Both answer in the call surface's forms (2.0): `home.get` its `state`
//! with `reason` and `fix` and the build's `version`; `home.init` its
//! `outcome` and the build's `version`.
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The home in a fresh root under the temporary directory, neither yet
/// created: the root holds no `layerfs.json`, so its home is `<root>/home`.
fn place() -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "layerfs-home-calls-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
        .join("home")
}

/// The root a call names to reach `home`.
fn root(home: &Path) -> &Path {
    home.parent().unwrap()
}

fn call(home: &Path, name: &str) -> SdkValue {
    layerfs_api::call(Some(root(home)), name, SdkValue::Null, &mut |_| {})
        .unwrap_or_else(|r| panic!("{name}: {}: {}", r.code, r.message))
}

/// `name` in its long form.
fn long(home: &Path, name: &str) -> SdkValue {
    let detail = SdkValue::map([("detail", SdkValue::Bool(true))]);
    layerfs_api::call(Some(root(home)), name, detail, &mut |_| {})
        .unwrap_or_else(|r| panic!("{name}: {}: {}", r.code, r.message))
}

/// `home.get` in its long form.
fn get(home: &Path) -> SdkValue {
    let detail = SdkValue::map([("detail", SdkValue::Bool(true))]);
    layerfs_api::call(Some(root(home)), "home.get", detail, &mut |_| {})
        .unwrap_or_else(|r| panic!("home.get: {}: {}", r.code, r.message))
}

fn keys(value: &SdkValue) -> Vec<&str> {
    match value {
        SdkValue::Map(fields) => fields.iter().map(|(name, _)| name.as_str()).collect(),
        other => panic!("not a map: {other:?}"),
    }
}

fn log_lines(home: &Path) -> usize {
    std::fs::read_to_string(home.join("trace").join("calls.jsonl"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[test]
fn get_answers_for_a_missing_home_and_creates_nothing() {
    let home = place();
    let got = get(&home);
    assert_eq!(got.get_text("home"), Some(home.to_str().unwrap()));
    assert_eq!(got.get_text("state"), Some("broken"));
    assert_eq!(got.get_text("reason"), Some("missing"));
    assert_eq!(got.get_text("fix"), Some("layerfs home init"));
    assert!(got.get_text("message").unwrap().contains("no LayerFS home"));
    assert_eq!(got.get("layout"), Some(&SdkValue::Null));
    assert_eq!(got.get("mode"), Some(&SdkValue::Null));
    assert_eq!(got.get("generation"), None);
    // the short form says the same in fewer keys
    let short = call(&home, "home.get");
    assert_eq!(keys(&short), ["home", "state", "version", "reason", "fix"]);
    assert_eq!(short.get_text("version"), Some(env!("CARGO_PKG_VERSION")));
    assert!(!root(&home).exists(), "home.get created {}", home.display());
}

#[test]
fn init_creates_a_home_then_leaves_it_and_get_reads_it_without_a_log_line() {
    let home = place();
    let first = long(&home, "home.init");
    assert_eq!(
        keys(&first),
        [
            "home",
            "unchanged",
            "outcome",
            "layout",
            "version",
            "id",
            "id_source",
            "warnings"
        ]
    );
    // only an adopted home names them
    for key in ["id", "id_source", "warnings"] {
        assert_eq!(first.get(key), Some(&SdkValue::Null), "{key}");
    }
    assert_eq!(first.get_text("outcome"), Some("created"));
    assert_eq!(first.get("unchanged"), Some(&SdkValue::Bool(false)));
    assert_eq!(
        first.get("layout"),
        Some(&SdkValue::Int(layerfs_home::disk::LAYOUT_VERSION))
    );
    assert_eq!(first.get_text("version"), Some(env!("CARGO_PKG_VERSION")));
    assert!(home.join("layerfs.json").is_file());
    let mode = std::fs::metadata(&home).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    // the short form names the home, and says only what is news
    let again = call(&home, "home.init");
    assert_eq!(keys(&again), ["home", "unchanged"]);
    assert_eq!(again.get("unchanged"), Some(&SdkValue::Bool(true)));
    assert_eq!(
        long(&home, "home.init").get_text("outcome"),
        Some("unchanged")
    );
    let before = log_lines(&home);
    let got = get(&home);
    assert_eq!(log_lines(&home), before, "home.get wrote a log line");
    assert_eq!(got.get_text("state"), Some("ready"));
    assert_eq!(got.get("reason"), Some(&SdkValue::Null));
    assert_eq!(got.get("fix"), Some(&SdkValue::Null));
    assert_eq!(got.get("message"), Some(&SdkValue::Null));
    assert_eq!(
        got.get("layout"),
        Some(&SdkValue::Int(layerfs_home::disk::LAYOUT_VERSION))
    );
    assert_eq!(got.get_text("mode"), Some("0700"));
    let _ = std::fs::remove_dir_all(root(&home));
}

#[test]
fn the_mode_is_answered_as_it_is() {
    let home = place();
    call(&home, "home.init");
    let set =
        |mode| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(mode)).unwrap();
    // whether it is owner-only is the home doctor's to say; `home.get`
    // answers the bits and stays ready
    for (mode, text) in [(0o701, "0701"), (0o755, "0755")] {
        set(mode);
        let got = get(&home);
        assert_eq!(got.get_text("mode"), Some(text));
        assert_eq!(got.get_text("state"), Some("ready"));
    }
    set(0o700);
    let _ = std::fs::remove_dir_all(root(&home));
}

#[test]
fn a_foreign_home_is_outdated_and_init_refuses_it_with_the_move_fix() {
    // a `layerfs.json` of another layout, older or newer; one that cannot be
    // parsed (not JSON, no layout number: MIG, RC-8); and a stray file with
    // none
    let cases = [
        (
            "layerfs.json",
            r#"{"layout":2,"id":"0123456789abcdef0123456789abcdef"}"#,
        ),
        (
            "layerfs.json",
            r#"{"layout":9,"id":"0123456789abcdef0123456789abcdef"}"#,
        ),
        ("layerfs.json", "{not json"),
        ("layerfs.json", "{}"),
        ("notes.txt", "kept"),
    ];
    for (name, text) in cases {
        let home = place();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&home)
            .unwrap();
        std::fs::write(home.join(name), text).unwrap();
        let shown = home.display().to_string();
        let fix = format!("mv {shown} {shown}.old && layerfs home init");
        let got = get(&home);
        assert_eq!(got.get_text("state"), Some("broken"), "{name}");
        assert_eq!(got.get_text("reason"), Some("outdated"), "{name}");
        assert_eq!(got.get_text("fix"), Some(fix.as_str()), "{name}");
        let message = layerfs_home::disk::layout::foreign(&home).message;
        assert_eq!(got.get_text("message"), Some(message.as_str()), "{text}");
        let refused =
            layerfs_api::call(Some(root(&home)), "home.init", SdkValue::Null, &mut |_| {})
                .unwrap_err();
        assert_eq!(refused.code, "Unsupported", "{}", refused.message);
        assert_eq!(refused.detail.get_text("fix"), Some(fix.as_str()));
        // any other call is refused the same way, and nothing is written, not
        // even the call log
        for call in ["machine.list", "store.list", "home.log"] {
            let other = layerfs_api::call(Some(root(&home)), call, SdkValue::Null, &mut |_| {})
                .unwrap_err();
            assert_eq!(
                other.code, "Unsupported",
                "{call} {text}: {}",
                other.message
            );
            assert_eq!(other.detail.get_text("fix"), Some(fix.as_str()), "{call}");
        }
        assert_eq!(std::fs::read_to_string(home.join(name)).unwrap(), text);
        let mut names: Vec<String> = (std::fs::read_dir(&home).unwrap())
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [name]);
        let _ = std::fs::remove_dir_all(root(&home));
    }
}

/// `home.get` of `home` while `stage` makes the system refuse to read its
/// `layerfs.json` (restored by `unstage`): `broken` `failed` with the OS
/// error `expected` as its message and no fix, then `ready` again.
fn refused_read(
    home: &Path,
    stage: impl FnOnce(&Path),
    unstage: impl FnOnce(&Path),
    expected: &str,
) {
    let file = home.join("layerfs.json");
    stage(&file);
    let got = get(home);
    unstage(&file);
    assert_eq!(got.get_text("state"), Some("broken"));
    assert_eq!(got.get_text("reason"), Some("failed"));
    assert_eq!(got.get("fix"), Some(&SdkValue::Null));
    let message = got.get_text("message").expect("message");
    assert_eq!(message, format!("{}: {expected}", file.display()));
    // the home is as it was, and reads as ready again
    assert_eq!(get(home).get_text("state"), Some("ready"));
}

/// A real 2.0 home whose `layerfs.json` the system refuses to read (EISDIR
/// for every user, EACCES when not root) is `failed` with the OS error, and
/// is never advised to be moved aside (RC-8, RV5).
#[test]
fn a_home_the_system_refuses_to_read_is_failed_with_no_move_aside() {
    let home = place();
    call(&home, "home.init");
    // a `layerfs.json` that is a folder: opened, then its read refused with
    // EISDIR, for root too (`records::read_record`'s `unreadable` path)
    let aside = home.join("layerfs.json.aside");
    refused_read(
        &home,
        |file| {
            std::fs::rename(file, &aside).unwrap();
            std::fs::create_dir(file).unwrap();
        },
        |file| {
            std::fs::remove_dir(file).unwrap();
            std::fs::rename(&aside, file).unwrap();
        },
        "Is a directory (os error 21)",
    );
    // a `layerfs.json` with no read permission: EACCES, which root bypasses
    if nix::unistd::geteuid().is_root() {
        eprintln!("uid 0 reads a mode 000 file: the EACCES case is not staged, EISDIR above stands for it");
    } else {
        let mode = |mode| {
            move |file: &Path| {
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap()
            }
        };
        refused_read(
            &home,
            mode(0o000),
            mode(0o600),
            "Permission denied (os error 13)",
        );
    }
    let _ = std::fs::remove_dir_all(root(&home));
}

#[test]
fn home_get_answers_no_generation_and_record_writes_make_no_counter_file() {
    let home = place();
    call(&home, "home.init");
    // reads change nothing and answer no generation
    let got = get(&home);
    assert_eq!(got.get("generation"), None);
    assert_eq!(call(&home, "home.get").get("generation"), None);
    call(&home, "store.list");
    call(&home, "home.log");
    assert!(!home.join("generation").exists());
    let named = SdkValue::map([("name", SdkValue::text("shop"))]);
    layerfs_api::call(
        Some(root(&home)),
        "store.create",
        named.clone(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(get(&home).get("generation"), None);
    assert!(!home.join("generation").exists());
    let removed = SdkValue::map([("store", SdkValue::text("shop"))]);
    layerfs_api::call(Some(root(&home)), "store.remove", removed, &mut |_| {}).unwrap();
    assert_eq!(get(&home).get("generation"), None);
    assert!(!home.join("generation").exists());
    let _ = std::fs::remove_dir_all(root(&home));
}

/// The `name` list of `home.get --with tree`, long form.
fn tree_list(home: &Path, name: &str) -> Vec<SdkValue> {
    let asked = SdkValue::map([
        ("detail", SdkValue::Bool(true)),
        ("with", SdkValue::List(vec![SdkValue::text("tree")])),
    ]);
    let answer = layerfs_api::call(Some(root(home)), "home.get", asked, &mut |_| {})
        .unwrap_or_else(|r| panic!("home.get: {}: {}", r.code, r.message));
    match answer.get("tree").and_then(|tree| tree.get(name)) {
        Some(SdkValue::List(items)) => items.clone(),
        other => panic!("no {name}: {other:?}"),
    }
}

/// The node of `list` keyed `key` = `name`.
fn node<'a>(list: &'a [SdkValue], key: &str, name: &str) -> &'a SdkValue {
    (list.iter())
        .find(|item| item.get_text(key) == Some(name))
        .unwrap_or_else(|| panic!("no {key} {name} in {list:?}"))
}

/// The names of the machine nodes of `machines`, sorted.
fn machine_names(machines: &[SdkValue]) -> Vec<String> {
    let mut names: Vec<String> = (machines.iter())
        .filter_map(|m| m.get_text("machine").map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// The home's tree lists the built-in machines (the host machine and
/// `docker`, which exist from a home's first call, #535 R6) with or without
/// their records, and a machine a Store names; its Stores are its own list
/// beside the machines, each naming its machine (#900).
#[test]
fn the_tree_lists_the_built_in_machines_and_one_a_store_names() {
    let host = layerfs_home::names::HOST_MACHINE;
    let home = place();
    call(&home, "home.init");
    let named = SdkValue::map([("name", SdkValue::text("shop"))]);
    layerfs_api::call(Some(root(&home)), "store.create", named, &mut |_| {}).unwrap();
    // the built-in machines are listed with or without a record
    let _ = std::fs::remove_dir_all(home.join("machine"));
    let machines = tree_list(&home, "machines");
    let mut built_in = vec![host.to_owned(), "docker".to_owned()];
    built_in.sort();
    assert_eq!(machine_names(&machines), built_in, "{machines:?}");
    let native = node(&machines, "machine", host);
    assert_eq!(native.get_text("platform"), Some("host"), "{native:?}");
    assert_eq!(native.get_text("state"), Some("ready"), "{native:?}");
    let stores = tree_list(&home, "stores");
    assert_eq!(stores.len(), 1, "{stores:?}");
    let shop = node(&stores, "store", "shop");
    assert_eq!(shop.get_text("machine"), Some(host), "{shop:?}");
    assert_eq!(shop.get_text("state"), Some("ready"), "{shop:?}");
    // a Store whose record names a machine that has none is still listed,
    // and so is that machine, saying it is missing
    let record = home.join("store").join("shop").join("record.json");
    let text = std::fs::read_to_string(&record).unwrap();
    let placement = format!(r#""machine":"{host}""#);
    assert!(text.contains(&placement), "{text}");
    let moved = text.replace(&placement, r#""machine":"gone""#);
    std::fs::write(&record, moved).unwrap();
    let machines = tree_list(&home, "machines");
    let mut listed = built_in.clone();
    listed.push("gone".to_owned());
    listed.sort();
    assert_eq!(machine_names(&machines), listed, "{machines:?}");
    let gone = node(&machines, "machine", "gone");
    assert_eq!(gone.get("platform"), Some(&SdkValue::Null), "{gone:?}");
    assert_eq!(gone.get_text("state"), Some("broken"), "{gone:?}");
    assert_eq!(gone.get_text("reason"), Some("missing"), "{gone:?}");
    let stores = tree_list(&home, "stores");
    let shop = node(&stores, "store", "shop");
    assert_eq!(shop.get_text("machine"), Some("gone"), "{shop:?}");
    assert_eq!(shop.get_text("state"), Some("blocked"), "{shop:?}");
    let by = shop.get("blocked_by").expect("blocked_by");
    assert_eq!(by.get_text("machine"), Some("gone"), "{shop:?}");
    assert_eq!(by.get_text("reason"), Some("missing"), "{shop:?}");
    let _ = std::fs::remove_dir_all(root(&home));
}

/// A home's data with no `layerfs.json`: a Store with a project, a machine
/// record whose `vm_name` names the home and a Sandbox record whose daemon
/// names it too.
fn data_home() -> PathBuf {
    let home = place();
    for folder in [
        "store/shop/project/demo",
        "machine/docker",
        "sandbox/live",
        "trace",
        "log",
    ] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    std::fs::write(
        home.join("store/shop/record.json"),
        r#"{"name":"shop","kind":"sqlite","machine":"native"}"#,
    )
    .unwrap();
    std::fs::write(
        home.join("machine/docker/record.json"),
        r#"{"name":"docker","vm_name":"layerfs-0123456789abcdef-docker"}"#,
    )
    .unwrap();
    std::fs::write(
        home.join("sandbox/live/record.json"),
        r#"{"name":"live","daemon":{"name":"layerfs-0123456789abcdef-live"}}"#,
    )
    .unwrap();
    std::fs::write(home.join("trace/calls.jsonl"), "").unwrap();
    std::fs::write(home.join("log/leases.jsonl"), "").unwrap();
    home
}

/// The long form's arguments: `detail` with `args`.
fn asked(args: &[(&str, SdkValue)]) -> SdkValue {
    let mut fields: Vec<(String, SdkValue)> = args
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    fields.push(("detail".to_owned(), SdkValue::Bool(true)));
    SdkValue::Map(fields)
}

#[test]
fn home_get_and_init_refuse_a_home_that_lost_its_marker() {
    let home = data_home();
    let got = get(&home);
    assert_eq!(got.get_text("state"), Some("broken"));
    assert_eq!(got.get_text("reason"), Some("missing"));
    assert_eq!(got.get_text("fix"), Some("layerfs home init --adopt"));
    assert!(
        got.get_text("message")
            .is_some_and(|message| message.contains("no layerfs.json")),
        "{got:?}"
    );
    assert!(!got.get_text("fix").unwrap_or_default().contains("mv "));
    // without --adopt the call is refused with the adopt fix, and writes
    // nothing (not even the home lock)
    let refused =
        layerfs_api::call(Some(root(&home)), "home.init", SdkValue::Null, &mut |_| {}).unwrap_err();
    assert_eq!(refused.code, "Unsupported");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs home init --adopt")
    );
    assert!(!home.join("layerfs.json").exists());
    assert!(!home.join("layerfs.lock").exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn home_init_adopt_writes_the_marker_and_answers_its_id() {
    let home = data_home();
    let before = std::fs::read(home.join("store/shop/record.json")).unwrap();
    let answer = layerfs_api::call(
        Some(root(&home)),
        "home.init",
        asked(&[("adopt", SdkValue::Bool(true))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        keys(&answer),
        [
            "home",
            "unchanged",
            "outcome",
            "layout",
            "version",
            "id",
            "id_source",
            "warnings"
        ]
    );
    assert_eq!(answer.get_text("outcome"), Some("adopted"));
    assert_eq!(answer.get("unchanged"), Some(&SdkValue::Bool(false)));
    let id = answer.get_text("id").expect("an id");
    assert_eq!(id.len(), 32);
    assert!(id.starts_with("0123456789abcdef"), "{id}");
    // these records keep no whole `home_id`: their prefix and a random tail
    assert_eq!(answer.get_text("id_source"), Some("prefix"));
    assert!(
        matches!(answer.get("warnings"), Some(SdkValue::List(items)) if !items.is_empty()),
        "{answer:?}"
    );
    // the data is untouched and nothing was moved
    assert_eq!(
        std::fs::read(home.join("store/shop/record.json")).unwrap(),
        before
    );
    assert!(!std::path::Path::new(&format!("{}.old", home.display())).exists());
    assert_eq!(get(&home).get_text("state"), Some("ready"));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn home_init_adopt_short_form_names_the_id_and_a_current_home_is_unchanged() {
    let home = data_home();
    let short = layerfs_api::call(
        Some(root(&home)),
        "home.init",
        SdkValue::map([("adopt", SdkValue::Bool(true))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(keys(&short), ["home", "id", "id_source", "warnings"]);
    assert_eq!(short.get("unchanged"), None);
    // the home is current now: adopt writes nothing and answers unchanged
    let marker = std::fs::read(home.join("layerfs.json")).unwrap();
    let again = layerfs_api::call(
        Some(root(&home)),
        "home.init",
        asked(&[("adopt", SdkValue::Bool(true))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(again.get_text("outcome"), Some("unchanged"));
    assert_eq!(
        keys(&again),
        [
            "home",
            "unchanged",
            "outcome",
            "layout",
            "version",
            "id",
            "id_source",
            "warnings"
        ]
    );
    for key in ["id", "id_source", "warnings"] {
        assert_eq!(again.get(key), Some(&SdkValue::Null), "{key}");
    }
    assert_eq!(std::fs::read(home.join("layerfs.json")).unwrap(), marker);
    let _ = std::fs::remove_dir_all(&home);
}

/// A home an earlier build counted in keeps its legacy `generation` file
/// byte for byte through record and secret writes and removals and through
/// `home.move`, and `home.get` never answers a `generation` field.
#[test]
fn a_legacy_generation_file_is_carried_byte_for_byte_and_never_answered() {
    let home = place();
    call(&home, "home.init");
    let seeded: &[u8] = b"4182\n\x00 legacy";
    std::fs::write(home.join("generation"), seeded).unwrap();
    let unanswered = |home: &Path| {
        assert_eq!(get(home).get("generation"), None);
        assert_eq!(call(home, "home.get").get("generation"), None);
    };
    unanswered(&home);
    let record = home.join("machine/legacy/record.json");
    let named = SdkValue::map([("name", SdkValue::text("legacy"))]);
    layerfs_api::home::write_entity(&record, &named).unwrap();
    let secret = SdkValue::map([("password", SdkValue::Bytes(vec![0, 1, 2]))]);
    layerfs_api::home::secrets::save_secret(&home, "store", "shop", &secret).unwrap();
    assert!(layerfs_api::home::secrets::remove_secret(&home, "store", "shop").unwrap());
    std::fs::remove_file(&record).unwrap();
    unanswered(&home);
    assert_eq!(std::fs::read(home.join("generation")).unwrap(), seeded);
    // the move carries it as one of the home's own entries
    let to = place();
    std::fs::create_dir_all(root(&to)).unwrap();
    let args = SdkValue::map([("to", SdkValue::text(to.display().to_string()))]);
    layerfs_api::call(Some(root(&home)), "home.move", args, &mut |_| {})
        .unwrap_or_else(|r| panic!("home.move: {}: {}", r.code, r.message));
    assert!(!home.join("generation").exists());
    assert_eq!(std::fs::read(to.join("generation")).unwrap(), seeded);
    unanswered(&to);
    assert_eq!(std::fs::read(to.join("generation")).unwrap(), seeded);
    let _ = std::fs::remove_dir_all(root(&home));
    let _ = std::fs::remove_dir_all(root(&to));
}
