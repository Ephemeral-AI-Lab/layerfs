#[path = "../../core/crates/layerfs-content/tests/support/filesystem.rs"]
mod fs;
use layerfs_content::{
    filesystem::{tree::entries::TreeTable, DirectoryUpdate, InodeUpdate, PathName},
    object::inode_leaf::InodeKind,
};
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use std::cell::Cell;
use std::{sync::Barrier, time::Instant};

// Count one separate checked wave after measuring the ordinary reader.
struct Count<'a> {
    store: &'a fs::TreeStore,
    calls: Cell<usize>,
    ids: Cell<usize>,
    bytes: Cell<usize>,
}

impl AuthenticatedObjects for Count<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let rows = self.store.read_canonical_batch(ids)?;
        self.calls.set(self.calls.get() + 1);
        self.ids.set(self.ids.get() + ids.len());
        self.bytes
            .set(self.bytes.get() + rows.iter().map(Vec::len).sum::<usize>());
        Ok(rows)
    }
}

fn fixture(n: usize) -> fs::Session {
    let mut s = fs::Session::new(1).unwrap();
    let mut names = Vec::with_capacity(n);
    let mut inodes = Vec::with_capacity(n);

    for i in 0..n {
        let serial = s.allocate();
        names.push((
            PathName::new(&format!("long-common-component-{i:06}")).unwrap(),
            Some(serial),
        ));
        inodes.push(InodeUpdate {
            serial,
            value: fs::value(
                InodeKind::RegularFile,
                fs::synthetic("bytes"),
                fs::synthetic("meta"),
            ),
        });
    }
    {
        use layerfs_content::filesystem::{
            construction::reference_count::backing::FileBacking, update_filesystem,
            FilesystemInput, FilesystemRootId,
        };
        let dir = fs::TempDir::new("lookup");
        let mut backing = FileBacking::new(dir.path());
        let input = FilesystemInput {
            base: Some(FilesystemRootId(s.root)),
            scope: s.scope,
            root_serial: 1,
            directories: &[DirectoryUpdate {
                parent: 1,
                changes: names,
            }],
            inodes: &inodes,
            new_inodes: &s.allocated[1..], // the root already exists
            resources: Default::default(),
        };
        let result = fs::with_objects(&mut s.store, |objects| {
            update_filesystem(objects, &input, Some(&mut backing))
        })
        .unwrap();
        s.value = result.value;
        s.root = result.root.0;
    }
    s
}

fn main() {
    let mut args = std::env::args()
        .skip(1)
        .map(|v| v.parse::<usize>().unwrap());
    let n = args.next().unwrap();
    let clients = args.next().unwrap();
    let waves = args.next().unwrap_or(32);
    assert!(matches!(waves, 32 | 640) && args.next().is_none());
    let s = fixture(n);
    let (q, expected): (Vec<_>, Vec<_>) = (0..1024)
        .map(|j| {
            let parent = if j % 13 == 0 { n as u64 + 7 } else { 1 };
            let i = if j % 11 == 0 { n + 1 } else { (j * 7907) % n };
            (
                (
                    parent,
                    PathName::new(&format!("long-common-component-{i:06}")).unwrap(),
                ),
                (i < n && parent == 1).then_some(i as u64 + 2),
            )
        })
        .unzip();
    let ready = Barrier::new(clients + 1);
    let go = Barrier::new(clients + 1);
    let mut samples = std::thread::scope(|scope| {
        let mut handles = vec![];
        for _ in 0..clients {
            handles.push(scope.spawn(|| {
                let tree = TreeTable::from_root(s.value);
                let mut times = Vec::with_capacity(waves);
                ready.wait();
                go.wait();
                for _ in 0..waves {
                    let now = Instant::now();
                    let found = tree.lookups(&s.store, &q).unwrap();
                    times.push(now.elapsed().as_micros());
                    assert_eq!(found, expected);
                }
                times
            }));
        }
        ready.wait();
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
        let start = Instant::now();
        go.wait();
        let v: Vec<_> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let us = start.elapsed().as_micros();
        let memory = std::fs::read_to_string("/proc/self/status").unwrap();
        let m = |s: &str| {
            memory
                .lines()
                .find(|l| l.starts_with(s))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_string()
        };
        print!("{:?} {} {} {} ", s.root, us, m("VmHWM:"), m("VmRSS:"));
        v
    });
    let counts = Count {
        store: &s.store,
        calls: Cell::new(0),
        ids: Cell::new(0),
        bytes: Cell::new(0),
    };
    assert_eq!(
        TreeTable::from_root(s.value).lookups(&counts, &q).unwrap(),
        expected
    );
    print!(
        "{} {} {} ",
        counts.calls.get(),
        counts.ids.get(),
        counts.bytes.get()
    );
    // Preserve worker-major order. No instrumentation inside the timed loop.
    if waves == 640 {
        for us in samples {
            print!("{us} ");
        }
        println!();
        return;
    }
    samples.sort_unstable();
    println!(
        "{} {} {}",
        samples[(samples.len() - 1) / 2],
        samples[(samples.len() * 95 - 1) / 100],
        samples[(samples.len() * 99 - 1) / 100]
    );
}
