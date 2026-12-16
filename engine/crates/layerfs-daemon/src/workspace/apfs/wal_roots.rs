use super::image::{hex_id, touch_lru, touch_lru_checked, ApfsCache};
use layerfs_content::ObjectId;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

const MAX_WAL_ROOTS: usize = 256;

pub(super) struct WalRoots {
    dir_stamp: Option<(u64, SystemTime, u64)>,
    lru: VecDeque<ObjectId>,
    active: HashMap<ObjectId, usize>,
}

impl WalRoots {
    pub(super) fn new() -> Self {
        Self {
            dir_stamp: None,
            lru: VecDeque::with_capacity(MAX_WAL_ROOTS),
            active: HashMap::new(),
        }
    }

    fn promote(&mut self, id: ObjectId, evict_active_aware: bool) {
        if let Some(pos) = self.lru.iter().position(|&k| k == id) {
            self.lru.remove(pos);
        } else if evict_active_aware && self.lru.len() >= MAX_WAL_ROOTS {
            if let Some(pos) = self.lru.iter().position(|k| !self.active.contains_key(k)) {
                self.lru.remove(pos);
            }
        }
        self.lru.push_back(id);
    }
}

pub(crate) struct ActiveWalPin {
    cache: Arc<ApfsCache>,
    root_id: ObjectId,
    refresh_on_drop: bool,
}

impl ActiveWalPin {
    pub(crate) fn new(cache: Arc<ApfsCache>, root_id: ObjectId) -> Self {
        cache.pin_wal_root(root_id);
        Self {
            cache,
            root_id,
            refresh_on_drop: true,
        }
    }

    pub(crate) fn supersede(mut self) {
        self.refresh_on_drop = false;
    }
}

impl Drop for ActiveWalPin {
    fn drop(&mut self) {
        self.cache
            .unpin_wal_root(self.root_id, self.refresh_on_drop);
    }
}

fn read_dir_stamp(dir: &Path) -> Option<(u64, SystemTime, u64)> {
    let meta = fs::metadata(dir).ok()?;
    meta.is_dir()
        .then(|| Some((meta.ino(), meta.modified().ok()?, meta.size())))?
}

fn sync_wal_roots_from_disk(dir: &Path, state: &mut WalRoots) {
    let _ = crate::telemetry::timed::<_, std::convert::Infallible>("apfs.wal_roots_sync", |_| {
        let Ok(rd) = fs::read_dir(dir) else {
            state.lru.clear();
            return Ok(());
        };
        let mut items: Vec<(SystemTime, usize, ObjectId)> = rd
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let id = path.file_name()?.to_str()?.parse::<ObjectId>().ok()?;
                let mtime = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let pos = state.lru.iter().position(|&k| k == id).map_or(0, |p| p + 1);
                Some((mtime, pos, id))
            })
            .collect();
        items.sort_by_key(|&(mtime, pos, _)| (mtime, pos));
        state.lru.clear();
        state.lru.extend(items.into_iter().map(|(_, _, id)| id));
        Ok(())
    });
}

impl ApfsCache {
    fn wal_roots_dir(&self) -> PathBuf {
        self.cache_root.join("wal-roots")
    }

    pub(crate) fn pin_wal_root(&self, root_id: ObjectId) {
        if let Ok(mut state) = self.wal_roots.lock() {
            *state.active.entry(root_id).or_insert(0) += 1;
        }
    }

    pub(crate) fn unpin_wal_root(&self, root_id: ObjectId, refresh_lru: bool) {
        let mut should_touch = false;
        if let Ok(mut state) = self.wal_roots.lock() {
            if let Some(count) = state.active.get_mut(&root_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.active.remove(&root_id);
                }
            }
            if refresh_lru && state.lru.contains(&root_id) {
                state.promote(root_id, false);
                should_touch = true;
            }
        }
        if should_touch {
            touch_lru(&self.wal_roots_dir().join(hex_id(root_id)));
        }
    }

    pub(crate) fn has_wal_root(&self, root_id: ObjectId) -> bool {
        let dir = self.wal_roots_dir();
        let path = dir.join(hex_id(root_id));
        let Ok(mut state) = self.wal_roots.lock() else {
            return path.is_file();
        };
        if !path.is_file() {
            state.lru.retain(|&k| k != root_id);
            if !state.lru.is_empty() && !dir.is_dir() {
                state.lru.clear();
                state.dir_stamp = None;
            }
            return false;
        }
        touch_lru(&path);
        state.promote(root_id, true);
        true
    }

    pub(crate) fn mark_wal_root(&self, root_id: ObjectId) {
        let dir = self.wal_roots_dir();
        let path = dir.join(hex_id(root_id));
        let Ok(mut state) = self.wal_roots.lock() else {
            return;
        };
        match (state.dir_stamp, read_dir_stamp(&dir)) {
            (Some(saved), Some(cur)) if saved == cur => {}
            (_, Some(cur)) => {
                sync_wal_roots_from_disk(&dir, &mut state);
                state.dir_stamp = Some(cur);
            }
            (_, None) => {
                state.lru.clear();
                state.dir_stamp = None;
                if fs::create_dir_all(&dir).is_err() {
                    return;
                }
            }
        }
        let mut dir_changed = state.dir_stamp.is_none();
        if !(state.lru.contains(&root_id) && touch_lru_checked(&path).is_ok()) {
            let Ok(_) = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
            else {
                return;
            };
            touch_lru(&path);
            dir_changed = true;
        }
        state.promote(root_id, false);
        let mut idx = 0;
        while state.lru.len() > MAX_WAL_ROOTS && idx < state.lru.len() {
            let victim = state.lru[idx];
            if victim == root_id || state.active.contains_key(&victim) {
                idx += 1;
                continue;
            }
            state.lru.remove(idx);
            let _ = fs::remove_file(dir.join(hex_id(victim)));
            dir_changed = true;
        }
        if dir_changed {
            state.dir_stamp = read_dir_stamp(&dir);
        }
    }
}
