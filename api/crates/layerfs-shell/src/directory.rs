use crate::process::{command, directory, invalid, opened, reader, uncertain, Owned, Record};
use crate::{Decision, Entry, Event};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ChildStdin,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

fn leaf(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.ends_with([' ', '.'])
        && name
            .bytes()
            .all(|c| (32..=126).contains(&c) && !br#"\/*?<>:"|"#.contains(&c))
}

/// One foreground broker holding a single directory snapshot.
///
/// Obtain a fresh instance for each view. Keep the directory quiescent except
/// for edits handled by this controller. Dropping the owner closes its broker.
pub struct Directory {
    bin: PathBuf,
    marker: PathBuf,
    broker: Owned,
    input: Option<ChildStdin>,
    records: Receiver<Record>,
    names: BTreeMap<String, String>,
    finished: bool,
    windows_view: bool,
}
impl Directory {
    /// Prepare a view from an authoritative listing. Both paths must be absolute
    /// private local directories. The binaries directory contains the trusted
    /// Windows companion and Shell DLL. The scratch directory receives two new
    /// empty directories. Their custody remains with the caller after close.
    ///
    /// The caller must not pass inheritable credentials or record private output.
    pub fn open(
        bin: &Path,
        private: &Path,
        entries: impl IntoIterator<Item = Entry>,
    ) -> io::Result<Self> {
        Self::prepare(bin, private, entries.into_iter().map(Ok), false)
    }

    /// Use exactly one non-recursive Windows directory enumeration supplied
    /// by the controller. Reject the entire listing on an unsupported entry,
    /// a reparse point, a case collision or an incomplete result. The caller
    /// selects the parent and retains the attachment and its write authority.
    pub fn from_listing(bin: &Path, private: &Path, listing: fs::ReadDir) -> io::Result<Self> {
        Self::prepare(bin, private, Self::rows(listing), false)
    }

    fn rows(listing: fs::ReadDir) -> impl Iterator<Item = io::Result<Entry>> {
        listing.map(|entry| {
            entry
                .map_err(crate::event::listing_error)
                .and_then(Entry::try_from)
        })
    }

    /// Open one foreground view in the current desktop's File Explorer.
    ///
    /// Supply the same verified paths, one-level listing and single-attempt
    /// rename callback as for [Self::from_listing] and [Self::show_while].
    /// Requires the optional opener and an existing, trusted per-user folder
    /// registration. Never installs it, opens a drive or switches to another
    /// view. Windows opens the private marker, never the underlying NFS path.
    ///
    /// A return of Ok means the view activated and the owner observed a clean
    /// close. It does not count edits. Returning false from the local lifetime
    /// check withdraws authority without closing any Explorer window. After an
    /// error, an earlier rename may have published. Inspect before proceeding.
    pub fn explore_listing(
        bin: &Path,
        private: &Path,
        listing: fs::ReadDir,
        mut active: impl FnMut() -> bool,
        mut change: impl FnMut(&str, &str) -> Decision,
    ) -> io::Result<()> {
        let withdrawn = || io::Error::new(io::ErrorKind::Interrupted, "Explorer view withdrawn");
        if !active() {
            return Err(withdrawn());
        }
        // Refuse unsupported logons before reading the listing, creating a
        // marker or acquiring a broker. Opening rechecks these prerequisites.
        crate::process::explorer(bin, None)?;
        let mut owner = Self::prepare(bin, private, Self::rows(listing), true)?;
        if !active() {
            return Err(withdrawn());
        }
        crate::process::explorer(bin, Some(&owner.marker))?;
        match owner.records.recv_timeout(Duration::from_secs(10)) {
            Ok(Record::Activated) => {}
            _ => {
                return Err(io::Error::other(
                    "LayerFS view activation in Explorer unconfirmed",
                ))
            }
        }
        loop {
            if !active() {
                return Err(withdrawn());
            }
            let event = owner.step(Duration::from_millis(100), |from, to| {
                if active() {
                    change(from, to)
                } else {
                    Decision::Unconfirmed
                }
            })?;
            match event {
                Event::Closed => return Ok(()),
                Event::Answered(Decision::Unconfirmed) => return Err(uncertain()),
                Event::Idle | Event::Answered(_) => {}
            }
        }
    }

    fn prepare(
        bin: &Path,
        private: &Path,
        entries: impl Iterator<Item = io::Result<Entry>>,
        explorer: bool,
    ) -> io::Result<Self> {
        directory(private)?;
        let mode = if explorer {
            "--serve-explorer"
        } else {
            "--serve"
        };
        let mut broker = Owned(command(bin)?.arg(mode).spawn()?);
        let mut input = broker.0.stdin.take().ok_or_else(invalid)?;
        let mut names = BTreeMap::new();
        let mut window = Vec::with_capacity(16384);
        for entry in entries {
            let entry = entry?;
            if !leaf(&entry.name) {
                return Err(invalid());
            }
            let kind = if entry.directory { "D" } else { "F" };
            writeln!(window, "{kind} {}", entry.name)?;
            if names
                .insert(entry.name.to_ascii_lowercase(), entry.name)
                .is_some()
            {
                return Err(invalid());
            }
            if window.len() >= 16_000 {
                input.write_all(&window)?;
                window.clear();
            }
        }
        window.extend_from_slice(b".\n");
        input.write_all(&window)?;
        input.flush()?;
        let records = reader(broker.0.stdout.take().ok_or_else(invalid)?)?;
        let Ok(Record::Ready(id)) = records.recv_timeout(Duration::from_secs(5)) else {
            return Err(invalid());
        };
        let parent = private.join(format!("LayerFS-{id}"));
        let marker = parent.join("LayerFS.{18DDADF6-D342-4938-A941-D171F7915D3B}");
        let text = marker.to_str().ok_or_else(invalid)?;
        if text.encode_utf16().count() >= 260 || text.chars().any(char::is_control) {
            return Err(invalid());
        }
        fs::create_dir(&parent)?;
        fs::create_dir(&marker)?;
        directory(&marker)?;
        Ok(Self {
            bin: bin.into(),
            marker,
            broker,
            input: Some(input),
            records,
            names,
            finished: false,
            windows_view: false,
        })
    }

    /// Ask Windows to provide the default Shell folder view and label editor
    /// in the foreground host. Applies to show and show_while only. Failure
    /// to create the view ends the call. Opening an ordinary path in Explorer
    /// still uses the system filesystem handler.
    pub fn with_windows_view(mut self) -> Self {
        self.windows_view = true;
        self
    }

    /// The private marker for a native host that activates this folder. Give it
    /// to one view only. An ordinary filesystem directory does not prove activation.
    pub fn marker(&self) -> &Path {
        &self.marker
    }

    /// Handle at most one command for a separately hosted view. Idle denotes
    /// readiness waiting only. A callback must verify the current binding and
    /// operate on the two supplied leaves in the original directory only.
    /// A transport error or unconfirmed result ends this owner permanently.
    pub fn step(
        &mut self,
        timeout: Duration,
        change: impl FnOnce(&str, &str) -> Decision,
    ) -> io::Result<Event> {
        if self.finished {
            return Err(uncertain());
        }
        let record = match self.records.recv_timeout(timeout) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => return Ok(Event::Idle),
            Err(RecvTimeoutError::Disconnected) => {
                self.finished = true;
                return Err(uncertain());
            }
        };
        self.finished = true;
        match record {
            Record::Ready(_) | Record::Activated => Err(uncertain()),
            Record::Closed => {
                self.broker.finish(0)?;
                Ok(Event::Closed)
            }
            Record::Rename(old, new) => {
                let key = old.to_ascii_lowercase();
                if self.names.get(&key) != Some(&old)
                    || !leaf(&new)
                    || old.eq_ignore_ascii_case(&new)
                {
                    return Err(uncertain());
                }
                let answer = change(&old, &new);
                let ack = match answer {
                    Decision::Renamed => {
                        if self.names.insert(new.to_ascii_lowercase(), new).is_some() {
                            return Err(uncertain());
                        }
                        self.names.remove(&key);
                        "renamed\n"
                    }
                    Decision::Occupied => "exists\n",
                    Decision::Unconfirmed => {
                        drop(self.input.take());
                        self.broker.finish(75)?;
                        return Ok(Event::Answered(answer));
                    }
                };
                let pipe = self.input.as_mut().ok_or_else(uncertain)?;
                pipe.write_all(ack.as_bytes())
                    .and_then(|_| pipe.flush())
                    .map_err(|_| uncertain())?;
                self.finished = false;
                Ok(Event::Answered(answer))
            }
        }
    }

    /// Open the registration-free foreground view and serve it until the user
    /// closes it. Never starts Explorer, an elevated application or a service.
    /// No Commit or retry follows. An error may follow a published rename.
    pub fn show(self, change: impl FnMut(&str, &str) -> Decision) -> io::Result<()> {
        self.show_while(|| true, change)
    }

    /// Show this directory until the window closes or the controller withdraws
    /// the view. Check the caller's local lifetime flag at idle and at dispatch.
    /// Once false, no further edit reaches the callback. An edit racing closure
    /// is unconfirmed. This flag does not replace the binding check in `change`.
    pub fn show_while(
        mut self,
        mut active: impl FnMut() -> bool,
        mut change: impl FnMut(&str, &str) -> Decision,
    ) -> io::Result<()> {
        if self.finished {
            return Err(uncertain());
        }
        let mode = if self.windows_view {
            "--defview"
        } else {
            "--view"
        };
        let mut view = Owned(command(&self.bin)?.arg(mode).spawn()?);
        let mut path = view.0.stdin.take().ok_or_else(invalid)?;
        writeln!(path, "{}", self.marker.to_str().ok_or_else(invalid)?)?;
        path.flush()?;
        // A clean broker exit on its own cannot prove this view ever opened.
        opened(view.0.stdout.take().ok_or_else(invalid)?)?;
        // The view watches this private pipe until it closes.
        let mut lease = Some(path);
        let mut closing = None;
        let mut frozen = false;
        loop {
            if lease.is_some() && !active() {
                drop(lease.take());
                closing = Some(Instant::now() + Duration::from_secs(2));
            }
            let status = if frozen {
                view.status_within(Duration::from_millis(100))?
            } else {
                let mut withdrawn = false;
                let event = self.step(Duration::from_millis(100), |from, to| {
                    if lease.is_none() || !active() {
                        withdrawn = true;
                        return Decision::Unconfirmed;
                    }
                    change(from, to)
                })?;
                if withdrawn {
                    return Err(uncertain());
                }
                match event {
                    Event::Closed => return view.finish(0),
                    // No subsequent operation is admitted. Keep the explanation
                    // visible until the user or the controller closes the window.
                    Event::Answered(Decision::Unconfirmed) => frozen = true,
                    Event::Answered(_) | Event::Idle => {}
                }
                view.0.try_wait()?
            };
            if let Some(status) = status {
                if !status.success() || frozen {
                    return Err(uncertain());
                }
                closing.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                drop(lease.take());
            }
            if closing.is_some_and(|end| Instant::now() >= end) {
                return Err(uncertain());
            }
        }
    }
}
