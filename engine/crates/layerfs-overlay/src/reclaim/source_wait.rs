//! Indexed snapshot-source readiness and bounded generation wakes.
use crate::{reclaim::Item, Overlay, OverlayResult, StatementKind};

const WAKE_WINDOW: usize = 64;
impl Overlay {
    /// Whether generation `gen` is still a Commit's input: a capture has not
    /// settled it, or a captured reader holds it.
    pub(crate) fn generation_awaited(&self, gen: i64) -> OverlayResult<bool> {
        Ok(self.state()?.captured.is_some_and(|g| g.0 == gen) || self.generation_held(gen)?)
    }
    pub(crate) fn wake_generation_step(&self, item: &Item) -> OverlayResult<(u64, u64, bool)> {
        let rows = self.query(
            StatementKind::Reclaim,
            "SELECT kind,resource,target FROM cleanup_task INDEXED BY cleanup_task_generation
            WHERE ready=0 AND target=?1 ORDER BY kind,resource LIMIT 64",
            &[&item.target],
            24,
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )?;
        for (kind, resource, target) in &rows {
            self.execute(
                StatementKind::Reclaim,
                "UPDATE cleanup_task SET ready=1
                WHERE kind=?1 AND resource=?2 AND target=?3 AND ready=0",
                &[kind, resource, target],
                32,
            )?;
        }
        let done = rows.len() < WAKE_WINDOW;
        if done {
            self.finish_item(item)?;
        }
        Ok((rows.len() as u64, 0, done))
    }
}
