//! External process holding the real Store write ownership, with bounded life.
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

pub struct HeldWriter(Child);
impl HeldWriter {
    pub fn acquire(database: &std::path::Path) -> Self {
        Self::acquire_with_lane(database, false)
    }

    /// At publication, the Normal Store's idle TRUNCATE can own the WAL
    /// writer. Enter the same directory lane for BEGIN only, inside the
    /// bounded child. The real publish must reach SQLite with the lane free.
    pub fn acquire_with_lane(database: &std::path::Path, take_lane: bool) -> Self {
        let script = r#"
import sqlite3, sys, select
c = sqlite3.connect(sys.argv[1], timeout=0)
if sys.argv[2] == 'lane':
    import fcntl, os
    lane = os.open(os.path.dirname(sys.argv[1]) or '.', os.O_RDONLY | os.O_DIRECTORY)
    fcntl.flock(lane, fcntl.LOCK_EX)
c.execute('BEGIN IMMEDIATE')
if sys.argv[2] == 'lane':
    os.close(lane)
print('held', flush=True)
select.select([sys.stdin], [], [], 5)
c.rollback()
c.close()
"#;
        let child = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(database)
            .arg(if take_lane { "lane" } else { "direct" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut held = Self(child);
        let mut output = BufReader::new(held.0.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            let result = output.read_line(&mut line).map(|_| line);
            let _ = tx.send(result);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap(),
            "held\n"
        );
        reader.join().unwrap();
        held
    }
    pub fn release(mut self) {
        self.0
            .stdin
            .take()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        assert!(self.0.wait().unwrap().success());
    }
}
impl Drop for HeldWriter {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
