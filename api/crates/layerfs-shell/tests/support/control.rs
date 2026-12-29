//! A bounded Windows test controller, with neither runtime secrets nor a cross-session launcher.
#![forbid(unsafe_code)]
#[cfg(not(windows))]
fn main() {}
#[cfg(windows)]
fn main() {
    windows::run();
}

#[cfg(windows)]
mod windows {
    use layerfs_shell::{Decision, Directory, Entry, Event};
    use std::{
        io::{self, BufRead, Write},
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    struct Owned(Child);
    impl Drop for Owned {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) && self.0.kill().is_ok() {
                let _ = self.0.wait();
            }
        }
    }

    pub(super) fn run() {
        let end = Instant::now() + Duration::from_secs(12);
        let mut input = io::stdin().lock().lines();
        let request = input.next().unwrap().unwrap();
        let registered = request.starts_with("registered-");
        let action = request
            .strip_prefix("registered-")
            .or_else(|| request.strip_prefix("direct-"))
            .unwrap_or(&request);
        let (stock, action) = match action.strip_prefix("windows-") {
            Some(s) => (true, s),
            None => (false, action),
        };
        let path = std::env::current_exe().unwrap();
        let bin = path.parent().unwrap();
        if action == "no-desktop" {
            assert!(Command::new(bin.join("viewcheck.exe"))
                .arg("--session-zero")
                .stdin(Stdio::null())
                .status()
                .unwrap()
                .success());
            let private = std::env::temp_dir();
            let rows = std::fs::read_dir(private.join("entries")).unwrap();
            let error = Directory::explore_listing(
                bin,
                &private,
                rows,
                || true,
                |_, _| panic!("unexpected edit"),
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("interactive desktop"));
            println!("desktop 0 opened 0 edits 0");
            return;
        }
        if action == "unsupported" {
            let private = std::env::temp_dir();
            let rows = std::fs::read_dir(private.join("entries")).unwrap();
            assert!(Directory::from_listing(bin, &private, rows).is_err());
            println!("unsupported 1 opened 0");
            return;
        }
        if matches!(action, "close" | "listing" | "local" | "empty") {
            let total = match action {
                "listing" => 50_000,
                "empty" => 0,
                _ => 1,
            };
            let entries = (0..total).map(|index| Entry {
                name: format!("item-{index:05}.txt"),
                directory: false,
            });
            let private = std::env::temp_dir();
            let owner = if action == "local" {
                let rows = std::fs::read_dir(private.join("entries")).unwrap();
                Directory::from_listing(bin, &private, rows).unwrap()
            } else {
                Directory::open(bin, &private, entries).unwrap()
            };
            let owner = if stock {
                owner.with_windows_view()
            } else {
                owner
            };
            let mut observations = 0;
            owner
                .show_while(
                    || {
                        observations += 1;
                        observations < 2
                    },
                    |_, _| panic!("unexpected edit"),
                )
                .unwrap();
            assert_eq!(observations, 2);
            assert!(Instant::now() < end);
            if action == "local" {
                println!("enumerated 1 closed 1 edits 0");
            } else {
                println!("opened 1 closed 1 edits 0 rows {total}");
            }
            return;
        }
        let from = input.next().unwrap().unwrap();
        let to = input.next().unwrap().unwrap();
        let retained = matches!(action, "early" | "hold");
        let early = action == "early";
        let action = if retained { "rename" } else { action };
        let batch = action == "batch";
        let reuse = action == "reuse";
        let taken = if batch {
            input.next().unwrap().unwrap()
        } else {
            String::new()
        };
        assert!(matches!(
            action,
            "batch" | "rename" | "unknown" | "cancel" | "conflict" | "reuse"
        ));
        let mut rows = String::new();
        let mut catalog = Vec::new();
        loop {
            let line = input.next().unwrap().unwrap();
            rows.push_str(&line);
            rows.push('\n');
            if line == "." {
                break;
            }
            let (kind, name) = line.split_once(' ').unwrap();
            assert!(matches!(kind, "F" | "D"));
            catalog.push(Entry {
                name: name.into(),
                directory: kind == "D",
            });
        }
        let count = catalog.len();
        let sibling = if reuse {
            assert_eq!(count, 2);
            assert_eq!(catalog[0].name, from);
            catalog[1].name.clone()
        } else {
            String::new()
        };
        let mut owner = Directory::open(bin, &std::env::temp_dir(), catalog).unwrap();
        let mut view = Owned(
            Command::new(bin.join(if registered {
                "registered-view.exe"
            } else {
                "viewcheck.exe"
            }))
            .current_dir(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
        );
        let mut spec = view.0.stdin.take().unwrap();
        writeln!(
            spec,
            "{}\n{request}\n{from}\n{to}",
            owner.marker().to_str().unwrap()
        )
        .unwrap();
        if batch {
            writeln!(spec, "{taken}").unwrap();
        }
        spec.write_all(rows.as_bytes()).unwrap();
        let mut release = retained.then_some(spec);

        let expected =
            usize::from(action != "cancel") + usize::from(batch) + 2 * usize::from(reuse);
        let mut attempts = 0;
        let mut confirmed = 0;
        let mut occupied = 0;
        let mut unknown = 0;
        loop {
            assert!(Instant::now() < end, "view timeout");
            if let Some(status) = view.0.try_wait().unwrap() {
                assert!(status.success());
            }
            let result = owner.step(Duration::from_millis(80), |old, new| {
                assert!(attempts < expected);
                let want = match attempts {
                    0 if batch => (&from, &taken),
                    1 if reuse => (&to, &from),
                    2 if reuse => (&sibling, &to),
                    _ => (&from, &to),
                };
                assert_eq!((old, new), (want.0.as_str(), want.1.as_str()));
                let exists = (batch && attempts == 0) || action == "conflict";
                attempts += 1;
                println!("rename\n{old}\n{new}");
                io::stdout().flush().unwrap();
                let answer = input.next().transpose().unwrap();
                if action == "unknown" {
                    assert!(answer.is_none());
                    return Decision::Unconfirmed;
                }
                let reply = answer.unwrap();
                assert!(reply == if exists { "exists" } else { "renamed" });
                if exists {
                    Decision::Occupied
                } else {
                    Decision::Renamed
                }
            });
            if early && result.is_err() {
                assert_eq!(confirmed, 1);
                assert!(view.0.try_wait().unwrap().is_none());
                release.take().unwrap().write_all(b"?").unwrap();
                break;
            }
            match result.unwrap() {
                Event::Idle => (),
                Event::Answered(Decision::Renamed) => confirmed += 1,
                Event::Answered(Decision::Occupied) => occupied += 1,
                Event::Answered(Decision::Unconfirmed) => {
                    unknown += 1;
                    break;
                }
                Event::Closed => {
                    assert!(!early);
                    if let Some(mut input) = release.take() {
                        assert_eq!(confirmed, 1);
                        assert!(view.0.try_wait().unwrap().is_none());
                        input.write_all(b"!").unwrap();
                    }
                    break;
                }
            }
        }
        assert!(owner.step(Duration::ZERO, |_, _| unreachable!()).is_err());
        loop {
            if let Some(exit) = view.0.try_wait().unwrap() {
                assert!(exit.success());
                break;
            }
            assert!(Instant::now() < end, "closing timeout");
            thread::sleep(Duration::from_millis(12));
        }
        assert_eq!(expected, attempts);
        assert_eq!(occupied, usize::from(batch || action == "conflict"));
        assert_eq!(unknown, usize::from(action == "unknown"));
        assert_eq!(
            confirmed,
            usize::from(batch || action == "rename") + 3 * usize::from(reuse)
        );
        if retained {
            assert!(release.is_none());
            eprintln!("owner_release early={}", u8::from(early));
            println!("release {}", if early { "unconfirmed" } else { "clean" });
            return;
        }
        eprint!("adapter=1 closed=1 calls={attempts} occupied={occupied} unknown={unknown} ok={confirmed} ");
        println!("done {count} {attempts} {confirmed}");
    }
}
