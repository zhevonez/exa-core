use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::scheduler;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{ExaError, Result};
use crate::fs_safe::{PluginFs, SafeRead, SafeWrite};
use crate::uuid::ExaUuid;

/// Формат сериализации JSON-хранилища.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonFormat {
    #[default]
    Pretty,
    Compact,
}

#[derive(Debug)]
struct StoreState<T> {
    data: T,
    revision: u64,
    saved_revision: u64,
}

/// Потокобезопасное хранилище данных плагина с `dirty`-отслеживанием и автосохранением.
#[derive(Debug)]
pub struct DirtyStore<T> {
    fs: Arc<PluginFs>,
    file_name: String,
    format: JsonFormat,
    state: RwLock<StoreState<T>>,
    flushing: AtomicBool,
}

impl<T> DirtyStore<T>
where
    T: Default + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    #[must_use]
    pub fn load(fs: Arc<PluginFs>, file_name: impl Into<String>, format: JsonFormat) -> Arc<Self> {
        let file_name = file_name.into();
        let data = match load_json::<T>(&fs, &file_name) {
            Ok(Some(value)) => value,
            Ok(None) => T::default(),
            Err(err) => {
                tracing::error!(
                    plugin = fs.plugin_name(),
                    file = %file_name,
                    error = %err,
                    "failed to load storage file; starting with empty defaults"
                );
                T::default()
            }
        };

        Arc::new(Self {
            fs,
            file_name,
            format,
            state: RwLock::new(StoreState {
                data,
                revision: 0,
                saved_revision: 0,
            }),
            flushing: AtomicBool::new(false),
        })
    }

    pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        f(&guard.data)
    }

    #[must_use]
    pub fn snapshot(&self) -> T
    where
        T: Clone,
    {
        self.read(Clone::clone)
    }

    pub fn mutate<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let result = f(&mut guard.data);
        guard.revision = guard.revision.wrapping_add(1);
        result
    }

    pub fn mutate_if<R>(&self, f: impl FnOnce(&mut T) -> (R, bool)) -> R {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let (result, changed) = f(&mut guard.data);
        if changed {
            guard.revision = guard.revision.wrapping_add(1);
        }
        result
    }

    pub fn mark_dirty(&self) {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        guard.revision = guard.revision.wrapping_add(1);
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        guard.revision != guard.saved_revision
    }

    pub fn flush(&self) -> Result<bool> {
        if self.flushing.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        let _reset = ResetBoolOnDrop(&self.flushing);

        let snapshot = {
            let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if guard.revision == guard.saved_revision {
                return Ok(false);
            }
            let json = serialize_json(&guard.data, self.format, &self.file_name)?;
            (guard.revision, json)
        };

        let (snap_rev, json) = snapshot;
        match self.fs.write_string_atomic(&self.file_name, &json)? {
            SafeWrite::Written => {
                let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
                guard.saved_revision = snap_rev;
                Ok(true)
            }
            SafeWrite::PermissionDenied => {
                let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
                guard.saved_revision = snap_rev;
                Ok(false)
            }
        }
    }

    pub fn flush_on_unload(&self) {
        if let Err(err) = self.flush() {
            tracing::error!(
                plugin = self.fs.plugin_name(),
                file = %self.file_name,
                error = %err,
                "failed to flush storage during on_unload"
            );
        }
    }

    #[must_use]
    pub fn start_autosave(
        self: &Arc<Self>,
        delay_ticks: u64,
        period_ticks: u64,
    ) -> AutoSaveHandle {
        let weak: Weak<Self> = Arc::downgrade(self);
        let plugin_name = self.fs.plugin_name();
        let file_name = self.file_name.clone();

        let task_id = scheduler::schedule_repeating_task(delay_ticks, period_ticks, move |_server| {
            let weak = weak.clone();
            let file_name = file_name.clone();
            async move {
                if let Some(store) = weak.upgrade()
                    && let Err(err) = store.flush()
                {
                    tracing::error!(
                        plugin = plugin_name,
                        file = %file_name,
                        error = %err,
                        "autosave flush failed"
                    );
                }
            }
        });

        AutoSaveHandle {
            task_id: Mutex::new(Some(task_id)),
        }
    }
}

/// Шардированное по-игроковое хранилище (`<folder>/<uuid>.json`).
///
/// Держит в памяти только активные записи, лениво загружает данные с диска,
/// периодически сбрасывает dirty-записи и выгружает ушедших/простаивающих игроков.
#[derive(Debug)]
pub struct ShardedPlayerStore<T> {
    fs: Arc<PluginFs>,
    folder: String,
    format: JsonFormat,
    entries: RwLock<HashMap<ExaUuid, ShardedEntry<T>>>,
    flushing: AtomicBool,
}

#[derive(Debug)]
struct ShardedEntry<T> {
    data: T,
    revision: u64,
    saved_revision: u64,
    last_access: Instant,
}

impl<T> ShardedPlayerStore<T>
where
    T: Default + Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    #[must_use]
    pub fn load(fs: Arc<PluginFs>, folder: impl Into<String>, format: JsonFormat) -> Arc<Self> {
        Arc::new(Self {
            fs,
            folder: folder.into().trim_end_matches(['/', '\\']).to_owned(),
            format,
            entries: RwLock::new(HashMap::new()),
            flushing: AtomicBool::new(false),
        })
    }

    fn rel_path(&self, uuid: ExaUuid) -> String {
        format!("{}/{uuid}.json", self.folder)
    }

    /// Возвращает клон данных игрока (при отсутствии в RAM подгружает с диска или создаёт `T::default()`).
    pub fn get_or_load(&self, uuid: ExaUuid) -> Result<T> {
        if let Some(cached) = self.read_cached(uuid, Clone::clone) {
            return Ok(cached);
        }

        let rel = self.rel_path(uuid);
        let data = load_json::<T>(&self.fs, &rel)?.unwrap_or_default();

        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(uuid).or_insert_with(|| ShardedEntry {
            data,
            revision: 0,
            saved_revision: 0,
            last_access: Instant::now(),
        });
        entry.last_access = Instant::now();
        Ok(entry.data.clone())
    }

    /// Читает запись, только если она уже в RAM.
    pub fn read_cached<R>(&self, uuid: ExaUuid, f: impl FnOnce(&T) -> R) -> Option<R> {
        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let entry = map.get_mut(&uuid)?;
        entry.last_access = Instant::now();
        Some(f(&entry.data))
    }

    /// Гарантированно загружает и изменяет данные игрока, помечая запись как `dirty`.
    pub fn mutate<R>(&self, uuid: ExaUuid, f: impl FnOnce(&mut T) -> R) -> Result<R> {
        self.mutate_if(uuid, |data| (f(data), true))
    }

    /// Загружает и изменяет данные игрока, помечая `dirty` только при `(res, true)`.
    pub fn mutate_if<R>(&self, uuid: ExaUuid, f: impl FnOnce(&mut T) -> (R, bool)) -> Result<R> {
        {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            if !map.contains_key(&uuid) {
                drop(map);
                let _ = self.get_or_load(uuid)?;
            }
        }

        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(uuid).or_insert_with(|| ShardedEntry {
            data: T::default(),
            revision: 0,
            saved_revision: 0,
            last_access: Instant::now(),
        });
        entry.last_access = Instant::now();
        let (res, changed) = f(&mut entry.data);
        if changed {
            entry.revision = entry.revision.wrapping_add(1);
        }
        Ok(res)
    }

    /// Сбрасывает на диск все dirty-записи. Возвращает количество сохранённых игроков.
    pub fn flush_dirty(&self) -> Result<usize> {
        if self.flushing.swap(true, Ordering::AcqRel) {
            return Ok(0);
        }
        let _reset = ResetBoolOnDrop(&self.flushing);

        let dirty_snapshots: Vec<(ExaUuid, u64, String)> = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            let mut out = Vec::new();
            for (&uuid, entry) in map.iter() {
                if entry.revision != entry.saved_revision {
                    let rel = self.rel_path(uuid);
                    let json = serialize_json(&entry.data, self.format, &rel)?;
                    out.push((uuid, entry.revision, json));
                }
            }
            out
        };

        let mut saved_count = 0usize;
        for (uuid, snap_rev, json) in dirty_snapshots {
            let rel = self.rel_path(uuid);
            match self.fs.write_string_atomic(&rel, &json)? {
                SafeWrite::Written | SafeWrite::PermissionDenied => {
                    let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
                    if let Some(entry) = map.get_mut(&uuid) {
                        entry.saved_revision = snap_rev;
                    }
                    saved_count += 1;
                }
            }
        }
        Ok(saved_count)
    }

    /// Сохраняет (если dirty) и выгружает игрока из RAM (идеально для `PlayerLeaveEvent`).
    pub fn unload_player(&self, uuid: ExaUuid) -> Result<()> {
        let snapshot = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            match map.get(&uuid) {
                Some(entry) if entry.revision != entry.saved_revision => {
                    let rel = self.rel_path(uuid);
                    Some((entry.revision, serialize_json(&entry.data, self.format, &rel)?))
                }
                _ => None,
            }
        };

        if let Some((snap_rev, json)) = snapshot {
            let rel = self.rel_path(uuid);
            let _ = self.fs.write_string_atomic(&rel, &json)?;
            let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = map.get_mut(&uuid)
                && entry.revision == snap_rev
            {
                map.remove(&uuid);
            }
        } else {
            let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            map.remove(&uuid);
        }
        Ok(())
    }

    /// Выгружает записи, не использовавшиеся дольше `max_idle` (предварительно сохраняя dirty).
    pub fn evict_idle(&self, max_idle: Duration) -> Result<usize> {
        let now = Instant::now();
        let stale_uuids: Vec<ExaUuid> = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            map.iter()
                .filter(|(_, e)| now.saturating_duration_since(e.last_access) >= max_idle)
                .map(|(&uuid, _)| uuid)
                .collect()
        };

        let count = stale_uuids.len();
        for uuid in stale_uuids {
            self.unload_player(uuid)?;
        }
        Ok(count)
    }

    pub fn flush_on_unload(&self) {
        if let Err(err) = self.flush_dirty() {
            tracing::error!(
                plugin = self.fs.plugin_name(),
                folder = %self.folder,
                error = %err,
                "failed to flush sharded player store during on_unload"
            );
        }
    }

    #[must_use]
    pub fn start_autosave(
        self: &Arc<Self>,
        delay_ticks: u64,
        period_ticks: u64,
    ) -> AutoSaveHandle {
        let weak: Weak<Self> = Arc::downgrade(self);
        let plugin_name = self.fs.plugin_name();
        let folder = self.folder.clone();

        let task_id = scheduler::schedule_repeating_task(delay_ticks, period_ticks, move |_server| {
            let weak = weak.clone();
            let folder = folder.clone();
            async move {
                if let Some(store) = weak.upgrade()
                    && let Err(err) = store.flush_dirty()
                {
                    tracing::error!(
                        plugin = plugin_name,
                        folder = %folder,
                        error = %err,
                        "sharded autosave flush failed"
                    );
                }
            }
        });

        AutoSaveHandle {
            task_id: Mutex::new(Some(task_id)),
        }
    }
}

/// Append-only NDJSON-логгер для высокочастотных событий (`ExaLog` и аудит).
///
/// Каждая запись пишется отдельной строкой без перезаписи всего файла.
#[derive(Debug)]
pub struct NdjsonLog<T> {
    fs: Arc<PluginFs>,
    file_name: String,
    _marker: PhantomData<fn() -> T>,
}

impl<T> NdjsonLog<T>
where
    T: Serialize + DeserializeOwned,
{
    #[must_use]
    pub fn new(fs: Arc<PluginFs>, file_name: impl Into<String>) -> Self {
        Self {
            fs,
            file_name: file_name.into(),
            _marker: PhantomData,
        }
    }

    /// Дописывает одну запись в конец лога.
    pub fn append(&self, record: &T) -> Result<SafeWrite> {
        let line = serde_json::to_string(record).map_err(|e| ExaError::Json {
            context: self.file_name.clone(),
            message: e.to_string(),
        })?;
        self.fs.append_line(&self.file_name, &line)
    }

    /// Дописывает пакет записей за один системный вызов записи.
    pub fn append_batch(&self, records: &[T]) -> Result<SafeWrite> {
        if records.is_empty() {
            return Ok(SafeWrite::Written);
        }
        let mut buf = String::with_capacity(records.len() * 64);
        for rec in records {
            let line = serde_json::to_string(rec).map_err(|e| ExaError::Json {
                context: self.file_name.clone(),
                message: e.to_string(),
            })?;
            buf.push_str(&line);
            buf.push('\n');
        }
        self.fs.append_str(&self.file_name, &buf)
    }

    /// Читает все валидные записи из NDJSON-файла (пустые и повреждённые строки пропускаются с warn).
    pub fn read_all(&self) -> Result<Vec<T>> {
        let SafeRead::Found(content) = self.fs.read_string(&self.file_name)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<T>(trimmed) {
                Ok(item) => out.push(item),
                Err(err) => {
                    tracing::warn!(
                        plugin = self.fs.plugin_name(),
                        file = %self.file_name,
                        line = idx + 1,
                        error = %err,
                        "skipping malformed NDJSON line"
                    );
                }
            }
        }
        Ok(out)
    }

    /// Потоково читает последние `limit` записей (от новых к старым), не загружая весь файл в память.
    pub fn read_tail(&self, limit: usize) -> Result<Vec<T>> {
        self.read_tail_filtered(limit, |_| true)
    }

    /// Потоково читает последние `limit` записей, прошедших `predicate` (от новых к старым).
    pub fn read_tail_filtered(
        &self,
        limit: usize,
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Result<Vec<T>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(file) = self.fs.open_read(&self.file_name)? else {
            return Ok(Vec::new());
        };

        let reader = BufReader::new(file);
        let mut ring: VecDeque<T> = VecDeque::with_capacity(limit.min(256));

        for (idx, line_res) in reader.lines().enumerate() {
            let line = line_res.map_err(|source| ExaError::Io {
                path: self.file_name.clone(),
                source,
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<T>(trimmed) {
                Ok(item) => {
                    if predicate(&item) {
                        if ring.len() == limit {
                            ring.pop_front();
                        }
                        ring.push_back(item);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        plugin = self.fs.plugin_name(),
                        file = %self.file_name,
                        line = idx + 1,
                        error = %err,
                        "skipping malformed NDJSON line"
                    );
                }
            }
        }

        let mut out: Vec<T> = ring.into_iter().collect();
        out.reverse();
        Ok(out)
    }

    /// Переносит текущий лог в архивный файл и очищает основной лог.
    pub fn rotate(&self, archive_file: &str) -> Result<bool> {
        let SafeRead::Found(content) = self.fs.read_string(&self.file_name)? else {
            return Ok(false);
        };
        if self.fs.write_string(archive_file, &content)? == SafeWrite::Written {
            let _ = self.fs.remove_file(&self.file_name)?;
            return Ok(true);
        }
        Ok(false)
    }
}

/// Хэндл запущенной задачи автосохранения. Отменяет задачу при `cancel()` или `Drop`.
#[derive(Debug)]
pub struct AutoSaveHandle {
    task_id: Mutex<Option<u32>>,
}

impl AutoSaveHandle {
    pub fn cancel(&self) {
        let task_id = self
            .task_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(id) = task_id {
            scheduler::cancel_task(id);
        }
    }
}

impl Drop for AutoSaveHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct ResetBoolOnDrop<'a>(&'a AtomicBool);

impl Drop for ResetBoolOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn serialize_json<T: Serialize>(data: &T, format: JsonFormat, ctx: &str) -> Result<String> {
    match format {
        JsonFormat::Pretty => serde_json::to_string_pretty(data),
        JsonFormat::Compact => serde_json::to_string(data),
    }
    .map_err(|e| ExaError::Json {
        context: ctx.to_owned(),
        message: e.to_string(),
    })
}

fn load_json<T: DeserializeOwned>(fs: &PluginFs, file_name: &str) -> Result<Option<T>> {
    match fs.read_string(file_name)? {
        SafeRead::NotFound | SafeRead::PermissionDenied => Ok(None),
        SafeRead::Found(raw) => {
            let parsed = serde_json::from_str::<T>(&raw).map_err(|e| ExaError::Json {
                context: file_name.to_owned(),
                message: e.to_string(),
            })?;
            Ok(Some(parsed))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
    struct PlayerWallet {
        coins: u64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct BlockEvent {
        x: i32,
        block: String,
    }

    #[test]
    fn dirty_store_tracks_revisions_and_flushes() {
        let dir = std::env::temp_dir().join(format!("exa_core_dirty_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let store = DirtyStore::<PlayerWallet>::load(Arc::clone(&fs), "wallet.json", JsonFormat::Compact);
        assert!(!store.is_dirty());

        store.mutate(|w| w.coins += 50);
        assert!(store.is_dirty());
        assert_eq!(store.flush().ok(), Some(true));
        assert!(!store.is_dirty());

        let reloaded = DirtyStore::<PlayerWallet>::load(Arc::clone(&fs), "wallet.json", JsonFormat::Compact);
        assert_eq!(reloaded.read(|w| w.coins), 50);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sharded_store_saves_and_unloads_per_player() {
        let dir = std::env::temp_dir().join(format!("exa_core_shard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let p1 = ExaUuid(0x1234);
        let store = ShardedPlayerStore::<PlayerWallet>::load(Arc::clone(&fs), "players", JsonFormat::Compact);
        assert!(store.mutate(p1, |w| w.coins = 777).is_ok());
        assert!(store.unload_player(p1).is_ok());
        assert!(store.read_cached(p1, |w| w.coins).is_none());

        assert_eq!(store.get_or_load(p1).ok(), Some(PlayerWallet { coins: 777 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ndjson_log_appends_reads_and_rotates() {
        let dir = std::env::temp_dir().join(format!("exa_core_ndjson_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let log = NdjsonLog::<BlockEvent>::new(Arc::clone(&fs), "blocks.ndjson");
        assert!(
            log.append(&BlockEvent {
                x: 1,
                block: "stone".into()
            })
            .is_ok()
        );
        assert!(
            log.append_batch(&[BlockEvent {
                x: 2,
                block: "oak_log".into()
            }])
            .is_ok()
        );

        let items = log.read_all().unwrap_or_default();
        assert_eq!(items.len(), 2);
        let tail = log.read_tail_filtered(1, |e| e.block == "stone").unwrap_or_default();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].x, 1);
        assert_eq!(log.rotate("blocks.old.ndjson").ok(), Some(true));
        assert!(log.read_all().unwrap_or_default().is_empty());
        assert!(fs.exists("blocks.old.ndjson"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}