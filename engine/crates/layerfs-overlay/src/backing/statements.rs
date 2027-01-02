//! Fixed statement templates shared by ordinary jobs and plan diagnostics.

/// The `LIMIT` of every statement that reads one owner window: [`crate::PAGE_ROWS`].
macro_rules! page_limit {
    () => {
        "1024"
    };
}
const _: () = assert!(crate::PAGE_ROWS == 1024, "page_limit! must equal PAGE_ROWS");
/// The `LIMIT` of every operation-record key or entry page: [`crate::RECORD_ROWS`].
macro_rules! record_limit {
    () => {
        "64"
    };
}
const _: () = assert!(
    crate::RECORD_ROWS == 64,
    "record_limit! must equal RECORD_ROWS"
);
/// The latest local row of one serial, with the generation that holds it and
/// its payload-layer columns: a job that publishes the serial reads no layer
/// row again.
pub(crate) const INODE_LOOKUP: &str =
    "SELECT inode,kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,inherited_cutoff,born,entries,generation,epoch,height,referenced,sequence
    FROM fs_inode WHERE inode=?1 AND generation<=?2 AND generation>?3 ORDER BY generation DESC LIMIT 1";
/// The same row when the view is one generation: its key is known whole, so it
/// is one seek without an order, and the serial and the generation are not read
/// back.
pub(crate) const INODE_ROW: &str = "SELECT kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,
    inherited_cutoff,born,epoch,height,referenced,sequence,entries
    FROM fs_inode WHERE inode=?1 AND generation=?2";
pub(crate) const INODE_CAPTURE: &str =
    concat!(
    "SELECT inode,kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,inherited_cutoff,born,entries,
    lower_mode
    FROM fs_inode INDEXED BY fs_inode_capture WHERE generation=?1 AND inode>?2 ORDER BY inode LIMIT ",
    page_limit!()
);
/// The same inodes, at most ?3 of them. The limit is an expression here and in
/// the two below: for a bare parameter SQLite plans the statement again each
/// time that it is bound.
pub(crate) const SEALED_INODES: &str =
    "SELECT inode,kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,inherited_cutoff,born,entries
    FROM fs_inode INDEXED BY fs_inode_capture WHERE generation=?1 AND inode>?2 ORDER BY inode LIMIT ?3+0";
/// The last row at or before cell ?4 in its slot, which starts at ?3. A row
/// of one cell at ?4 returns its mask, and its bytes when it has one or ends
/// before byte ?5 of the cell; any other row only its shape, so a wide row is
/// never loaded to learn that it is there.
pub(crate) const CELL_COVER: &str = "SELECT rowid,cell_offset,epoch,length(data),
    CASE WHEN cell_offset=?4 AND length(data)<=4096
    AND (length(data)<?5 OR validity IS NOT NULL) THEN data END,
    CASE WHEN cell_offset=?4 THEN validity END FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<=?4
    ORDER BY cell_offset DESC LIMIT 1";
/// Shapes of the rows whose first cell lies in [?3, ?4); no bytes are loaded.
pub(crate) const CELL_SHAPES: &str =
    "SELECT rowid,cell_offset,epoch,length(data),length(validity) FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?4
    ORDER BY cell_offset";
pub(crate) const CELL_PUT: &str =
    "INSERT INTO fs_data(inode,generation,cell_offset,epoch,data,validity) VALUES(?1,?2,?3,?4,?5,?6)
    ON CONFLICT(inode,generation,cell_offset) DO UPDATE SET epoch=excluded.epoch,
    data=excluded.data,validity=excluded.validity";
/// A new row in cells that hold none.
pub(crate) const RUN_INSERT: &str =
    "INSERT INTO fs_data(inode,generation,cell_offset,epoch,data) VALUES(?1,?2,?3,?4,?5)";
/// Most new rows one [`cell_puts`] statement writes: the
/// slots one write window can touch.
pub(crate) const CELL_PUT_ROWS: usize = crate::WRITE_WINDOW / crate::RUN_BYTES + 1;
/// [`CELL_PUT`] for `rows` rows of one layer in one statement, 2 to
/// [`CELL_PUT_ROWS`]: ?1 inode, ?2 generation, ?3 epoch, then each row's
/// offset and bytes, with no validity mask. One fixed text per row count,
/// built once.
pub(crate) fn cell_puts(rows: usize) -> &'static str {
    static TEXTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let texts = TEXTS.get_or_init(|| {
        (0..=CELL_PUT_ROWS)
            .map(|rows| {
                let values: Vec<String> = (0..rows)
                    .map(|row| format!("(?1,?2,?{},?3,?{},NULL)", 4 + 2 * row, 5 + 2 * row))
                    .collect();
                format!(
                    "INSERT INTO fs_data(inode,generation,cell_offset,epoch,data,validity) VALUES{}
    ON CONFLICT(inode,generation,cell_offset) DO UPDATE SET epoch=excluded.epoch,
    data=excluded.data,validity=excluded.validity",
                    values.join(",")
                )
            })
            .collect()
    });
    &texts[rows]
}
/// The bytes ?3 in place of a row's, dense and with the stamp ?2. A record of
/// the same size is written over the old one, page by page.
pub(crate) const ROW_RENEW: &str =
    "UPDATE fs_data SET epoch=?2,data=?3,validity=NULL WHERE rowid=?1";
/// Appends ?5 to the dense row of one cell that ends at byte ?4 of the cell.
/// No row changes when the cell holds another row, a masked one or none.
/// `||` yields text of the same bytes; the column holds a blob.
pub(crate) const CELL_EXTEND: &str = "UPDATE fs_data SET data=CAST(data||?5 AS BLOB)
    WHERE inode=?1 AND generation=?2 AND cell_offset=?3 AND length(data)=?4 AND validity IS NULL";
pub(crate) const CELL_DROP: &str =
    "DELETE FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset=?3";
pub(crate) const CELLS_DROP: &str = "DELETE FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?4";
/// The stored bytes of a layer's rows at or above ?3: one row more than a
/// page of cells, so a full answer says that a page does not hold them.
pub(crate) const ROWS_ABOVE: &str = "SELECT length(data)+ifnull(length(validity),0) FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 ORDER BY cell_offset LIMIT 15";
pub(crate) const ROWS_ABOVE_DROP: &str =
    "DELETE FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset>=?3";
/// Leaves one zero byte of a layer's first cell, if it has a row of it.
pub(crate) const CELL_EMPTY: &str = "UPDATE fs_data SET data=X'00',validity=NULL
    WHERE inode=?1 AND generation=?2 AND cell_offset=0";
pub(crate) const ROW_DROP: &str = "DELETE FROM fs_data WHERE rowid=?1";
/// Cuts a dense row to its first ?2 bytes.
pub(crate) const ROW_KEEP: &str = "UPDATE fs_data SET data=substr(data,1,?2) WHERE rowid=?1";
pub(crate) const ROW_MOVE: &str = "UPDATE fs_data SET generation=?2,epoch=?3 WHERE rowid=?1";
/// ?3 bytes of a row from its byte ?2, counted from one.
pub(crate) const ROW_SLICE: &str = "SELECT substr(data,?2,?3) FROM fs_data WHERE rowid=?1";
/// Rows that hold a byte of [?5, ?4): a row can start as early as its slot,
/// ?3, and one that ends at or before ?5 is passed over without its bytes.
pub(crate) const CELL_RANGE: &str = "SELECT cell_offset,epoch,data,validity FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?4
    AND cell_offset+length(data)>?5 ORDER BY cell_offset";
/// The rows from ?3 on that reach past cell ?5, in order. The LIMIT is
/// `captured::runs::JOB_ROWS`, kept equal by hand as `PIECE_WINDOW`'s is.
pub(crate) const CAPTURED_CELL_METADATA: &str =
    "SELECT cell_offset,epoch,length(data),length(validity) FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?4
    AND cell_offset+length(data)>?5 ORDER BY cell_offset LIMIT 64";
/// The first 64 inodes (`RECORD_ROWS`) from ?2 to ?3 one generation has a row
/// of, each with whether that row's content is not all inherited.
pub(crate) const CAPTURED_WRITTEN_FILES: &str =
    "SELECT i.inode,i.referenced<>0 OR i.inherited_cutoff<i.size OR
        EXISTS(SELECT 1 FROM fs_data d WHERE d.inode=i.inode AND d.generation=?1)
    FROM fs_inode i INDEXED BY fs_inode_capture
    WHERE i.generation=?1 AND i.inode>=?2 AND i.inode<=?3 ORDER BY i.inode LIMIT 64";
/// The rows of one generation for the inodes from ?2 to ?3, in file order, each
/// with the facts of its inode that say whether it is live.
pub(crate) const CAPTURED_SMALL_FILES: &str =
    "SELECT d.inode,d.cell_offset,d.epoch,d.data,d.validity,i.epoch,i.kind,i.nlink,i.size,i.referenced
    FROM fs_data d INDEXED BY fs_data_generation CROSS JOIN fs_inode i
    WHERE d.generation=?1 AND d.inode>=?2 AND d.inode<=?3 AND i.inode=d.inode AND i.generation=?1
    ORDER BY d.inode,d.cell_offset";
/// The last piece of one layer that starts at or before byte ?3.
pub(crate) const PIECE_COVER: &str =
    "SELECT file_offset,length,epoch,source,source_offset FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset<=?3 ORDER BY file_offset DESC LIMIT 1";
/// The pieces of one layer that can hold a byte of [?3, ?4): the last one
/// that starts at or before ?3 and those that start inside. The LIMIT is
/// `pieces::rows::WINDOW_ROWS`, kept equal by hand: a bound limit would make
/// SQLite prepare the statement again whenever its value is bound.
pub(crate) const PIECE_WINDOW: &str =
    "SELECT file_offset,length,epoch,source,source_offset FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset>=ifnull((SELECT max(file_offset)
    FROM fs_data_ref WHERE generation=?1 AND inode=?2 AND file_offset<=?3),?3)
    AND file_offset<?4 ORDER BY file_offset LIMIT 34";
pub(crate) const PIECE_PUT: &str = "INSERT INTO fs_data_ref VALUES(?1,?2,?3,?4,?5,?6,?7)";
pub(crate) const PIECE_LENGTH: &str = "UPDATE fs_data_ref SET length=?4
    WHERE generation=?1 AND inode=?2 AND file_offset=?3";
/// Removes the pieces of one layer that start in [?3, ?4) and returns them.
pub(crate) const PIECES_TAKE: &str = "DELETE FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset>=?3 AND file_offset<?4
    RETURNING file_offset,length,epoch,source,source_offset";
/// Ends the piece that crosses byte ?3 of one layer at that byte.
pub(crate) const PIECE_CUT: &str = "UPDATE fs_data_ref SET length=?3-file_offset
    WHERE generation=?1 AND inode=?2 AND file_offset=(SELECT max(file_offset)
    FROM fs_data_ref WHERE generation=?1 AND inode=?2 AND file_offset<?3)
    AND file_offset+length>?3";
/// The first piece of one layer that starts at or after byte ?3.
pub(crate) const PIECE_NEXT: &str =
    "SELECT file_offset,length,epoch,source,source_offset FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset>=?3 ORDER BY file_offset LIMIT 1";
/// Moves the start of one piece forward: its new first byte, length and
/// source offset.
pub(crate) const PIECE_START: &str =
    "UPDATE fs_data_ref SET file_offset=?4,length=?5,source_offset=?6
    WHERE generation=?1 AND inode=?2 AND file_offset=?3";
pub(crate) const PIECE_DROP: &str = "DELETE FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset=?3";
/// The lowest `?3 + 1` pieces of one layer, found by one seek and that many
/// index steps.
pub(crate) const PIECES_DROP: &str = "DELETE FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset<=ifnull((SELECT file_offset
    FROM fs_data_ref WHERE generation=?1 AND inode=?2
    ORDER BY file_offset LIMIT 1 OFFSET ?3),9223372036854775807)";
pub(crate) const LAYER_REFERENCED: &str =
    "UPDATE fs_inode SET referenced=1 WHERE inode=?1 AND generation=?2";
pub(crate) const STEP_GET: &str =
    "SELECT cell_offset,epoch FROM fs_truncate WHERE inode=?1 AND generation=?2 AND depth=?3";
pub(crate) const STEP_PUT: &str = "INSERT INTO fs_truncate VALUES(?1,?2,?3,?4,?5)
    ON CONFLICT(inode,generation,depth) DO UPDATE SET cell_offset=excluded.cell_offset,
    epoch=excluded.epoch";
pub(crate) const STEPS_DROP: &str =
    "DELETE FROM fs_truncate WHERE inode=?1 AND generation=?2 AND depth>?3 AND depth<=?4";
pub(crate) const LAYERS: &str =
    "SELECT generation,kind,size,inherited_cutoff,epoch,height,nlink,referenced,sequence FROM fs_inode
    WHERE inode=?1 AND generation<=?2 AND generation>?3 ORDER BY generation DESC LIMIT 4";
/// The active row and the latest lower row of one name in one seek: the row
/// whose generation is the upper bound is active, the first below it is lower.
pub(crate) const NAME_LAYERS: &str = "SELECT generation,inode,inherited FROM fs_entry
    WHERE parent=?1 AND name=?2 AND generation<=?3 AND generation>?4 ORDER BY generation DESC LIMIT 2";
/// The row of one name in one generation and that generation's row of the
/// inode it binds, in the column order of `INODE_ROW` from the third on.
pub(crate) const NAME_AND_INODE: &str = "SELECT e.inherited,e.inode,i.kind,i.mode,i.mtime_seconds,
    i.mtime_nanoseconds,i.nlink,i.size,i.inherited_cutoff,i.born,i.epoch,i.height,i.referenced,
    i.sequence,i.entries
    FROM fs_entry e LEFT JOIN fs_inode i ON i.inode=e.inode AND i.generation=?3
    WHERE e.parent=?1 AND e.name=?2 AND e.generation=?3";
pub(crate) const DIRECTORY_ENTRY_LOOKUP:&str="SELECT inode,inherited FROM fs_entry WHERE parent=?1 AND name=?2 AND generation<=?3 AND generation>?4 ORDER BY generation DESC LIMIT 1";
pub(crate) const DIRECTORY_ENTRY_CAPTURE: &str = concat!(
    "SELECT parent,name,inode,inherited
    FROM fs_entry INDEXED BY fs_entry_capture WHERE generation=?1
    AND (parent,name)>(?2,?3) ORDER BY parent,name LIMIT ",
    page_limit!()
);
/// The same names, at most ?4 of them.
pub(crate) const SEALED_NAMES: &str = "SELECT parent,name,inode,inherited
    FROM fs_entry INDEXED BY fs_entry_capture WHERE generation=?1
    AND (parent,name)>(?2,?3) ORDER BY parent,name LIMIT ?4+0";
/// The names of one directory among them, at most ?4.
pub(crate) const SEALED_NAMES_OF: &str = "SELECT parent,name,inode,inherited
    FROM fs_entry INDEXED BY fs_entry_capture WHERE generation=?1
    AND parent=?2 AND name>?3 ORDER BY name LIMIT ?4+0";
/// The window of [`DIRECTORY_ENTRY_CAPTURE`] with the kind of each bound inode
/// that has a row in the same generation.
pub(crate) const CHANGED_NAMES: &str = concat!(
    "SELECT e.parent,e.name,e.inode,e.inherited,i.kind
    FROM fs_entry e INDEXED BY fs_entry_capture
    LEFT JOIN fs_inode i ON i.inode=e.inode AND i.generation=?1 WHERE e.generation=?1
    AND (e.parent,e.name)>(?2,?3) ORDER BY e.parent,e.name LIMIT ",
    page_limit!()
);
/// The JSON array index identifies the binding even when names share an inode.
pub(crate) const CHANGED_KINDS: &str = "SELECT requested.key,i.kind
    FROM json_each(?1) AS requested JOIN fs_inode i ON i.inode=requested.value
    AND i.generation>?2 AND i.generation<=?3";
/// What the rows of one name bind now, the newest first, and what the view
/// below each of them binds.
pub(crate) const NAME_CHANGE: &str = "SELECT inode,inherited FROM fs_entry
    WHERE parent=?1 AND name=?2 AND generation<=?3 AND generation>?4 ORDER BY generation DESC";
/// The kept names of one inode (`namespace/places.rs`), and every place that a
/// folder has or had.
pub(crate) const PLACES: &str = "SELECT parent,name FROM fs_place WHERE inode=?1 AND folder<2";
pub(crate) const PLACES_EVER: &str = "SELECT parent,name FROM fs_place WHERE inode=?1";
pub(crate) const PLACE_FOLDER: &str = "SELECT folder<>0 FROM fs_place WHERE inode=?1 LIMIT 1";
/// One more name of a file, or the place of a folder that has none.
pub(crate) const PLACE_PUT: &str = "INSERT INTO fs_place SELECT ?1,?2,?3,?4 WHERE NOT EXISTS(
    SELECT 1 FROM fs_place WHERE inode=?1 AND (folder=1 OR (parent=?2 AND name=?3)))";
pub(crate) const PLACE_DROP: &str =
    "DELETE FROM fs_place WHERE inode=?1 AND parent=?2 AND name=?3 AND folder=0";
/// A folder goes to another place, which it may have had before.
pub(crate) const PLACE_LEFT: &str = "UPDATE fs_place SET folder=2 WHERE inode=?1";
pub(crate) const PLACE_TAKEN: &str = "INSERT INTO fs_place VALUES(?1,?2,?3,1)
    ON CONFLICT(inode,parent,name) DO UPDATE SET folder=1";
pub(crate) const PLACES_FORGET: &str = "DELETE FROM fs_place";
pub(crate) const PLACE_HAD: &str = "INSERT OR IGNORE INTO fs_place VALUES(?1,?2,?3,2)";
/// Whether one serial has an inode row in a generation: one index seek.
pub(crate) const INODE_IN_GENERATION: &str =
    "SELECT 1 FROM fs_inode INDEXED BY fs_inode_capture WHERE generation=?1 AND inode=?2";
/// Whether a generation binds any name under one directory: one index seek.
pub(crate) const ENTRY_UNDER_IN_GENERATION: &str = "SELECT 1 FROM fs_entry
    INDEXED BY fs_entry_capture WHERE generation=?1 AND parent=?2 LIMIT 1";
pub(crate) const SOURCE_NAMES: &str = concat!(
    "SELECT parent,name,inode,inherited FROM fs_entry INDEXED BY fs_entry_capture
    WHERE generation=?1 AND parent=?2 AND name>?3 ORDER BY name LIMIT ",
    page_limit!()
);
/// The same window for a listing, with columns `$columns` of each bound
/// inode's latest local row, or NULL when it has none: the listing needs no
/// further read for an entry's kind or attributes. Both read the names of
/// generation ?1.
///
/// `own` is for a view of that one generation: it passes the names in their
/// table's own order, which the `+` leaves as the only way, and seeks each
/// inode's row once. It would step over the rows of other generations, so
/// those must not be left. `latest` is for any view: it takes the names from
/// the index that starts with the generation, and an inode's row above
/// generation ?5 and at most at ?4.
macro_rules! listed_names {
    (own $columns:literal) => {
        concat!(
            "SELECT e.name,e.inode,e.inherited,",
            $columns,
            " FROM fs_entry e
    LEFT JOIN fs_inode i ON i.inode=e.inode AND i.generation=?1
    WHERE e.parent=?2 AND e.name>?3 AND +e.generation=?1 ORDER BY e.name LIMIT ",
            page_limit!()
        )
    };
    (latest $columns:literal) => {
        concat!(
            "SELECT e.name,e.inode,e.inherited,",
            $columns,
            " FROM fs_entry e INDEXED BY fs_entry_capture
    LEFT JOIN fs_inode i ON i.inode=e.inode AND i.generation=(SELECT max(j.generation)
    FROM fs_inode j WHERE j.inode=e.inode AND j.generation<=?4 AND j.generation>?5)
    WHERE e.generation=?1 AND e.parent=?2 AND e.name>?3 ORDER BY e.name LIMIT ",
            page_limit!()
        )
    };
}
/// The kind alone, for a reply that shows no facts.
pub(crate) const LISTED_KINDS: [&str; 2] =
    [listed_names!(own "i.kind"), listed_names!(latest "i.kind")];
pub(crate) const LISTED_FACTS: [&str; 2] = [
    listed_names!(own "i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,i.size,
    i.inherited_cutoff,i.born,i.entries"),
    listed_names!(latest "i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,i.size,
    i.inherited_cutoff,i.born,i.entries"),
];
pub(crate) const CAPTURED_DIRECTORY_ENTRY: &str =
    "SELECT inode,inherited FROM fs_entry WHERE parent=?1 AND name=?2 AND generation=?3";
/// The first row of a serial in a generation. A row that already exists is a
/// constraint failure, never an update. A new layer holds no reference piece.
pub(crate) const INODE_INSERT: &str = "INSERT INTO fs_inode
    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,0,?14,?15)";
/// Every value of a row that exists, with the parameters of the insert. The
/// reference flag is not a value of the job: only a published piece sets it.
pub(crate) const INODE_UPDATE: &str = "UPDATE fs_inode SET kind=?3,mode=?4,
    mtime_seconds=?5,mtime_nanoseconds=?6,nlink=?7,size=?8,inherited_cutoff=?9,
    born=?10,entries=?11,epoch=?12,height=?13,sequence=?14
    WHERE inode=?1 AND generation=?2";
/// The same for a row of which only these values changed: a file's mode, time,
/// links and length, or a directory's time and entry count. A value that is not
/// set is not bound and its CHECK is not evaluated again.
pub(crate) const INODE_UPDATE_FILE: &str = "UPDATE fs_inode SET mode=?3,mtime_seconds=?4,
    mtime_nanoseconds=?5,nlink=?6,size=?7,sequence=?8 WHERE inode=?1 AND generation=?2";
pub(crate) const INODE_UPDATE_DIRECTORY: &str = "UPDATE fs_inode SET mtime_seconds=?3,
    mtime_nanoseconds=?4,entries=?5,sequence=?6 WHERE inode=?1 AND generation=?2";
/// One inode row. [`crate::Overlay::drop_inode`] runs it with the two below.
/// Only a retired generation's rows go otherwise, by the page and by the same
/// rules (`reclaim/garbage.rs`).
pub(crate) const INODE_DROP: &str = "DELETE FROM fs_inode WHERE inode=?1 AND generation=?2";
/// The digest of a serial once no row of it has the content sequence the
/// digest is pinned to: no later row can take that sequence.
pub(crate) const DIGEST_DROP_UNPINNED: &str = "DELETE FROM fs_digest WHERE inode=?1
    AND NOT EXISTS(SELECT 1 FROM fs_inode i WHERE i.inode=?1 AND i.sequence=fs_digest.sequence)";
/// The predecessor of a serial once no row of it is left: it is no file
/// created since the installed base, so no Commit asks for it again.
pub(crate) const PREDECESSOR_DROP_ROWLESS: &str = "DELETE FROM fs_predecessor WHERE inode=?1
    AND NOT EXISTS(SELECT 1 FROM fs_inode WHERE inode=?1)";
pub(crate) const DIRECTORY_ENTRY_ACTIVE: &str =
    "SELECT inode,inherited FROM fs_entry WHERE parent=?1 AND name=?2 AND generation=?3";
/// A row that exists keeps what the view below it binds to the name.
pub(crate) const DIRECTORY_ENTRY_PUT: &str = "INSERT INTO fs_entry VALUES(?1,?2,?3,?4,?5)
    ON CONFLICT(parent,name,generation) DO UPDATE SET inode=excluded.inode";
pub(crate) const DIRECTORY_ENTRY_DROP: &str =
    "DELETE FROM fs_entry WHERE parent=?1 AND name=?2 AND generation=?3";

pub const INDEXED_OPERATION_RECORD_GET: &str = "SELECT value FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key=?4";
/// Every record of one kind from one key to another, in key order.
pub const INDEXED_OPERATION_RECORD_RANGE: &str = "SELECT value,key FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key>=?4 AND key<=?5 ORDER BY key";
/// Writes a record whatever was there. The table has no other index, trigger
/// or foreign key, so this searches once, an `ON CONFLICT` clause twice.
pub const INDEXED_OPERATION_RECORD_PUT: &str =
    "INSERT OR REPLACE INTO commit_record VALUES(?1,?2,?3,?4,?5)";
/// The same for [`INDEXED_OPERATION_RECORD_PUTS`] records of one file scope.
pub(crate) const INDEXED_OPERATION_RECORD_PUT_MANY: &str =
    "INSERT OR REPLACE INTO commit_record VALUES(?1,?2,?3,?4,?5),
    (?1,?2,?6,?7,?8),(?1,?2,?9,?10,?11),(?1,?2,?12,?13,?14),
    (?1,?2,?15,?16,?17),(?1,?2,?18,?19,?20),(?1,?2,?21,?22,?23)";
/// A third of the 21 serials whose records a construction writes at a time.
pub(crate) const INDEXED_OPERATION_RECORD_PUTS: usize = 7;
pub const INDEXED_OPERATION_RECORD_DELETE: &str = "DELETE FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key=?4";
pub const INDEXED_OPERATION_RECORD_ALL_KEYS: &str = concat!(
    "SELECT key FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3
    ORDER BY key LIMIT ",
    record_limit!()
);
pub const INDEXED_OPERATION_RECORD_KEYS_AFTER: &str = concat!(
    "SELECT key FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key>?4
    ORDER BY key LIMIT ",
    record_limit!()
);
/// Keys with their values in key order: one window of a sealed sequence.
pub const INDEXED_OPERATION_RECORD_ENTRIES: &str = concat!(
    "SELECT key,value FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3
    ORDER BY key LIMIT ",
    record_limit!()
);
pub const INDEXED_OPERATION_RECORD_ENTRIES_AFTER: &str = concat!(
    "SELECT key,value FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key>?4
    ORDER BY key LIMIT ",
    record_limit!()
);
/// Every record of one operation before one key, in one statement.
pub const INDEXED_OPERATION_RECORD_DELETE_OPERATION: &str = "DELETE FROM commit_record
    WHERE operation=?1 AND (file_scope,kind,key)<(?2,?3,?4)";
/// All that is left of one operation, once a page holds it.
pub const INDEXED_OPERATION_RECORD_DELETE_REST: &str =
    "DELETE FROM commit_record WHERE operation=?1";
/// One page of the records of one operation, and the one after it.
pub const INDEXED_OPERATION_RECORD_RECLAIM_OPERATION: &str =
    "SELECT file_scope,kind,key,length(value)
    FROM commit_record WHERE operation=?1 ORDER BY file_scope,kind,key LIMIT 65";

/// Whether layer ?2 of serial ?1 is installed below floor ?3 or superseded
/// by a later row up to the runtime active frontier ?4.
pub(crate) const LAYER_SUPERSEDED: &str = "SELECT ?2<=?3 OR EXISTS(SELECT 1
    FROM fs_inode i WHERE i.inode=?1 AND i.generation<=?4
    AND i.generation>max(?2,?3))";
