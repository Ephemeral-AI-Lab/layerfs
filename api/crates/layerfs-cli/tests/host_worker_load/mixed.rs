#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]

use crate::proof;

use layerfs_protocol::sdk::SdkValue;
use proof::Cli;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SIZE: usize = 8 * 1024 * 1024;
const NEEDLE: &str = "needle-in-last-line";

fn history(home: &Path, branch: &str) -> Vec<SdkValue> {
    let history = proof::commit_list(home, "shop/api", branch, true);
    let Some(SdkValue::List(items)) = history.get("items") else {
        panic!("missing Commit history: {history:?}");
    };
    items.clone()
}

struct Export(PathBuf);

impl Drop for Export {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn worker_reads_share_a_store_with_direct_grep_and_a_streamed_large_write() {
    let fixture = proof::create();
    let home = &fixture.paths.home;
    let source = home.join("proof-input");
    Cli::spawn(home, &["store", "create", "other"]).ok();
    Cli::spawn(
        home,
        &["project", "init", "other/api", source.to_str().unwrap()],
    )
    .ok();
    for branch in ["scan", "writer"] {
        Cli::spawn(home, &["branch", "fork", "shop/api", branch, "main"]).ok();
    }

    let row = b"the witness is at the end of this file\n";
    let rows = SIZE / row.len();
    let mut hay = row.repeat(rows);
    hay.extend_from_slice(NEEDLE.as_bytes());
    hay.push(b'\n');
    let hay_file = home.join("hay-input");
    std::fs::write(&hay_file, hay).unwrap();
    Cli::spawn(
        home,
        &[
            "file",
            "write",
            "shop/api",
            "scan",
            "/hay",
            "--from",
            hay_file.to_str().unwrap(),
        ],
    )
    .ok();
    // that setup write started a worker (S2.2); the proof starts its own
    fixture.drain();
    proof::wait_for("the setup worker to exit", || {
        (!fixture.paths.socket.exists()).then_some(())
    });

    let payload: Vec<u8> = (0..SIZE)
        .map(|index| ((index ^ (index >> 8) ^ ((index >> 21) * 97)) & 0xff) as u8)
        .collect();
    let input = home.join("write-input");
    std::fs::write(&input, &payload).unwrap();
    let before = history(home, "writer");
    let published = proof::commits(&fixture);

    let mut worker = fixture.start();
    fixture.ping();
    proof::assert_reads(proof::spawn_reads(&fixture, 1, false));
    let other = ["file", "stat", "other/api", "main", "/hello"];
    let other_before = Cli::spawn(home, &other).ok();
    let gate = proof::lock_store(&fixture);
    // the grep reads the Store directly, in this process: the CLI's grep
    // takes the host worker route since #997, #999
    let grep = {
        let home = home.clone();
        std::thread::spawn(move || {
            layerfs_api::call(
                Some(crate::root::root_of(&home)),
                "file.grep",
                SdkValue::map([
                    ("project", SdkValue::text("shop/api")),
                    ("branch", SdkValue::text("scan")),
                    ("pattern", SdkValue::text(NEEDLE)),
                    ("caller", SdkValue::text(crate::fixture::CALLER)),
                ]),
                &mut |_| {},
            )
        })
    };
    let mut write = Cli::spawn(
        home,
        &[
            "file",
            "write",
            "shop/api",
            "writer",
            "/payload",
            "--from",
            input.to_str().unwrap(),
            "--detail",
        ],
    );
    // C4: seven small reads hold seven ordinary threads; the large write
    // streams through the worker (S2.2) on a write thread of its own, so
    // it is admitted beside them and takes no ordinary thread or slot.
    let reads = proof::spawn_reads(&fixture, 7, false);
    proof::pool(&fixture, 7, 8, 0);
    assert_eq!(Cli::spawn(home, &other).ok(), other_before);
    // The extra ordinary lane finished the unrelated Store before the
    // first Store was released. The final small read can now occupy it.
    let last_read = proof::spawn_reads(&fixture, 1, false);
    let mixed = proof::pool(&fixture, 8, 9, 0);
    assert_eq!(mixed.get_int("writes"), Some(1));
    assert_eq!(mixed.get_int("stores"), Some(2));
    drop(gate);

    let matches = grep
        .join()
        .unwrap()
        .unwrap_or_else(|refusal| panic!("file.grep: {refusal:?}"));
    let Some(SdkValue::List(matches)) = matches.get("items") else {
        panic!("missing grep matches: {matches:?}");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].get_text("path"), Some("/hay"));
    assert_eq!(matches[0].get_text("text"), Some(NEEDLE));
    assert_eq!(matches[0].get_int("line"), Some(rows as i64 + 1));
    proof::assert_reads(reads);
    proof::assert_reads(last_read);
    let completed = write.ok();
    let commits = history(home, "writer");
    assert_eq!(commits.len(), before.len() + 1);
    assert_eq!(&commits[1..], before.as_slice());
    assert_eq!(commits[0].get_text("commit"), completed.get_text("commit"));
    assert!(completed.get_text("commit").is_some());
    assert_eq!(proof::commits(&fixture), published);

    let destination = home.with_extension("mixed-export");
    assert!(!destination.exists());
    let export = Export(destination);
    Cli::spawn(
        home,
        &[
            "project",
            "export",
            "shop/api",
            export.0.to_str().unwrap(),
            "--branch",
            "writer",
        ],
    )
    .ok();
    assert!(std::fs::read(export.0.join("payload")).unwrap() == payload);
    fixture.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
}
