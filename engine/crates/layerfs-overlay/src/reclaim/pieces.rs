//! Paged deletion of reference pieces: stale rows after a shrink and the
//! rows of a retired or folded layer.
use crate::{
    reclaim::{Item, PAGE, STALE_PIECES},
    sql, Overlay, OverlayResult, StatementKind,
};

const HIDDEN_PIECES_DROP: &str = "DELETE FROM fs_data_ref
    WHERE inode=?1 AND generation=?2 AND file_offset>=?3 AND file_offset<=?4";
// The limit of `sql::PIECE_PAGE`.
const _: () = assert!(PAGE.rows == 64);

impl Overlay {
    /// Drops the lowest pieces of one layer, at most `rows`, in one
    /// statement, and returns how many it dropped.
    pub(crate) fn drop_pieces(&self, serial: i64, gen: i64, rows: usize) -> OverlayResult<u64> {
        let last = rows.saturating_sub(1) as i64;
        self.execute(
            StatementKind::Reclaim,
            sql::PIECES_DROP,
            &[&gen, &serial, &last],
            32,
        )
    }
    pub(crate) fn drop_piece(&self, (gen, serial): (i64, i64), offset: i64) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            sql::PIECE_DROP,
            &[&gen, &serial, &offset],
            32,
        )?;
        Ok(())
    }
    /// One step of the stale-piece item a shrink queued: one page of the
    /// layer's pieces beyond the item's cursor, the last first. A piece has no
    /// bytes here.
    pub(crate) fn clean_pieces(&self, item: &Item) -> OverlayResult<(u64, u64, bool)> {
        debug_assert_eq!(item.kind, STALE_PIECES);
        let layer = self
            .layers(item.resource, item.target, item.target - 1)?
            .pop();
        let rows = self.query(
            StatementKind::Reclaim,
            sql::PIECE_PAGE,
            &[&item.target, &item.resource, &item.cursor, &item.below()],
            40,
            |r| Ok((r.get(0)?, r.get(1)?, 0)),
        )?;
        self.drop_hidden(item, layer, (&rows, PAGE.rows), HIDDEN_PIECES_DROP)
    }
}
