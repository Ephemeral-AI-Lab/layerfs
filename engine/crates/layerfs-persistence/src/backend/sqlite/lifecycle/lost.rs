//! What a closed Store holds that another file of the same Store does not:
//! what would be lost if that file replaced it (`backup.restore`).
//!
//! Every row a Store keeps names itself: a project, a Branch, a Commit and a
//! Layer have the same identity in each copy. So the file covers the Store
//! when it holds each live project, each live Branch at the Store's own head
//! or at one that has it in its history, each hidden path, and none of the
//! projects and Branches the Store removed. A file that is older, or that
//! went another way since the two were one, misses at least one of them.
//!
//! A removal is a marker until a compaction collects the row; after it the
//! Store no longer names what it removed. Only then, when the Store was
//! compacted since the two were one, a live project or Branch of the file
//! that the Store does not know can be one it removed. Every Commit and every
//! project takes the next `next_history_serial`, so one whose serial the
//! Store has not given out yet is newer. Any other may be either and is
//! counted ([`Lost::ProjectRemoval`], `collected`). A Branch with no Commit of
//! its own has no serial: it is counted when the project's epoch, which a
//! removal of a Branch or of a path advances, says that the Store ever removed
//! something of the project. Compactions are only counted, so a file compacted
//! at least as often as the Store since the two were one passes: what the
//! Store alone removed and collected then comes back unseen, as does a Branch
//! the file went on with since (its new Commit is newer), or one whose name the
//! Store used again and has no Commit on. That is a removal, never work.
//!
//! A Branch is its project and its name, so one removed, collected and made
//! again under the same name is the same Branch to both files. One the file
//! removed and the Store holds is a removal the Store has not seen yet,
//! unless the Store was compacted since and the Branch's head is no Commit made
//! on it: that may be the name used again ([`again`]).
//!
//! A Commit that replaced another by force does not have it in its history,
//! so a file whose Branch was moved that way does not cover it. What the
//! forced Commit displaced is work the file's Branch does not show.
//!
//! Both files are read on their own read-only connections, a page of rows at
//! a time, and what is found is counted past the first few. Where two heads
//! differ, the walk of the file's Branch keeps what it visited until that
//! Branch is done: an entry for each line of Commits merged into it since the
//! Layers it rests on.
use super::super::session::connection::Session;
use super::super::session::transaction::Transaction as Reader;
use crate::backend::seam::{Param, Record};
use crate::history::lineage::ancestry::is_ancestor;
use crate::history::statement::transaction::Transaction;
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::identity::NodeId;
use std::path::Path;

/// Rows one read asks for.
const PAGE: usize = 256;

const STACKS: &str = "SELECT s.layer_stack_id, s.name, s.head_layer_id, \
     EXISTS (SELECT 1 FROM layer_stack_retired r WHERE r.layer_stack_id = s.layer_stack_id), \
     COALESCE((SELECT e.epoch FROM project_epoch e WHERE e.layer_stack_id = s.layer_stack_id), 0) \
     FROM layer_stack s";
const BRANCHES: &str = "SELECT b.branch_id, b.name, COALESCE(b.head_commit_id, b.base_layer_id), \
     EXISTS (SELECT 1 FROM branch_retired r WHERE r.branch_id = b.branch_id) FROM branch b";
const MARKERS: &str = "SELECT path_key, frontier_serial FROM path_removed \
     WHERE layer_stack_id = ?1 AND path_key > ?2 ORDER BY path_key LIMIT ?3";
const MARKER: &str = "SELECT path_key, frontier_serial FROM path_removed \
     WHERE layer_stack_id = ?1 AND path_key = ?2";
/// How many compactions the Store has seen, and the serial it gives next.
const POSITION: &str =
    "SELECT catalog_incarnation, next_history_serial FROM history_meta WHERE id = 1";
const GENESIS_SERIAL: &str =
    "SELECT history_serial FROM layer WHERE layer_stack_id = ?1 AND parent_layer_id IS NULL";
/// Whether a Commit was made on the Branch itself.
const MADE_ON: &str = "SELECT 1 FROM \"commit\" WHERE commit_id = ?1 AND branch_id = ?2";
const NODE_SERIAL: &str = "SELECT history_serial FROM \"commit\" WHERE commit_id = ?1 \
     UNION ALL SELECT history_serial FROM layer WHERE layer_id = ?1";

/// One thing a Store holds that a file of it does not.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Lost {
    /// A project the file does not hold.
    Project {
        /// Its name.
        project: String,
    },
    /// A Branch the file does not hold.
    Branch {
        /// Its project.
        project: String,
        /// Its name.
        branch: String,
    },
    /// The file holds the Branch, at a head without the Store's in its
    /// history. `main` stands for the project's published line too.
    Commits {
        /// The Branch's project.
        project: String,
        /// The Branch.
        branch: String,
    },
    /// The Store removed this project, and the file still holds it.
    ProjectRemoval {
        /// Its name.
        project: String,
        /// The Store was compacted and names it no longer: it may as well be
        /// one the Store never had.
        collected: bool,
    },
    /// The Store removed this Branch, and the file still holds it.
    BranchRemoval {
        /// Its project.
        project: String,
        /// Its name.
        branch: String,
        /// As a project's.
        collected: bool,
    },
    /// Paths the project hides, which the file still shows.
    HiddenPaths {
        /// The project.
        project: String,
        /// How many.
        count: u64,
    },
}

/// What [`lost`] found: the first few, and how many there are.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Losses {
    /// The first ones found, project by project.
    pub first: Vec<Lost>,
    /// All of them.
    pub count: u64,
}

impl Losses {
    /// How many [`Losses::first`] names at most.
    pub const NAMED: usize = 5;

    fn add(&mut self, lost: Lost) {
        if self.first.len() < Self::NAMED {
            self.first.push(lost);
        }
        self.count += 1;
    }
}

struct Stack {
    id: Vec<u8>,
    name: String,
    head: NodeId,
    retired: bool,
    epoch: i64,
}

impl Stack {
    fn row(row: &Record) -> HistoryResult<Self> {
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            head: NodeId::from_slice(&row.get::<Vec<u8>>(2)?)?,
            retired: row.get::<i64>(3)? != 0,
            epoch: row.get(4)?,
        })
    }

    fn by_id(tx: &Reader<'_>, id: &[u8]) -> HistoryResult<Option<Self>> {
        let sql = format!("{STACKS} WHERE s.layer_stack_id = ?1");
        one(tx, &sql, id)?.as_ref().map(Self::row).transpose()
    }
}

struct Branch {
    id: Vec<u8>,
    name: String,
    /// The head Commit, or the base Layer of a Branch without one.
    head: NodeId,
    retired: bool,
}

impl Branch {
    fn row(row: &Record) -> HistoryResult<Self> {
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            head: NodeId::from_slice(&row.get::<Vec<u8>>(2)?)?,
            retired: row.get::<i64>(3)? != 0,
        })
    }

    fn by_id(tx: &Reader<'_>, id: &[u8]) -> HistoryResult<Option<Self>> {
        let sql = format!("{BRANCHES} WHERE b.branch_id = ?1");
        one(tx, &sql, id)?.as_ref().map(Self::row).transpose()
    }
}

/// The row `sql` finds for `key`, if any.
fn one(tx: &Reader<'_>, sql: &str, key: &[u8]) -> HistoryResult<Option<Record>> {
    Ok(tx.query(sql, vec![Param::Bytes(key.to_vec())])?.pop())
}

/// The serial `sql` finds for `key`, if any.
fn serial(tx: &Reader<'_>, sql: &str, key: &[u8]) -> HistoryResult<Option<i64>> {
    let row = one(tx, sql, key)?;
    Ok(row.map(|row| row.get(0)).transpose()?)
}

/// Hands every row of `sql` to `each`, a page at a time. The statement takes
/// `scope`, if any, the last key read and the page's size, and answers its
/// rows in the order of their first column, the key.
fn pages(
    tx: &Reader<'_>,
    sql: &str,
    scope: Option<&[u8]>,
    mut each: impl FnMut(&Record) -> HistoryResult<()>,
) -> HistoryResult<()> {
    let mut after = Vec::new();
    loop {
        let mut params: Vec<_> = scope
            .map(|id| Param::Bytes(id.to_vec()))
            .into_iter()
            .collect();
        params.push(Param::Bytes(after));
        params.push(Param::I64(PAGE as i64));
        let rows = tx.query(sql, params)?;
        for row in &rows {
            each(row)?;
        }
        match rows.last() {
            Some(last) if rows.len() == PAGE => after = last.get(0)?,
            _ => return Ok(()),
        }
    }
}

fn stacks(tx: &Reader<'_>, mut each: impl FnMut(Stack) -> HistoryResult<()>) -> HistoryResult<()> {
    let sql = format!("{STACKS} WHERE s.layer_stack_id > ?1 ORDER BY s.layer_stack_id LIMIT ?2");
    pages(tx, &sql, None, |row| each(Stack::row(row)?))
}

fn branches(
    tx: &Reader<'_>,
    stack: &Stack,
    mut each: impl FnMut(Branch) -> HistoryResult<()>,
) -> HistoryResult<()> {
    let sql = format!(
        "{BRANCHES} WHERE b.layer_stack_id = ?1 AND b.branch_id > ?2 ORDER BY b.branch_id LIMIT ?3"
    );
    pages(tx, &sql, Some(&stack.id), |row| each(Branch::row(row)?))
}

/// Whether `head` of the file is `node` or has it in its history.
fn holds(file: &Reader<'_>, head: NodeId, node: NodeId) -> HistoryResult<bool> {
    match is_ancestor(&Transaction::new(file), node, head) {
        // the file never had it
        Err(HistoryError::Missing(_)) => Ok(false),
        answer => answer,
    }
}

/// What the Store file `store` holds that `file`, another file of the same
/// Store, does not. Neither is written, and neither keeps a sidecar when no
/// one else has it open.
pub fn lost(store: &Path, file: &Path) -> HistoryResult<Losses> {
    let store = Session::connect_diagnostic(store, false)?;
    let file = Session::connect_diagnostic(file, false)?;
    store.run(false, |store| file.run(false, |file| compare(store, file)))
}

fn compare(store: &Reader<'_>, file: &Reader<'_>) -> HistoryResult<Losses> {
    let mut found = Losses::default();
    let compacted = position(store)?.0 > position(file)?.0;
    stacks(store, |here| {
        let there = Stack::by_id(file, &here.id)?;
        let project = || here.name.clone();
        match there {
            Some(there) if here.retired => {
                if !there.retired {
                    found.add(Lost::ProjectRemoval {
                        project: project(),
                        collected: false,
                    });
                }
                Ok(())
            }
            None if here.retired => Ok(()),
            None => {
                found.add(Lost::Project { project: project() });
                Ok(())
            }
            Some(there) => in_project(store, file, &here, &there, compacted, &mut found),
        }
    })?;
    if found.count == 0 && compacted {
        came_back(store, file, &mut found)?;
    }
    Ok(found)
}

/// What the Store's live project `here` holds that the file's does not.
fn in_project(
    store: &Reader<'_>,
    file: &Reader<'_>,
    here: &Stack,
    there: &Stack,
    compacted: bool,
    found: &mut Losses,
) -> HistoryResult<()> {
    let published = holds(file, there.head, here.head)?;
    if !published {
        found.add(Lost::Commits {
            project: here.name.clone(),
            branch: "main".to_owned(),
        });
    }
    branches(store, here, |mine| {
        let theirs = Branch::by_id(file, &mine.id)?;
        let (project, branch) = (here.name.clone(), mine.name);
        match theirs {
            Some(theirs) if mine.retired => {
                if !theirs.retired {
                    found.add(Lost::BranchRemoval {
                        project,
                        branch,
                        collected: false,
                    });
                }
            }
            None if mine.retired => {}
            None => found.add(Lost::Branch { project, branch }),
            Some(theirs) if theirs.retired && compacted && again(store, &mine.id, mine.head)? => {
                found.add(Lost::Branch { project, branch });
            }
            Some(theirs) => {
                // the published line has said so already
                let said = branch == "main" && !published;
                if !said && !holds(file, theirs.head, mine.head)? {
                    found.add(Lost::Commits { project, branch });
                }
            }
        }
        Ok(())
    })?;
    let mut shown = 0;
    pages(store, MARKERS, Some(&here.id), |row| {
        let (key, frontier) = (row.get::<Vec<u8>>(0)?, row.get::<i64>(1)?);
        let params = vec![Param::Bytes(here.id.clone()), Param::Bytes(key)];
        let hidden = match file.query(MARKER, params)?.first() {
            Some(row) => row.get::<i64>(1)? >= frontier,
            None => false,
        };
        shown += u64::from(!hidden);
        Ok(())
    })?;
    if shown > 0 {
        found.add(Lost::HiddenPaths {
            project: here.name.clone(),
            count: shown,
        });
    }
    Ok(())
}

/// Whether the Store's Branch `id`, at `head`, may be a name used again after a
/// compaction collected its first Branch: no Commit made on it says that it
/// is the one the file knew. A new Commit of its own is not in the file.
fn again(store: &Reader<'_>, id: &[u8], head: NodeId) -> HistoryResult<bool> {
    let params = vec![
        Param::Bytes(head.as_slice().to_vec()),
        Param::Bytes(id.to_vec()),
    ];
    Ok(store.query(MADE_ON, params)?.is_empty())
}

/// `(compactions seen, next serial)` of a Store file.
fn position(tx: &Reader<'_>) -> HistoryResult<(i64, i64)> {
    let rows = tx.query(POSITION, vec![])?;
    let row = rows
        .first()
        .ok_or(HistoryError::Integrity("history position"))?;
    Ok((row.get(0)?, row.get(1)?))
}

/// The file's live projects and Branches that the Store may have removed and,
/// since a compaction the file has not seen, no longer names. The file holds
/// all else the Store has: in one that does not, a low serial says only that
/// the two went separate ways.
fn came_back(store: &Reader<'_>, file: &Reader<'_>, found: &mut Losses) -> HistoryResult<()> {
    let next = position(store)?.1;
    let given_out = |made: Option<i64>| made.is_none_or(|made| made < next);
    stacks(file, |there| {
        if there.retired {
            return Ok(());
        }
        let Some(here) = Stack::by_id(store, &there.id)? else {
            if given_out(serial(file, GENESIS_SERIAL, &there.id)?) {
                found.add(Lost::ProjectRemoval {
                    project: there.name,
                    collected: true,
                });
            }
            return Ok(());
        };
        branches(file, &there, |theirs| {
            if theirs.retired || Branch::by_id(store, &theirs.id)?.is_some() {
                return Ok(());
            }
            let head = theirs.head.as_slice();
            let removed = match serial(store, NODE_SERIAL, head)? {
                Some(_) => here.epoch > 0,
                None => given_out(serial(file, NODE_SERIAL, head)?),
            };
            if removed {
                found.add(Lost::BranchRemoval {
                    project: here.name.clone(),
                    branch: theirs.name,
                    collected: true,
                });
            }
            Ok(())
        })
    })
}
