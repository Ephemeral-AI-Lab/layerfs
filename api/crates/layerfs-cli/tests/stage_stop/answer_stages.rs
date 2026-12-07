//! The `layerfs` command once its answer is written in full (stopfix v1
//! item 5, owner decision I2): a second `SIGINT` or `SIGTERM` then changes
//! neither the exit code nor the output. The command parks at its
//! `layerfs:Answered` point, which it reaches once its answer is written.
use crate::fixture::call;
use crate::gate::park;
use layerfs_home::json;
use nix::sys::signal::Signal;
use std::time::Duration;

#[test]
fn answered_then_a_second_signal_keeps_the_code_and_the_output() {
    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let home = crate::common::tempdir(&format!("stage-answered-{tag}-home"));
        let src = crate::common::tempdir(&format!("stage-answered-{tag}-src"));
        std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
        call(&home, &["home", "init"]);
        call(&home, &["store", "create", "s"]);
        let words = ["project", "init", "s/p", src.to_str().unwrap()];
        let mut parked = park(&home, &words, "layerfs", "Answered");
        parked.send(which);
        std::thread::sleep(Duration::from_millis(200));
        parked.send(which);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !parked.gone(),
            "{tag}: a second signal after the answer ended the process"
        );
        parked.go();
        let ended = parked.ended();
        assert_eq!(ended.status.code(), Some(0), "{tag}: {ended:?}");
        let answer = json::parse(ended.stdout.trim())
            .unwrap_or_else(|e| panic!("{tag}: the answer is cut: {e:?}: {ended:?}"));
        assert!(answer.get("commit").is_some(), "{tag}: {answer:?}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&src);
    }
}
