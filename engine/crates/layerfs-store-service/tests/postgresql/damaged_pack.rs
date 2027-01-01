//! A file whose record, row or pack is lost or damaged costs no other file of
//! its folder its read, whichever way a Workspace reads the folder, and its own
//! read says what is wrong each time (layerfs-project#461).
//! A SQLite Store always; a PostgreSQL one with `LAYERFS_TEST_POSTGRES_URL`.
use crate::adversary::{self, Kind, TestStore, Verdict};
use layerfs_content::{filesystem::PathName, ContentError, ObjectId};
use layerfs_storage::port::ObjectKey;
use layerfs_store_service::store::BoundWorkspace;
use layerfs_vfs::{Need, VisitFacts};

const FILES: usize = 40;
const READS: &str = "";
const ROW_GONE: &str = "MissingObject";
const IO: &str = "storage I/O failure";
const INTEGRITY: &str = "storage integrity";

/// What is lost of the pack ?1 that the file's object ?2 is in, how its own
/// read then fails, and the statement, for either Store.
struct Loss {
    what: &'static str,
    fails: [&'static str; 2],
    sqlite: &'static str,
    postgres: &'static str,
}
const LOSSES: [Loss; 9] = [
    Loss {
        what: "the pack's row",
        fails: [ROW_GONE, IO],
        sqlite: "DELETE FROM pack WHERE pack_id=?1 AND ?2=?2",
        postgres: "DELETE FROM pack WHERE pack_id=$1 AND $2::bytea=$2",
    },
    Loss {
        what: "the pack's magic",
        fails: [IO, INTEGRITY],
        sqlite: "UPDATE pack SET body=CAST(zeroblob(1)||substr(body,2) AS BLOB) \
                 WHERE pack_id=?1 AND ?2=?2",
        postgres: "UPDATE pack SET body=set_byte(body,0,0) WHERE pack_id=$1 AND $2::bytea=$2",
    },
    Loss {
        what: "the pack's directory",
        fails: [INTEGRITY, INTEGRITY],
        sqlite: "UPDATE pack SET body=CAST(substr(body,1,33)||x'ffff'||substr(body,36) AS BLOB) \
                 WHERE pack_id=?1 AND ?2=?2",
        postgres: "UPDATE pack SET body=set_byte(set_byte(body,33,255),34,255) \
                   WHERE pack_id=$1 AND $2::bytea=$2",
    },
    Loss {
        what: "a byte of the record",
        fails: [INTEGRITY, INTEGRITY],
        sqlite: "UPDATE pack SET body=CAST(substr(body,1,length(body)-9)||x'00'||\
                 substr(body,length(body)-7) AS BLOB) WHERE pack_id=?1 AND ?2=?2",
        postgres: "UPDATE pack SET body=set_byte(body,octet_length(body)-9,0) \
                   WHERE pack_id=$1 AND $2::bytea=$2",
    },
    Loss {
        what: "half of the pack",
        fails: [IO, IO],
        sqlite: "UPDATE pack SET body=CAST(substr(body,1,length(body)/2) AS BLOB) \
                 WHERE pack_id=?1 AND ?2=?2",
        postgres: "UPDATE pack SET body=substring(body FOR octet_length(body)/2) \
                   WHERE pack_id=$1 AND $2::bytea=$2",
    },
    Loss {
        what: "the row's group",
        fails: [INTEGRITY, INTEGRITY],
        sqlite: "UPDATE object_location SET group_number=group_number+1 \
                 WHERE ?1=?1 AND object_id=?2",
        postgres: "UPDATE object_location SET group_number=group_number+1 \
                   WHERE $1::bigint=$1 AND object_id=$2",
    },
    Loss {
        what: "the row's record",
        fails: [INTEGRITY, INTEGRITY],
        sqlite: "UPDATE object_location SET record_number=record_number+1 \
                 WHERE ?1=?1 AND object_id=?2",
        postgres: "UPDATE object_location SET record_number=record_number+1 \
                   WHERE $1::bigint=$1 AND object_id=$2",
    },
    Loss {
        what: "the row's length",
        fails: [INTEGRITY, INTEGRITY],
        sqlite: "UPDATE object_location SET canonical_length=canonical_length+1 \
                 WHERE ?1=?1 AND object_id=?2",
        postgres: "UPDATE object_location SET canonical_length=canonical_length+1 \
                   WHERE $1::bigint=$1 AND object_id=$2",
    },
    // The record says what it is: the file is read.
    Loss {
        what: "the row's role",
        fails: [READS, READS],
        sqlite: "UPDATE object_location SET role=2 WHERE ?1=?1 AND object_id=?2",
        postgres: "UPDATE object_location SET role=2 WHERE $1::bigint=$1 AND object_id=$2",
    },
];

const NEW: &[u8] = b"the newest file, alone in its pack\n";

fn content(n: usize) -> Vec<u8> {
    format!("file {n:03} of a folder whose newest file is lost\n").into_bytes()
}
fn name(name: &str) -> PathName {
    PathName::new(name).unwrap()
}

/// Reads a file of the folder as one request of a mount does: an operation of
/// its own, over the Workspace's reader. Its object too.
fn read(workspace: &BoundWorkspace, file: &str) -> (Result<Vec<u8>, ContentError>, ObjectId) {
    let operation = workspace.operation().unwrap();
    let base = operation.workspace().base().unwrap();
    let root = base.root().root_inode().serial();
    let dir = base.child(root, &name("small")).unwrap().serial;
    (VisitFacts::default().supply(&base, &[Need::Name(dir, name("f000"))], None)).unwrap();
    let found = base.child(dir, &name(file)).unwrap();
    let mut out = Vec::new();
    let read = (base.plan_read(found.serial, 0, 4096)).and_then(|plan| plan.emit(&mut out));
    (read.map(|_| out), found.value.content_root)
}

/// Runs the loss behind the Store's guards, as damage does, and lets the pack's
/// digest agree with its bytes.
fn lose(store: &TestStore, loss: &Loss, id: ObjectId) {
    let id = id.as_bytes().to_vec();
    if store.kind == Kind::Postgres {
        let mut admin = store.admin();
        let checks =
            "SELECT format('ALTER TABLE %s DROP CONSTRAINT %I', conrelid::regclass, conname) \
                      FROM pg_constraint WHERE contype='c' \
                      AND conrelid IN ('pack'::regclass,'object_location'::regclass)";
        for check in admin.query(checks, &[]).unwrap() {
            admin.batch_execute(check.get(0)).unwrap();
        }
        let guards = "ALTER TABLE pack DISABLE TRIGGER ALL; \
                      ALTER TABLE object_location DISABLE TRIGGER ALL";
        admin.batch_execute(guards).unwrap();
        let pack = "SELECT pack_id FROM object_location WHERE object_id=$1";
        let pack: i64 = admin.query_one(pack, &[&id]).unwrap().get(0);
        assert_eq!(admin.execute(loss.postgres, &[&pack, &id]).unwrap(), 1);
        let body = "SELECT body FROM pack WHERE pack_id=$1";
        if let Some(row) = admin.query_opt(body, &[&pack]).unwrap() {
            let digest = ObjectKey::for_bytes(&row.get::<_, Vec<u8>>(0));
            let digest = digest.as_bytes().to_vec();
            let agree = "UPDATE pack SET digest=$2 WHERE pack_id=$1";
            admin.execute(agree, &[&pack, &digest]).unwrap();
        }
        return;
    }
    let db = rusqlite::Connection::open(store.dir.join("store.sqlite")).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON; BEGIN;")
        .unwrap();
    let guards: Vec<(String, String)> = db
        .prepare("SELECT name, sql FROM sqlite_schema WHERE type='trigger'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (name, _) in &guards {
        let drop = format!("DROP TRIGGER \"{name}\"");
        db.execute_batch(&drop).unwrap();
    }
    let pack = "SELECT pack_id FROM object_location WHERE object_id=?1";
    let pack: i64 = db.query_row(pack, [&id], |row| row.get(0)).unwrap();
    let changed = db.execute(loss.sqlite, rusqlite::params![pack, id]);
    assert_eq!(changed.unwrap(), 1, "{}", loss.what);
    let body = "SELECT body FROM pack WHERE pack_id=?1";
    if let Ok(body) = db.query_row(body, [pack], |row| row.get::<_, Vec<u8>>(0)) {
        let digest = ObjectKey::for_bytes(&body).as_bytes().to_vec();
        let agree = "UPDATE pack SET digest=?1 WHERE pack_id=?2";
        db.execute(agree, rusqlite::params![digest, pack]).unwrap();
    }
    for (_, guard) in &guards {
        db.execute_batch(guard).unwrap();
    }
    db.execute_batch("COMMIT").unwrap();
}

fn fails_alone(store: TestStore, loss: &Loss, wrong: &mut Vec<String>) {
    let branch = store.fork("work");
    let service = store.open();
    let workspace = service.bind(branch);
    adversary::write(&workspace, "/small/new", NEW);
    let committed = adversary::verdict(&adversary::commit(&workspace));
    assert!(matches!(committed, Verdict::Committed(_)), "{committed:?}");
    service.unmount(workspace);
    let workspace = service.bind(branch);
    let new = read(&workspace, "new").1;
    service.unmount(workspace);
    service.stop();
    lose(&store, loss, new);
    for backwards in [false, true] {
        let what = format!("{:?}, {}, backwards {backwards}", store.kind, loss.what);
        let service = store.open();
        let workspace = service.bind(branch);
        let mut order: Vec<Option<usize>> = (0..FILES).map(Some).chain([None, None]).collect();
        if backwards {
            order.reverse();
        }
        let before = service.service.store.work().object_batches;
        for file in order {
            let Some(n) = file else {
                let refused = read(&workspace, "new").0;
                let fails = loss.fails[usize::from(store.kind == Kind::Postgres)];
                let as_said = match &refused {
                    Ok(read) => fails == READS && read == NEW,
                    Err(error) => fails != READS && format!("{error:?}").contains(fails),
                };
                if !as_said {
                    wrong.push(format!("{what}: the damaged file {refused:?}"));
                }
                continue;
            };
            let found = read(&workspace, &format!("f{n:03}")).0;
            if found != Ok(content(n)) {
                wrong.push(format!("{what}: f{n:03} {found:?}"));
            }
        }
        let batches = service.service.store.work().object_batches - before;
        println!("DAMAGED {what}: {batches} demands");
        service.unmount(workspace);
        service.stop();
    }
}

#[test]
fn a_damaged_file_fails_alone_whichever_way_its_folder_is_read() {
    let files: Vec<_> = (0..FILES)
        .map(|n| (format!("/small/f{n:03}"), content(n)))
        .collect();
    let seed: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), &b[..])).collect();
    let mut wrong = Vec::new();
    for (at, loss) in LOSSES.iter().enumerate() {
        for store in TestStore::both(&format!("loss{at}"), &seed) {
            fails_alone(store, loss, &mut wrong);
        }
    }
    let some = &wrong[..wrong.len().min(24)];
    assert!(wrong.is_empty(), "{} wrong, {some:#?}", wrong.len());
}
