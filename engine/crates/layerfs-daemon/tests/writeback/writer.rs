//! A process of its own that holds files of a mount open for writing.
//!
//! The daemon of these tests runs in the test's process, and the drain's thread
//! closes its copies of that process's descriptors. Closing even a copy of a
//! file's descriptor writes the file's dirty pages out. So a test whose bytes
//! must stay in the kernel until the drain's own `fsync` writes them here.
#![cfg(target_os = "linux")]
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

/// Dropping it ends the process, which closes its files.
pub struct Writer {
    child: Child,
    ask: ChildStdin,
    lines: mpsc::Receiver<String>,
}
impl Writer {
    /// Opens the files it is given, then for each "<file> <offset> <text>"
    /// writes the text there and says so.
    const SCRIPT: &'static str = r"
import os, sys
files = [os.open(name, os.O_WRONLY) for name in sys.argv[1:]]
print('open', flush=True)
for line in sys.stdin:
    file, offset, text = line.rstrip('\n').split(' ', 2)
    os.pwrite(files[int(file)], text.encode(), int(offset))
    print('written', flush=True)
";
    /// Opens `files` of `directory`.
    pub fn open(directory: &Path, files: &[&str]) -> Self {
        let mut child = Command::new("python3")
            .args(["-c", Self::SCRIPT])
            .args(files)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(child.stdout.take().unwrap()).lines();
        let (tell, lines) = mpsc::channel();
        thread::spawn(move || {
            said.map_while(Result::ok)
                .try_for_each(|line| tell.send(line))
        });
        let ask = child.stdin.take().unwrap();
        let writer = Self { child, ask, lines };
        writer.said("open");
        writer
    }
    /// Writes `text` at `offset` of the file opened as number `file`.
    pub fn write(&mut self, file: usize, offset: usize, text: &str) {
        writeln!(self.ask, "{file} {offset} {text}").unwrap();
        self.said("written");
    }
    fn said(&self, word: &str) {
        let line = self.lines.recv_timeout(Duration::from_secs(20));
        assert_eq!(line.as_deref(), Ok(word), "the writer's answer");
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
