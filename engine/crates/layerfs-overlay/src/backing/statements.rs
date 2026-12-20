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
    "SELECT inode,kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,inherited_cutoff,born,entries,subdirs,generation,epoch,height,referenced,sequence
    FROM fs_inode WHERE inode=?1 AND generation<=?2 AND generation>?3 ORDER BY generation DESC LIMIT 1";
pub(crate) const INODE_CAPTURE: &str =
    concat!(
    "SELECT inode,kind,mode,mtime_seconds,mtime_nanoseconds,nlink,size,inherited_cutoff,born,entries,subdirs
    FROM fs_inode INDEXED BY fs_inode_capture WHERE generation=?1 AND inode>?2 ORDER BY inode LIMIT ",
    page_limit!()
);
/// The last row at or before cell ?4 in its slot, which starts at ?3. A row
/// of one cell at ?4 returns its bytes and mask; any other row only its
/// shape, so a wide row is never loaded to learn that it is there.
pub(crate) const CELL_COVER: &str = "SELECT rowid,cell_offset,epoch,length(data),
    CASE WHEN cell_offset=?4 AND length(data)<=4096 THEN data END,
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
/// Most new rows one [`cell_puts`] statement writes: the slots one write
/// window can touch.
pub(crate) const CELL_PUT_ROWS: usize = crate::WRITE_WINDOW / crate::RUN_BYTES + 1;
/// [`CELL_PUT`] for `rows` rows of one layer in one statement, 2 to
/// [`CELL_PUT_ROWS`]: ?1 inode, ?2 generation, ?3 epoch, then each row's
/// offset and bytes, with no mask. One fixed text per row count, built once.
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
pub(crate) const CELL_DROP: &str =
    "DELETE FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset=?3";
pub(crate) const CELLS_DROP: &str = "DELETE FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?4";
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
/// The next row at or after ?3 that reaches past cell ?5.
pub(crate) const CAPTURED_CELL_METADATA: &str =
    "SELECT cell_offset,epoch,length(data),length(validity) FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?4
    AND cell_offset+length(data)>?5 ORDER BY cell_offset LIMIT 1";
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
/// One page of the pieces of one layer after byte ?3, with their stamps.
pub(crate) const PIECE_PAGE: &str = "SELECT file_offset,epoch FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset>?3 ORDER BY file_offset LIMIT 64";
/// One page of the pieces of one generation, in key order.
pub(crate) const PIECE_GENERATION_PAGE: &str = "SELECT inode,file_offset FROM fs_data_ref
    WHERE generation=?1 AND (inode,file_offset)>(?2,?3) ORDER BY inode,file_offset LIMIT 64";
pub(crate) const LAYER_REFERENCED: &str =
    "UPDATE fs_inode SET referenced=1 WHERE inode=?1 AND generation=?2";
pub(crate) const STEP_GET: &str =
    "SELECT cell_offset,epoch FROM fs_truncate WHERE inode=?1 AND generation=?2 AND depth=?3";
pub(crate) const STEP_PUT: &str = "INSERT INTO fs_truncate VALUES(?1,?2,?3,?4,?5)
    ON CONFLICT(inode,generation,depth) DO UPDATE SET cell_offset=excluded.cell_offset,
    epoch=excluded.epoch";
pub(crate) const LAYERS: &str =
    "SELECT generation,kind,size,inherited_cutoff,epoch,height,nlink,referenced,sequence FROM fs_inode
    WHERE inode=?1 AND generation<=?2 AND generation>?3 ORDER BY generation DESC LIMIT 4";
pub(crate) const LAYER_ACTIVE: &str =
    "SELECT size,inherited_cutoff,epoch,height,referenced,sequence
    FROM fs_inode
    WHERE inode=?1 AND generation=?2";
pub(crate) const LAYER_LOWER: &str = "SELECT size FROM fs_inode
    WHERE inode=?1 AND generation<?2 AND generation>?3 ORDER BY generation DESC LIMIT 1";
/// The active row and the latest lower row of one name in one seek: the row
/// whose generation is the upper bound is active, the first below it is lower.
pub(crate) const NAME_LAYERS: &str = "SELECT generation,inode,inherited FROM fs_entry
    WHERE parent=?1 AND name=?2 AND generation<=?3 AND generation>?4 ORDER BY generation DESC LIMIT 2";
pub(crate) const DIRECTORY_ENTRY_LOOKUP:&str="SELECT inode,inherited FROM fs_entry WHERE parent=?1 AND name=?2 AND generation<=?3 AND generation>?4 ORDER BY generation DESC LIMIT 1";
pub(crate) const DIRECTORY_ENTRY_CAPTURE: &str = concat!(
    "SELECT parent,name,inode,inherited
    FROM fs_entry INDEXED BY fs_entry_capture WHERE generation=?1
    AND (parent,name)>(?2,?3) ORDER BY parent,name LIMIT ",
    page_limit!()
);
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
/// The same window with the eleven columns [`INODE_CAPTURE`] reads of each
/// bound name's latest local inode row at the current view, or NULL columns
/// when the inode has none. Each row costs one generation seek and the
/// primary-key seek that fetches it, inside this one statement: the listing
/// needs no further read for an entry's kind or attributes.
pub(crate) const SOURCE_NAMES_KINDS: &str = concat!(
    "SELECT e.parent,e.name,e.inode,e.inherited,
    i.inode,i.kind,i.mode,i.mtime_seconds,i.mtime_nanoseconds,i.nlink,i.size,
    i.inherited_cutoff,i.born,i.entries,i.subdirs
    FROM fs_entry e INDEXED BY fs_entry_capture
    LEFT JOIN fs_inode i ON i.inode=e.inode AND i.generation=(SELECT max(j.generation)
    FROM fs_inode j WHERE j.inode=e.inode AND j.generation<=?4 AND j.generation>?5)
    WHERE e.generation=?1 AND e.parent=?2 AND e.name>?3 ORDER BY e.name LIMIT ",
    page_limit!()
);
pub(crate) const CAPTURED_DIRECTORY_ENTRY: &str =
    "SELECT inode,inherited FROM fs_entry WHERE parent=?1 AND name=?2 AND generation=?3";
/// The first row of a serial in a generation. A row that already exists is a
/// constraint failure, never an update. A new layer holds no reference piece.
pub(crate) const INODE_INSERT: &str = "INSERT INTO fs_inode
    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0,?15)";
/// Every value of a row that exists, with the parameters of the insert. The
/// reference flag is not a value of the job: only a published piece sets it.
pub(crate) const INODE_UPDATE: &str = "UPDATE fs_inode SET kind=?3,mode=?4,
    mtime_seconds=?5,mtime_nanoseconds=?6,nlink=?7,size=?8,inherited_cutoff=?9,
    born=?10,entries=?11,subdirs=?12,epoch=?13,height=?14,sequence=?15
    WHERE inode=?1 AND generation=?2";
/// One inode row. [`crate::Overlay::drop_inode`] runs it with the two below:
/// nothing else deletes an inode row.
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
pub(crate) const DIRECTORY_ENTRY_PUT: &str = "INSERT INTO fs_entry VALUES(?1,?2,?3,?4,?5)
    ON CONFLICT(parent,name,generation) DO UPDATE SET inode=excluded.inode,inherited=excluded.inherited";
pub(crate) const DIRECTORY_ENTRY_DROP: &str =
    "DELETE FROM fs_entry WHERE parent=?1 AND name=?2 AND generation=?3";

pub(crate) const INDEXED_OPERATION_RECORD_CONTAINS: &str = "SELECT 1 FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key=?4";
pub(crate) const INDEXED_OPERATION_RECORD_GET: &str = "SELECT value FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key=?4";
pub(crate) const INDEXED_OPERATION_RECORD_PUT: &str =
    "INSERT INTO commit_record VALUES(?1,?2,?3,?4,?5)
    ON CONFLICT(operation,file_scope,kind,key) DO UPDATE SET value=excluded.value";
pub(crate) const INDEXED_OPERATION_RECORD_DELETE: &str = "DELETE FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key=?4";
pub(crate) const INDEXED_OPERATION_RECORD_KEYS: &str = concat!(
    "SELECT key FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key<>?4
    ORDER BY key LIMIT ",
    record_limit!()
);
pub(crate) const INDEXED_OPERATION_RECORD_ALL_KEYS: &str = concat!(
    "SELECT key FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3
    ORDER BY key LIMIT ",
    record_limit!()
);
pub(crate) const INDEXED_OPERATION_RECORD_KEYS_AFTER: &str = concat!(
    "SELECT key FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key>?4
    ORDER BY key LIMIT ",
    record_limit!()
);
/// Keys with their values in key order: one window of a sealed sequence.
pub(crate) const INDEXED_OPERATION_RECORD_ENTRIES: &str = concat!(
    "SELECT key,value FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3
    ORDER BY key LIMIT ",
    record_limit!()
);
pub(crate) const INDEXED_OPERATION_RECORD_ENTRIES_AFTER: &str = concat!(
    "SELECT key,value FROM commit_record
    WHERE operation=?1 AND file_scope=?2 AND kind=?3 AND key>?4
    ORDER BY key LIMIT ",
    record_limit!()
);
/// Every record of one operation up to one key, in one statement.
pub(crate) const INDEXED_OPERATION_RECORD_DELETE_OPERATION: &str = "DELETE FROM commit_record
    WHERE operation=?1 AND (file_scope,kind,key)<=(?2,?3,?4)";
/// Every record of one namespace up to one key, in one statement.
pub(crate) const INDEXED_OPERATION_RECORD_RECLAIM_OPERATION: &str =
    "SELECT file_scope,kind,key,length(value)
    FROM commit_record WHERE operation=?1 ORDER BY file_scope,kind,key LIMIT 64";

/// Whether layer ?2 of serial ?1 is installed below floor ?3 or superseded
/// by a later row up to the runtime active frontier ?4.
pub(crate) const LAYER_SUPERSEDED: &str = "SELECT ?2<=?3 OR EXISTS(SELECT 1
    FROM fs_inode i WHERE i.inode=?1 AND i.generation<=?4
    AND i.generation>max(?2,?3))";
