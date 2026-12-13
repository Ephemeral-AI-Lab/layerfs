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

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    ino: u64,
    mtime: SystemTime,
    size: u64,
}

pub(super) struct WalRoots {
    dir_stamp: Option<DirStamp>,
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

fn read_dir_stamp(dir: &Path) -> Option<DirStamp> {
    let meta = fs::metadata(dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some(DirStamp {
        ino: meta.ino(),
        mtime: meta.modified().ok()?,
        size: meta.size(),
    })
}

fn touch_in_lru(lru: &mut VecDeque<ObjectId>, active: &HashMap<ObjectId, usize>, id: ObjectId) {
    if let Some(pos) = lru.iter().position(|&kept| kept == id) {
        lru.remove(pos);
    } else if lru.len() >= MAX_WAL_ROOTS {
        if let Some(evict_pos) = lru.iter().position(|kept| !active.contains_key(kept)) {
            lru.remove(evict_pos);
        }
    }
    lru.push_back(id);
}

fn sync_wal_roots_from_disk(dir: &Path, state: &mut WalRoots) {
    let _ = crate::telemetry::timed::<_, std::convert::Infallible>("apfs.wal_roots_sync", |_| {
        let Ok(rd) = fs::read_dir(dir) else {
            state.lru.clear();
            return Ok(());
        };
        let mut items: Vec<(SystemTime, usize, ObjectId)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(id) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<ObjectId>().ok())
            else {
                continue;
            };
            let mtime = fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let mem_pos = state
                .lru
                .iter()
                .position(|&kept| kept == id)
                .map_or(0, |p| p + 1);
            items.push((mtime, mem_pos, id));
        }
        items.sort_by_key(|&(mtime, mem_pos, _)| (mtime, mem_pos));
        state.lru.clear();
        state.lru.extend(items.into_iter().map(|(_, _, id)| id));
        Ok(())
    });
}

impl ApfsCache {
    fn wal_roots_dir(&self) -> PathBuf {
        self.cache_root.join("wal-roots")
    }

    fn wal_root_path(&self, root_id: ObjectId) -> PathBuf {
        self.wal_roots_dir().join(hex_id(root_id))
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
            if refresh_lru {
                if let Some(pos) = state.lru.iter().position(|&kept| kept == root_id) {
                    state.lru.remove(pos);
                    state.lru.push_back(root_id);
                    should_touch = true;
                }
            }
        }
        if should_touch {
            touch_lru(&self.wal_root_path(root_id));
        }
    }

    pub(crate) fn has_wal_root(&self, root_id: ObjectId) -> bool {
        let dir = self.wal_roots_dir();
        let path = dir.join(hex_id(root_id));
        let Ok(mut state) = self.wal_roots.lock() else {
            return path.is_file();
        };
        if !path.is_file() {
            if let Some(pos) = state.lru.iter().position(|&kept| kept == root_id) {
                state.lru.remove(pos);
            }
            if !state.lru.is_empty() && !dir.is_dir() {
                state.lru.clear();
                state.dir_stamp = None;
            }
            return false;
        }
        touch_lru(&path);
        let state = &mut *state;
        touch_in_lru(&mut state.lru, &state.active, root_id);
        true
    }

    pub(crate) fn mark_wal_root(&self, root_id: ObjectId) {
        let dir = self.wal_roots_dir();
        let path = dir.join(hex_id(root_id));
        let Ok(mut state) = self.wal_roots.lock() else {
            return;
        };
        let disk_stamp = read_dir_stamp(&dir);
        match (state.dir_stamp, disk_stamp) {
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
        let marked = if state.lru.contains(&root_id) && touch_lru_checked(&path).is_ok() {
            true
        } else if OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .is_ok()
        {
            touch_lru(&path);
            dir_changed = true;
            true
        } else {
            false
        };
        if !marked {
            return;
        }

        if let Some(pos) = state.lru.iter().position(|&kept| kept == root_id) {
            state.lru.remove(pos);
        }
        state.lru.push_back(root_id);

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
