//! WinFsp by default, with a separate Linux Store for an explicit SMB mount.
use layerfs_api::windows::{self, smb, Home, Result};
use std::{env, path::Path, process::ExitCode};

const HELP: &str = "LayerFS experimental Windows x64 / WinFsp and SMB
Use --caller NAME or LAYERFS_CALLER. LAYERFS_ROOT selects an existing local NTFS folder.
  home doctor | machine doctor native
  store create STORE [--machine native]
  store connect STORE postgresql://HOST[:PORT]/DATABASE [--user ROLE] [--password-stdin] [--synchronous-commit local|on|off|remote_write|remote_apply] [--dry-run]
    New connections require --user and --password-stdin. Provide one UTF-8 line via a pipe.
    Native SQLite and PostgreSQL mounts use the sibling layerfs-daemon.exe.
  store create STORE --backend smb [--file-acls] [--distro Ubuntu] [--linux-user layerfs-dev] [--cli-dir WSL_DIR] [--image LOCAL_IMAGE]
  store list
  store doctor STORE
  project init STORE/PROJECT SOURCE [--branch work]
  branch fork STORE/PROJECT NEW [FROM]
  workspace mount STORE/PROJECT BRANCH --host --path R: [--name NAME] [--ignore-case] [--network-volume] [--auto-checkpoint SECONDS]
  workspace mount STORE/PROJECT BRANCH --host --path R: --backend smb [--name NAME] [--ignore-case] [--reader SID] [--writer SID]
  workspace join INVITE --path R:
  workspace leave INVITE --path R:
  workspace link-info host:NAME PATH  (SMB owner only)
  workspace links host:NAME PATH      (SMB owner only)
  workspace links --visible R: PATH   (SMB caller, readable names only)
  workspace chmod host:NAME u+x|u-x PATH  (SMB owner only)
  workspace hardlink host:NAME EXISTING NEW
  workspace symlink host:NAME RELATIVE_TARGET NEW  (WinFsp only)
  workspace checkpoint host:NAME  (WinFsp only, saves pending changes separately)
  workspace recover host:NEW --checkpoint ID --path R:  (WinFsp manual ID, auto_slot or current auto_checkpoint)
  workspace recover host:NAME [--pending] [--path R:]  (SMB requires --pending)
  workspace status host:NAME
  workspace commit host:NAME [-m MESSAGE]
  workspace unmount host:NAME [--discard [--force]]
If --name is omitted, use STORE/PROJECT BRANCH instead of host:NAME.
WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos https://winfsp.dev/";

fn error(message: &str, code: u8) -> ExitCode {
    eprintln!("{{\"error\":{}}}", quote(message));
    ExitCode::from(code)
}
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\0'..='\x1f' => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}
pub fn wrong(message: String) -> ExitCode {
    error(&message, 2)
}
fn flag(words: &mut Vec<String>, name: &str) -> bool {
    if let Some(i) = words.iter().position(|w| w == name) {
        words.remove(i);
        true
    } else {
        false
    }
}
fn option(words: &mut Vec<String>, name: &str) -> std::result::Result<Option<String>, String> {
    let Some(i) = words.iter().position(|w| w == name) else {
        return Ok(None);
    };
    if i + 1 == words.len() || words[i + 1].starts_with("--") {
        return Err(format!("missing value for {name}"));
    }
    words.remove(i);
    Ok(Some(words.remove(i)))
}
// Escape each component independently. Dots in a project and a Branch
// must never select the same endpoint as a different project/Branch pair.
fn implicit_name(project: &str, branch: &str) -> String {
    let mut name = String::from("auto-");
    for b in project.bytes().chain([0]).chain(branch.bytes()) {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' {
            name.push(b as char)
        } else {
            name.push_str(&format!("_{b:02x}"))
        }
    }
    name
}
fn read_password(mut source: impl std::io::Read) -> std::result::Result<String, String> {
    use std::io::Read;
    let mut line = String::new();
    (&mut source)
        .take(4099)
        .read_to_string(&mut line)
        .map_err(|_| "unable to read password as UTF-8")?;
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    if line.is_empty() || line.len() > 4096 || line.contains(['\0', '\r', '\n']) {
        return Err("expected a single nonempty password line".into());
    }
    Ok(line)
}

fn run(mut words: Vec<String>) -> std::result::Result<Result<String>, String> {
    let caller = option(&mut words, "--caller")?
        .or_else(|| env::var("LAYERFS_CALLER").ok())
        .filter(|s| !s.trim().is_empty() && !s.contains(['\n', '\r']))
        .ok_or("provide --caller NAME or LAYERFS_CALLER")?;
    let _detail = flag(&mut words, "--detail");
    let _json = flag(&mut words, "--json");
    if words.len() < 2 {
        return Err(HELP.into());
    }
    let rest = words.split_off(2);
    let mut args = rest;
    let home = Home::open;
    let command = (words[0].as_str(), words[1].as_str());
    let mut value = None;
    let backend = if matches!(command, ("workspace", "mount") | ("store", "create")) {
        match option(&mut args, "--backend")?.as_deref() {
            None | Some("winfsp") => false,
            Some("smb") => true,
            _ => return Err("expected --backend winfsp or smb".into()),
        }
    } else {
        false
    };
    let pending = command == ("workspace", "recover") && flag(&mut args, "--pending");
    match command {
        ("store", "connect") => {
            let user = option(&mut args, "--user")?;
            let sync = option(&mut args, "--synchronous-commit")?;
            let dry = flag(&mut args, "--dry-run");
            let input = flag(&mut args, "--password-stdin");
            let [name, url] = args.as_slice() else {
                return Err("expected store connect STORE URL [--user ROLE] [--password-stdin] [--synchronous-commit SETTING] [--dry-run]".into());
            };
            let password = if input {
                use std::io::IsTerminal;
                if std::io::stdin().is_terminal() {
                    return Err("pipe the password into --password-stdin".into());
                }
                Some(read_password(std::io::stdin().lock())?)
            } else {
                None
            };
            return Ok(home().and_then(|h| {
                windows::connect(
                    &h,
                    name,
                    url,
                    user.as_deref(),
                    password.as_deref(),
                    sync.as_deref(),
                    dry,
                )
            }));
        }
        ("store", "create") => {
            if backend {
                let acl = flag(&mut args, "--file-acls");
                let setup = smb::Setup {
                    acl,
                    distro: option(&mut args, "--distro")?.unwrap_or_else(|| "Ubuntu".into()),
                    user: option(&mut args, "--linux-user")?
                        .unwrap_or_else(|| "layerfs-dev".into()),
                    cli: option(&mut args, "--cli-dir")?.unwrap_or_default(),
                    image: option(&mut args, "--image")?.unwrap_or_else(|| {
                        if acl {
                            "lfs-smb-acl:trial"
                        } else {
                            "lfs-smb-p1:trial"
                        }
                        .into()
                    }),
                };
                if args.len() != 1 {
                    return Err(HELP.into());
                }
                return Ok(home().and_then(|h| smb::create(&h, &args[0], setup, &caller)));
            }
            if option(&mut args, "--machine")?.is_some_and(|s| s != "native") {
                return Err("Windows supports --machine native only".into());
            }
        }
        ("project", "init") => value = option(&mut args, "--branch")?,
        ("workspace", "mount") => {
            let path = option(&mut args, "--path")?.ok_or("missing --path R:")?;
            let name = option(&mut args, "--name")?;
            let options = windows::MountOptions {
                fold: flag(&mut args, "--ignore-case"),
                network: flag(&mut args, "--network-volume"),
                auto_checkpoint: option(&mut args, "--auto-checkpoint")?
                    .map(|s| {
                        s.parse::<std::num::NonZeroU32>().map_err(|_| {
                            "--auto-checkpoint requires positive whole seconds".to_owned()
                        })
                    })
                    .transpose()?,
            };
            let shares = if backend {
                if options.auto_checkpoint.is_some() {
                    return Err("--auto-checkpoint requires WinFsp".into());
                }
                if options.network {
                    return Err("--network-volume is a WinFsp option".into());
                }
                Some(smb::Options {
                    fold: options.fold,
                    reader: option(&mut args, "--reader")?.unwrap_or_else(|| "-".into()),
                    writer: option(&mut args, "--writer")?.unwrap_or_else(|| "-".into()),
                })
            } else {
                None
            };
            if !flag(&mut args, "--host") || args.len() != 2 {
                return Err(HELP.into());
            }
            if name
                .as_ref()
                .is_some_and(|n| n.to_ascii_lowercase().starts_with("auto-"))
            {
                return Err("auto- is reserved for implicit Workspace names".into());
            }
            let name = name.unwrap_or_else(|| implicit_name(&args[0], &args[1]));
            return Ok(home().and_then(|h| {
                if let Some(shares) = shares {
                    return smb::mount(&h, &args[0], &args[1], &name, &path, shares);
                }
                if let Some((store, _)) = args[0].split_once('/') {
                    if smb::has_route(&h, store)? {
                        return Err("WSL Store requires --backend smb".into());
                    }
                }
                windows::mount(&h, &args[0], &args[1], &name, &path, options)
            }));
        }
        ("workspace", verb @ ("join" | "leave")) => {
            let path = option(&mut args, "--path")?.ok_or("missing --path")?;
            if args.len() != 1 {
                return Err(HELP.into());
            }
            return Ok(smb::guest(&args[0], &path, verb == "join"));
        }
        ("workspace", "recover") => {
            value = option(&mut args, "--path")?;
            if let Some(token) = option(&mut args, "--checkpoint")? {
                if pending || args.len() != 1 {
                    return Err(HELP.into());
                }
                let path = value.ok_or("checkpoint recovery requires --path")?;
                return Ok(home().and_then(|h| windows::restore(&h, &args[0], &token, &path)));
            }
        }
        ("workspace", "commit") => value = option(&mut args, "-m")?,
        ("workspace", "unmount") if flag(&mut args, "--discard") => {
            value = Some(
                if flag(&mut args, "--force") {
                    "force-discard"
                } else {
                    "discard"
                }
                .into(),
            )
        }
        _ => {}
    }
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let value = value.as_deref();
    Ok(match (command, args.as_slice()) {
        (("home", "doctor"), []) | (("machine", "doctor"), ["native"]) => home().and_then(|h| {
            Ok(format!(
                "experimental native {} WinFsp {} daemon={} stores=sqlite,postgresql",
                h.directory().display(),
                windows::daemon_doctor()?,
                windows::daemon_path()?.display()
            ))
        }),
        (("workspace", "links"), ["--visible", drive, path]) => smb::visible_links(drive, path),
        (("workspace", verb @ ("links" | "link-info")), [name, path]) => {
            home().and_then(|h| windows::request(&h, name, verb, &caller, path))
        }
        (("workspace", "chmod"), [name, mode @ ("u+x" | "u-x"), path]) => home()
            .and_then(|h| windows::request(&h, name, "chmod", &caller, &format!("{mode}\t{path}"))),
        (("workspace", verb @ ("hardlink" | "symlink")), [name, target, dest]) => {
            if target.contains('\t') || dest.contains('\t') {
                return Err("invalid link name".into());
            }
            home().and_then(|h| {
                windows::request(&h, name, verb, &caller, &format!("{target}\t{dest}"))
            })
        }
        (("store", "list"), []) => home().and_then(|h| Ok(h.stores()?.join(" "))),
        (("store", "create"), [store]) => home().and_then(|h| windows::create(&h, store)),
        (("store", "doctor"), [store]) => home().and_then(|h| {
            if smb::has_route(&h, store)? {
                smb::doctor(&h, store, &caller)
            } else {
                windows::doctor(&h, store)
            }
        }),
        (("project", "init"), [id, source]) => home().and_then(|h| {
            if smb::has_route(&h, id.split('/').next().unwrap_or(""))? {
                smb::initialize(&h, id, Path::new(source), value.unwrap_or("work"), &caller)
            } else {
                windows::initialize(&h, id, Path::new(source), value.unwrap_or("work"))
            }
        }),
        (("branch", "fork"), [id, branch, from @ ..]) if from.len() <= 1 => home().and_then(|h| {
            if smb::has_route(&h, id.split('/').next().unwrap_or(""))? {
                smb::fork(&h, id, branch, from.first().unwrap_or(&"main"), &caller)
            } else {
                windows::fork(&h, id, branch, from.first().unwrap_or(&"main"))
            }
        }),
        (("workspace", "recover"), [name]) => {
            home().and_then(|h| windows::recover(&h, name, value, pending))
        }
        (
            ("workspace", verb @ ("status" | "checkpoint" | "commit" | "unmount")),
            [name, rest @ ..],
        ) if rest.is_empty() || (rest.len() == 1 && name.contains('/')) => {
            let name = if rest.is_empty() {
                name.to_string()
            } else {
                format!("host:{}", implicit_name(name, rest[0]))
            };
            let (verb, message) = if verb == "unmount" {
                (value.unwrap_or(verb), "")
            } else {
                (verb, value.unwrap_or(""))
            };
            home().and_then(|h| windows::request(&h, &name, verb, &caller, message))
        }
        _ => return Err(HELP.into()),
    })
}
pub fn main(words: Vec<String>) -> ExitCode {
    if let [cmd, id, branch, name, path, version, token] = words.as_slice() {
        if cmd == "__smb-resume" {
            let options = smb::Options {
                fold: version == "smb2i",
                reader: "-".into(),
                writer: "-".into(),
            };
            if let Err(e) = Home::open()
                .and_then(|h| smb::serve(&h, id, branch, name, path, options, Some(token)))
            {
                println!("ERR {}", e.to_string().replace(['\n', '\r'], " "));
                return ExitCode::from(125);
            }
            return ExitCode::SUCCESS;
        }
    }
    if let [cmd, id, branch, name, path, case, reader, writer] = words.as_slice() {
        if cmd == "__smb-host" {
            let opts = smb::Options {
                fold: case == "fold",
                reader: reader.clone(),
                writer: writer.clone(),
            };
            if let Err(e) =
                Home::open().and_then(|h| smb::serve(&h, id, branch, name, path, opts, None))
            {
                println!("ERR {}", e.to_string().replace(['\n', '\r'], " "));
                return ExitCode::from(125);
            }
            return ExitCode::SUCCESS;
        }
    }
    if words == ["--version"] {
        println!("layerfs {} experimental-windows", env!("CARGO_PKG_VERSION"))
    } else if words == ["help"] || words == ["--help"] {
        println!("{HELP}")
    } else {
        match run(words) {
            Ok(Ok(s)) => println!("{{\"result\":{}}}", quote(&s)),
            Ok(Err(e)) => return error(&e.to_string(), 125),
            Err(e) => return wrong(e),
        }
    }
    ExitCode::SUCCESS
}
