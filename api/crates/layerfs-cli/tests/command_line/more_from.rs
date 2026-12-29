//! Continuation `more:` lines drop replaced `-from` file options alongside
//! their value forms while preserving unrelated `-from` options (#1674).
use crate::common::{self, bare_layerfs, layerfs, remove_home, run, run_with_stdin, tempdir, text};
use layerfs_cli::view::quote;
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn native_sandbox(home: &Path) -> PathBuf {
    use layerfs_api::home::{paths, write_record};
    layerfs_api::home::ensure(home).unwrap();
    let t = |text: &str| SdkValue::text(text);
    let folder = paths::run_root(home).join("layerfs-0a1b2c3d-s1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("daemon.log"), "listening\n").unwrap();
    let daemon = SdkValue::map([
        ("name", t("layerfs-0a1b2c3d-s1")),
        ("runtime", t("process")),
        ("directory", t(&folder.display().to_string())),
    ]);
    write_record(
        &paths::sandbox_record(home, "s1"),
        &SdkValue::map([
            ("name", t("s1")),
            ("layout", SdkValue::Int(5)),
            ("machine", t(layerfs_api::names::HOST_MACHINE)),
            ("id", t("s1")),
            ("runtime", t("process")),
            ("environment", daemon),
        ]),
    )
    .unwrap();
    folder
}

fn run_readable(home: &Path, cwd: &Path, words: &[&str]) -> (Option<i32>, String, String) {
    let mut command = bare_layerfs(home, words);
    command
        .current_dir(cwd)
        .env_remove("LAYERFS_LOGS")
        .env_remove("LAYERFS_LOGS_TAG");
    let out = run(&mut command);
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

fn run_more(home: &Path, cwd: &Path, err: &str) -> (Option<i32>, String, String) {
    let rest = err
        .trim_end()
        .strip_prefix("more: layerfs ")
        .unwrap_or_else(|| panic!("missing more line: {err:?}"));
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!("{} {rest}", quote(common::LAYERFS)))
        .current_dir(cwd)
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .env_remove("LAYERFS_LOGS")
        .env_remove("LAYERFS_LOGS_TAG")
        .stdin(Stdio::null());
    let out = run(&mut command);
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

fn ok(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

#[test]
fn cursor_from_is_replaced_on_more_line_and_advances_to_page_three() {
    let home = tempdir("more-cursor-from");
    let folder = native_sandbox(&home);
    let tmp = folder.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        std::fs::write(tmp.join(name), format!("{name}\n")).unwrap();
    }
    let dir = tmp.to_str().unwrap().to_owned();
    let page1 = ok(run(&mut layerfs(
        &home,
        &["sandbox", "files", "s1", &dir, "--limit", "2"],
    )));
    let page1 = json::parse(page1.trim()).unwrap();
    let c1 = page1
        .get_text("next_cursor")
        .expect("page 1 cursor")
        .to_owned();

    let inputs = home.join("inputs");
    std::fs::create_dir(&inputs).unwrap();
    std::fs::write(inputs.join("cur_file"), &c1).unwrap();
    std::fs::write(inputs.join("-cur_file"), &c1).unwrap();

    for (extra, before_sep) in [
        (
            &[dir.as_str(), "--limit", "2", "--cursor-from", "cur_file"][..],
            false,
        ),
        (
            &[dir.as_str(), "--limit", "2", "--cursor-from=cur_file"][..],
            false,
        ),
        (
            &[dir.as_str(), "--limit", "2", "--cursor_from", "cur_file"][..],
            false,
        ),
        (
            &[dir.as_str(), "--limit", "2", "--cursor_from=cur_file"][..],
            false,
        ),
        (
            &[dir.as_str(), "--limit", "2", "--cursor-from", "-cur_file"][..],
            false,
        ),
        (
            &[
                "--limit",
                "2",
                "--cursor-from",
                "cur_file",
                "--",
                dir.as_str(),
            ][..],
            true,
        ),
    ] {
        let mut words = vec!["sandbox", "files", "s1"];
        words.extend_from_slice(extra);
        let (code2, page2, err2) = run_readable(&home, &inputs, &words);
        assert_eq!(code2, Some(0), "{extra:?}: {err2}");
        assert!(
            page2.contains("c.txt") && page2.contains("d.txt"),
            "{extra:?}: {page2}"
        );
        assert!(
            !err2.contains("--cursor-from")
                && !err2.contains("--cursor_from")
                && !err2.contains("cur_file"),
            "{extra:?}: {err2}"
        );
        if before_sep {
            let tail = format!(" -- {}\n", quote(&dir));
            assert!(
                err2.starts_with("more: layerfs sandbox files s1 --limit 2 --cursor ")
                    && err2.ends_with(&tail),
                "{extra:?}: {err2}"
            );
        } else {
            let prefix = format!(
                "more: layerfs sandbox files s1 {} --limit 2 --cursor ",
                quote(&dir)
            );
            assert!(err2.starts_with(&prefix), "{extra:?}: {err2}");
        }
        let (code3, page3, err3) = run_more(&home, &inputs, &err2);
        assert_eq!((code3, err3.as_str()), (Some(0), ""), "{extra:?}: {page3}");
        assert!(
            page3.contains("e.txt") && !page3.contains("c.txt"),
            "{extra:?}: {page3}"
        );
    }

    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn offset_proof_from_and_unrelated_from_options_behave_on_more_line() {
    let source = tempdir("more-from-src");
    let home = tempdir("more-from-home");
    let inputs = tempdir("more-from-inputs");
    ok(run(&mut bare_layerfs(&home, &["store", "create", "s"])));
    ok(run(&mut bare_layerfs(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    )));
    ok(run(&mut bare_layerfs(
        &home,
        &["branch", "fork", "s/p", "dev"],
    )));

    let write_file = |path: &str, body: &[u8]| {
        ok(run_with_stdin(
            &mut bare_layerfs(&home, &["file", "write", "s/p", "dev", path]),
            body,
        ));
    };

    // Case 1: file.read --offset-proof-from variants are replaced on `more:`
    let wide = "a".repeat(1000) + "\n";
    write_file("/wide", wide.repeat(60).as_bytes());
    let page1 = ok(run(&mut bare_layerfs(
        &home,
        &["file", "read", "s/p", "dev", "/wide", "--json"],
    )));
    let page1 = json::parse(page1.trim()).unwrap();
    let commit = page1.get_text("commit").unwrap().to_owned();
    let start = page1.get_int("next_line").expect("page 1 next_line");
    let offset = page1.get_int("next_offset").expect("page 1 next_offset");
    let proof = page1
        .get_text("next_offset_proof")
        .expect("page 1 next_offset_proof")
        .to_owned();
    let start_str = start.to_string();
    let offset_str = offset.to_string();
    let next_line = start + 1;
    let third_line = start + 2;

    std::fs::write(inputs.join("pf_file"), &proof).unwrap();
    std::fs::write(inputs.join("-pf_file"), &proof).unwrap();

    for variant in [
        &["--offset-proof-from", "pf_file"][..],
        &["--offset-proof-from=pf_file"][..],
        &["--offset_proof_from", "pf_file"][..],
        &["--offset_proof-from=pf_file"][..],
        &["--offset-proof-from", "-pf_file"][..],
    ] {
        let mut words = vec![
            "file",
            "read",
            "s/p",
            "dev",
            "/wide",
            "--at",
            &commit,
            "--line",
            &start_str,
            "--offset",
            &offset_str,
        ];
        words.extend_from_slice(variant);
        words.extend_from_slice(&["--limit", "1"]);
        let (code, out, err) = run_readable(&home, &inputs, &words);
        assert_eq!(code, Some(0), "{variant:?}: {err}");
        assert!(
            out.starts_with(&format!("{start:>6}\t")),
            "{variant:?}: {out}"
        );
        assert!(
            !err.contains("-from") && !err.contains("_from") && !err.contains("pf_file"),
            "{variant:?}: {err}"
        );
        assert!(
            err.contains(&format!("--at {commit} --offset "))
                && err.contains(" --offset-proof ")
                && err.ends_with(&format!(" --line {next_line}\n")),
            "{variant:?}: {err}"
        );
        let (code2, out2, err2) = run_more(&home, &inputs, &err);
        assert_eq!(code2, Some(0), "{variant:?}: {err2}");
        assert!(
            out2.starts_with(&format!("{next_line:>6}\t")),
            "{variant:?}: {out2}"
        );
        assert!(
            err2.ends_with(&format!(" --line {third_line}\n")),
            "{variant:?}: {err2}"
        );
    }

    // Case 2: unrelated --exclude-from stays intact even when its file name
    // looks like a dropped flag (`--cursor`), while --cursor-from is replaced.
    for path in ["/a.txt", "/b.txt", "/c.txt", "/skip/d.txt"] {
        write_file(path, b"hit\n");
    }
    std::fs::write(inputs.join("--cursor"), "skip").unwrap();
    let mut page1_cmd = bare_layerfs(
        &home,
        &[
            "file",
            "grep",
            "s/p",
            "dev",
            "hit",
            "--exclude-from",
            "--cursor",
            "--limit",
            "1",
            "--json",
        ],
    );
    page1_cmd.current_dir(&inputs);
    let grep1 = json::parse(ok(run(&mut page1_cmd)).trim()).unwrap();
    let c1 = grep1
        .get_text("next_cursor")
        .expect("grep page 1 cursor")
        .to_owned();
    std::fs::write(inputs.join("grep_cur"), &c1).unwrap();

    let (code2, out2, err2) = run_readable(
        &home,
        &inputs,
        &[
            "file",
            "grep",
            "s/p",
            "dev",
            "hit",
            "--exclude-from",
            "--cursor",
            "--limit",
            "1",
            "--cursor-from",
            "grep_cur",
        ],
    );
    assert_eq!(code2, Some(0), "{err2}");
    assert_eq!(out2, "/b.txt:1:hit\n");
    assert!(
        err2.starts_with(
            "more: layerfs file grep s/p dev hit --exclude-from --cursor --limit 1 --cursor "
        ),
        "{err2:?}"
    );
    assert!(
        !err2.contains("--cursor-from") && !err2.contains("grep_cur"),
        "{err2:?}"
    );
    let (code3, out3, err3) = run_more(&home, &inputs, &err2);
    assert_eq!((code3, err3.as_str()), (Some(0), ""), "{out3}");
    assert_eq!(out3, "/c.txt:1:hit\n");

    std::fs::remove_dir_all(&inputs).unwrap();
    std::fs::remove_dir_all(&source).unwrap();
    remove_home(&home);
}
