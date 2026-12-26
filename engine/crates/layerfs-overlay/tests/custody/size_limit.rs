//! A write refused by the file size limit of the process (`RLIMIT_FSIZE`)
//! while the device has room. SQLite reports it as it reports a quota and a
//! failing disk: an I/O error, not a full disk. What such a write left behind
//! is not known, so the engine closes itself, whether the job wrote one row,
//! which is a transaction of its own, or several between BEGIN and COMMIT.
use crate::support::fixture::Temp;
use layerfs_overlay::*;

/// Names the rows of each job to the child process.
const CHILD: &str = "LAYERFS_OVERLAY_SIZE_LIMIT_CHILD";

fn row(serial: u64) -> Inode {
    Inode {
        serial,
        kind: InodeKind::File,
        mode: 0o644,
        mtime_seconds: 1,
        mtime_nanoseconds: 2,
        nlink: 1,
        size: 0,
        inherited_cutoff: 0,
        born: 1,
        entries: 0,
        subdirs: 0,
    }
}
/// The child of [`a_write_past_the_file_size_limit_closes_the_engine`]: it
/// writes jobs of so many rows until one is refused.
#[test]
fn size_limit_child() {
    let Ok(rows) = std::env::var(CHILD) else {
        return;
    };
    let rows: u64 = rows.parse().unwrap();
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([9; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut next = 2;
    let refused = loop {
        let changes = Changes {
            inodes: (next..next + rows).map(row).collect(),
            ..Changes::default()
        };
        match db.apply(source, &changes) {
            Ok(publication) => db.reply_attempted(publication).unwrap(),
            Err(refused) => break refused,
        }
        next += rows;
    };
    let begun = db.diagnostics().statements[StatementKind::Begin as usize].attempts;
    assert_eq!(begun == 0, rows == 1, "one row is written without a BEGIN");
    assert!(
        matches!(refused, OverlayError::Uncertain { .. }) && !refused.is_no_space(),
        "{refused:?}"
    );
    assert!(db.quarantined());
    assert!(db.concurrent_view().is_none());
    println!("REFUSED at row {next}");
}
#[test]
fn a_write_past_the_file_size_limit_closes_the_engine() {
    for rows in ["1", "2"] {
        // `ulimit -f` counts blocks of 512 bytes: the file ends at 64 pages.
        // An ignored SIGXFSZ stays ignored after exec: the write is refused
        // with EFBIG and the child lives.
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("ulimit -f 512 && trap '' XFSZ && exec \"$0\" \"$@\"")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "size_limit::size_limit_child", "--nocapture"])
            .env(CHILD, rows)
            .output()
            .unwrap();
        let output = [child.stdout, child.stderr].concat();
        let output = String::from_utf8_lossy(&output);
        assert!(
            child.status.success() && output.contains("REFUSED at row"),
            "jobs of {rows} rows: {output}"
        );
    }
}
