use layerfs_os::process::groups::{end_groups, Stoppable};
use nix::sys::signal::Signal;
use std::cell::Cell;
use std::{io, time::Instant};

struct Resistant<'a> {
    terms: &'a Cell<usize>,
    killed: Cell<bool>,
}

impl Stoppable for Resistant<'_> {
    fn running(&self) -> io::Result<bool> {
        Ok(!self.killed.get())
    }

    fn signal(&self, signal: Signal) -> io::Result<()> {
        assert_eq!(signal, Signal::SIGTERM);
        self.terms.set(self.terms.get() + 1);
        Ok(())
    }

    fn kill(&self) -> io::Result<()> {
        assert_eq!(
            self.terms.get(),
            32,
            "all groups must receive TERM before escalation"
        );
        assert!(!self.killed.replace(true));
        Ok(())
    }

    fn release(&self) {
        assert!(self.killed.get());
    }
}

#[test]
fn one_grace_for_all_resistant_commands_even_when_the_deadline_has_elapsed() {
    let terms = Cell::new(0);
    let commands: Vec<_> = (0..32)
        .map(|_| Resistant {
            terms: &terms,
            killed: Cell::new(false),
        })
        .collect();
    let targets = commands
        .iter()
        .map(|group| group as &dyn Stoppable)
        .collect();
    end_groups(targets, Instant::now()).unwrap();
    assert!(commands.iter().all(|command| command.killed.get()));
    // A later cleanup may still find the marked records. Only groups
    // that still run need signals. Resistant::kill also rejects a repeat.
    let targets = commands
        .iter()
        .map(|group| group as &dyn Stoppable)
        .collect();
    end_groups(targets, Instant::now()).unwrap();
    assert_eq!(terms.get(), 32);
}
