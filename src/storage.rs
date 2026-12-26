use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::scheduler;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{ExaError, Result};
use crate::fs_safe::{PluginFs, SafeRead, SafeReadBytes, SafeWrite};
use crate::log_store::{read_file_reverse_filtered, read_forward_tail};
use crate::uuid::ExaUuid;

/// Формат сериализации JSON-хранилища (сохранён для обратной совместимости).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonFormat {
    #[default]
    Pretty,
    Compact,
}

/// Универсальный формат хранения данных (JSON или компактный бинарный `postcard`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageFormat {
    #[default]
    JsonPretty,
    JsonCompact,
    /// Компактный бинарный формат `postcard` (в 3–5 раз меньше JSON и быстрее при загрузке).
    Binary,
}

impl From<JsonFormat> for StorageFormat {
    fn from(fmt: JsonFormat) -> Self {
        match fmt {
            JsonFormat::Pretty => Self::JsonPretty,
            JsonFormat::Compact => Self::JsonCompact,
        }
    }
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
    format: StorageFormat,
    state: RwLock<StoreState<T>>,
    flushing: AtomicBool,
    write_blocked: AtomicBool,
}

impl<T> DirtyStore<T>
where
    T: Default + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    #[must_use]
    pub fn load(
        fs: Arc<PluginFs>,
        file_name: impl Into<String>,
        format: impl Into<StorageFormat>,
    ) -> Arc<Self> {
        let file_name = file_name.into();
        let format = format.into();
        let data = match load_encoded::<T>(&fs, &file_name, format) {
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
            write_blocked: AtomicBool::new(false),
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
            let bytes = serialize_encoded(&guard.data, self.format, &self.file_name)?;
            (guard.revision, bytes)
        };

        let (snap_rev, bytes) = snapshot;
        match self.fs.write_bytes_atomic(&self.file_name, &bytes)? {
            SafeWrite::Written => {
                self.write_blocked.store(false, Ordering::Relaxed);
                let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
                guard.saved_revision = snap_rev;
                Ok(true)
            }
            SafeWrite::PermissionDenied => {
                self.write_blocked.store(true, Ordering::Relaxed);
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
                    && !store.write_blocked.load(Ordering::Relaxed)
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

        AutoSaveHandle::from_task_id(task_id)
    }
}

/// Шардированное по-игроковое хранилище (`<folder>/<uuid>.json` или `.bin`).
///
/// Инвариант блокировок (строго без дедлоков): `io_lock` всегда берётся **до** `entries`.
/// Горячие пути (`read_cached`, hit в `get_or_load` и `mutate_if`) не берут `io_lock`.
#[derive(Debug)]
pub struct ShardedPlayerStore<T> {
    fs: Arc<PluginFs>,
    folder: String,
    format: StorageFormat,
    created_at: Instant,
    entries: RwLock<HashMap<ExaUuid, ShardedEntry<T>>>,
    io_lock: Mutex<()>,
    flushing: AtomicBool,
    write_blocked: AtomicBool,
}

#[derive(Debug)]
struct ShardedEntry<T> {
    data: T,
    revision: u64,
    saved_revision: u64,
    /// Миллисекунды от `ShardedPlayerStore::created_at` (обновляется под `read()`-локом!).
    last_access_ms: AtomicU64,
}

impl<T> ShardedPlayerStore<T>
where
    T: Default + Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    #[must_use]
    pub fn load(
        fs: Arc<PluginFs>,
        folder: impl Into<String>,
        format: impl Into<StorageFormat>,
    ) -> Arc<Self> {
        Arc::new(Self {
            fs,
            folder: folder.into().trim_end_matches(['/', '\\']).to_owned(),
            format: format.into(),
            created_at: Instant::now(),
            entries: RwLock::new(HashMap::new()),
            io_lock: Mutex::new(()),
            flushing: AtomicBool::new(false),
            write_blocked: AtomicBool::new(false),
        })
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        self.created_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn ext(&self) -> &'static str {
        match self.format {
            StorageFormat::Binary => "bin",
            StorageFormat::JsonPretty | StorageFormat::JsonCompact => "json",
        }
    }

    fn rel_path(&self, uuid: ExaUuid) -> String {
        format!("{}/{uuid}.{}", self.folder, self.ext())
    }

    #[must_use]
    pub fn cached_len(&self) -> usize {
        self.entries.read().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Возвращает список всех UUID, для которых на диске существует файл в `folder`.
    pub fn list_persisted_uuids(&self) -> Result<Vec<ExaUuid>> {
        let suffix = format!(".{}", self.ext());
        let files = self.fs.list_files_in(&self.folder)?;
        let mut out = Vec::with_capacity(files.len());
        for path in files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(stem) = name.strip_suffix(&suffix)
                && let Some(uuid) = ExaUuid::parse(stem)
            {
                out.push(uuid);
            }
        }
        Ok(out)
    }

    pub fn get_or_load(&self, uuid: ExaUuid) -> Result<T> {
        if let Some(cached) = self.read_cached(uuid, Clone::clone) {
            return Ok(cached);
        }

        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = self.read_cached(uuid, Clone::clone) {
            return Ok(cached);
        }

        let rel = self.rel_path(uuid);
        let loaded = load_encoded::<T>(&self.fs, &rel, self.format)?.unwrap_or_default();
        let now = self.now_ms();

        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(uuid).or_insert_with(|| ShardedEntry {
            data: loaded,
            revision: 0,
            saved_revision: 0,
            last_access_ms: AtomicU64::new(now),
        });
        entry.last_access_ms.store(now, Ordering::Relaxed);
        Ok(entry.data.clone())
    }

    /// Читает кэшированную запись строго под `read()`-локом (без эксклюзивного `write()`-лока).
    pub fn read_cached<R>(&self, uuid: ExaUuid, f: impl FnOnce(&T) -> R) -> Option<R> {
        let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let entry = map.get(&uuid)?;
        entry.last_access_ms.store(self.now_ms(), Ordering::Relaxed);
        Some(f(&entry.data))
    }

    pub fn mutate<R>(&self, uuid: ExaUuid, f: impl FnOnce(&mut T) -> R) -> Result<R> {
        self.mutate_if(uuid, |data| (f(data), true))
    }

    /// Атомарно мутирует запись игрока (при отсутствии в RAM загружает с диска под `io_lock`
    /// и применяет мутацию в той же критической секции, исключая гонку затирания с `unload_player`/`evict_idle`).
    pub fn mutate_if<R>(&self, uuid: ExaUuid, f: impl FnOnce(&mut T) -> (R, bool)) -> Result<R> {
        // Быстрый путь: запись уже в памяти — 1 write-лок без io_lock и без дискового I/O.
        {
            let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = map.get_mut(&uuid) {
                entry.last_access_ms.store(self.now_ms(), Ordering::Relaxed);
                let (res, changed) = f(&mut entry.data);
                if changed {
                    entry.revision = entry.revision.wrapping_add(1);
                }
                return Ok(res);
            }
        }

        // Холодный путь: сериализуем загрузку относительно unload_player/evict_idle через io_lock.
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = map.get_mut(&uuid) {
                entry.last_access_ms.store(self.now_ms(), Ordering::Relaxed);
                let (res, changed) = f(&mut entry.data);
                if changed {
                    entry.revision = entry.revision.wrapping_add(1);
                }
                return Ok(res);
            }
        }

        let rel = self.rel_path(uuid);
        let loaded = load_encoded::<T>(&self.fs, &rel, self.format)?.unwrap_or_default();
        let now = self.now_ms();

        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(uuid).or_insert_with(|| ShardedEntry {
            data: loaded,
            revision: 0,
            saved_revision: 0,
            last_access_ms: AtomicU64::new(now),
        });
        entry.last_access_ms.store(now, Ordering::Relaxed);
        let (res, changed) = f(&mut entry.data);
        if changed {
            entry.revision = entry.revision.wrapping_add(1);
        }
        Ok(res)
    }

    /// Немедленно сбрасывает на диск одного конкретного игрока (если у него есть несохранённые изменения).
    /// Удобно для атомарного коммита переводов в связке с `AtomicTransferWal`.
    pub fn flush_player(&self, uuid: ExaUuid) -> Result<bool> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.flush_player_locked(uuid)
    }

    fn flush_player_locked(&self, uuid: ExaUuid) -> Result<bool> {
        let rel = self.rel_path(uuid);
        let snapshot = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            match map.get(&uuid) {
                Some(entry) if entry.revision != entry.saved_revision => {
                    Some((entry.revision, serialize_encoded(&entry.data, self.format, &rel)?))
                }
                _ => None,
            }
        };

        let Some((snap_rev, bytes)) = snapshot else {
            return Ok(false);
        };

        match self.fs.write_bytes_atomic(&rel, &bytes)? {
            SafeWrite::Written => {
                self.write_blocked.store(false, Ordering::Relaxed);
                let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
                if let Some(entry) = map.get_mut(&uuid) {
                    entry.saved_revision = snap_rev;
                }
                Ok(true)
            }
            SafeWrite::PermissionDenied => {
                self.write_blocked.store(true, Ordering::Relaxed);
                Ok(false)
            }
        }
    }

    pub fn flush_dirty(&self) -> Result<usize> {
        self.flush_dirty_budget(usize::MAX)
    }

    /// Сбрасывает не более `max_files` грязных файлов за один вызов (защита от лаг-спайков на тике).
    pub fn flush_dirty_budget(&self, max_files: usize) -> Result<usize> {
        if max_files == 0 || self.flushing.swap(true, Ordering::AcqRel) {
            return Ok(0);
        }
        let _reset = ResetBoolOnDrop(&self.flushing);

        let dirty_uuids: Vec<ExaUuid> = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            map.iter()
                .filter(|(_, e)| e.revision != e.saved_revision)
                .take(max_files)
                .map(|(&uuid, _)| uuid)
                .collect()
        };

        let mut saved_count = 0usize;
        for uuid in dirty_uuids {
            let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
            if self.flush_player_locked(uuid)? {
                saved_count += 1;
            } else if self.write_blocked.load(Ordering::Relaxed) {
                break;
            }
        }
        Ok(saved_count)
    }

    pub fn unload_player(&self, uuid: ExaUuid) -> Result<()> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let rel = self.rel_path(uuid);

        let snapshot = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            match map.get(&uuid) {
                Some(entry) if entry.revision != entry.saved_revision => {
                    Some((entry.revision, serialize_encoded(&entry.data, self.format, &rel)?))
                }
                Some(_) => None,
                None => return Ok(()),
            }
        };

        if let Some((snap_rev, bytes)) = snapshot {
            match self.fs.write_bytes_atomic(&rel, &bytes)? {
                SafeWrite::Written => {
                    self.write_blocked.store(false, Ordering::Relaxed);
                    let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
                    if let Some(entry) = map.get_mut(&uuid) {
                        if entry.revision == snap_rev {
                            map.remove(&uuid);
                        } else {
                            entry.saved_revision = snap_rev;
                        }
                    }
                }
                SafeWrite::PermissionDenied => {
                    // При отсутствии прав записи сохраняем несохранённые данные в RAM
                    self.write_blocked.store(true, Ordering::Relaxed);
                }
            }
        } else {
            let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = map.get(&uuid)
                && entry.revision == entry.saved_revision
            {
                map.remove(&uuid);
            }
        }
        Ok(())
    }

    pub fn evict_idle(&self, max_idle: Duration) -> Result<usize> {
        let now_ms = self.now_ms();
        let max_idle_ms = max_idle.as_millis().min(u128::from(u64::MAX)) as u64;
        let stale_uuids: Vec<ExaUuid> = {
            let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
            map.iter()
                .filter(|(_, e)| {
                    now_ms.saturating_sub(e.last_access_ms.load(Ordering::Relaxed)) >= max_idle_ms
                })
                .map(|(&uuid, _)| uuid)
                .collect()
        };

        let mut evicted = 0usize;
        for uuid in stale_uuids {
            // Перепроверяем время доступа перед выгрузкой (могли успеть обратиться).
            let still_stale = {
                let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
                map.get(&uuid).is_some_and(|e| {
                    self.now_ms()
                        .saturating_sub(e.last_access_ms.load(Ordering::Relaxed))
                        >= max_idle_ms
                })
            };
            if still_stale {
                self.unload_player(uuid)?;
                evicted += 1;
            }
        }
        Ok(evicted)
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
        self.start_autosave_with_options(delay_ticks, period_ticks, usize::MAX, None)
    }

    /// Запускает автосохранение с опциональным бюджетом файлов на тик и авто-выгрузкой неактивных записей.
    #[must_use]
    pub fn start_autosave_with_options(
        self: &Arc<Self>,
        delay_ticks: u64,
        period_ticks: u64,
        max_files_per_tick: usize,
        max_idle_evict: Option<Duration>,
    ) -> AutoSaveHandle {
        let weak: Weak<Self> = Arc::downgrade(self);
        let plugin_name = self.fs.plugin_name();
        let folder = self.folder.clone();

        let task_id = scheduler::schedule_repeating_task(delay_ticks, period_ticks, move |_server| {
            let weak = weak.clone();
            let folder = folder.clone();
            async move {
                if let Some(store) = weak.upgrade()
                    && !store.write_blocked.load(Ordering::Relaxed)
                {
                    if let Err(err) = store.flush_dirty_budget(max_files_per_tick) {
                        tracing::error!(
                            plugin = plugin_name,
                            folder = %folder,
                            error = %err,
                            "sharded autosave flush failed"
                        );
                    }
                    if let Some(max_idle) = max_idle_evict
                        && let Err(err) = store.evict_idle(max_idle)
                    {
                        tracing::error!(
                            plugin = plugin_name,
                            folder = %folder,
                            error = %err,
                            "sharded autosave evict_idle failed"
                        );
                    }
                }
            }
        });

        AutoSaveHandle::from_task_id(task_id)
    }
}

/// Простой append-only NDJSON-логгер (для лёгких журналов).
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

    pub fn append(&self, record: &T) -> Result<SafeWrite> {
        let line = serde_json::to_string(record).map_err(|e| ExaError::Json {
            context: self.file_name.clone(),
            message: e.to_string(),
        })?;
        self.fs.append_line(&self.file_name, &line)
    }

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

    pub fn read_tail(&self, limit: usize) -> Result<Vec<T>> {
        self.read_tail_filtered(limit, |_| true)
    }

    /// Потоково читает с конца файла последние `limit` записей, прошедших `predicate`.
    pub fn read_tail_filtered(
        &self,
        limit: usize,
        predicate: impl FnMut(&T) -> bool,
    ) -> Result<Vec<T>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        read_forward_tail(&self.fs, &self.file_name, limit, predicate)
    }

    /// Потоково читает с конца файла со смещением `skip` и лимитом `limit`.
    pub fn query_filtered(
        &self,
        skip: usize,
        limit: usize,
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Result<Vec<T>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(limit.min(256));
        let mut skipped = 0usize;
        read_file_reverse_filtered(
            &self.fs,
            &self.file_name,
            64 * 1024,
            &mut skipped,
            skip,
            limit,
            &mut predicate,
            &mut out,
        )?;
        Ok(out)
    }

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
    #[must_use]
    pub const fn from_task_id(task_id: u32) -> Self {
        Self {
            task_id: Mutex::new(Some(task_id)),
        }
    }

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

fn serialize_encoded<T: Serialize>(data: &T, format: StorageFormat, ctx: &str) -> Result<Vec<u8>> {
    match format {
        StorageFormat::JsonPretty => serde_json::to_vec_pretty(data).map_err(|e| ExaError::Json {
            context: ctx.to_owned(),
            message: e.to_string(),
        }),
        StorageFormat::JsonCompact => serde_json::to_vec(data).map_err(|e| ExaError::Json {
            context: ctx.to_owned(),
            message: e.to_string(),
        }),
        StorageFormat::Binary => postcard::to_allocvec(data).map_err(|e| ExaError::Codec {
            context: ctx.to_owned(),
            message: e.to_string(),
        }),
    }
}

fn load_encoded<T: DeserializeOwned>(
    fs: &PluginFs,
    file_name: &str,
    format: StorageFormat,
) -> Result<Option<T>> {
    match format {
        StorageFormat::JsonPretty | StorageFormat::JsonCompact => match fs.read_string(file_name)? {
            SafeRead::NotFound | SafeRead::PermissionDenied => Ok(None),
            SafeRead::Found(raw) => {
                let parsed = serde_json::from_str::<T>(&raw).map_err(|e| ExaError::Json {
                    context: file_name.to_owned(),
                    message: e.to_string(),
                })?;
                Ok(Some(parsed))
            }
        },
        StorageFormat::Binary => match fs.read_bytes(file_name)? {
            SafeReadBytes::NotFound | SafeReadBytes::PermissionDenied => Ok(None),
            SafeReadBytes::Found(bytes) => {
                let parsed = postcard::from_bytes::<T>(&bytes).map_err(|e| ExaError::Codec {
                    context: file_name.to_owned(),
                    message: e.to_string(),
                })?;
                Ok(Some(parsed))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
    struct PlayerWallet {
        coins: u64,
        tag: String,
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
    fn binary_postcard_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("exa_core_bin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let store = DirtyStore::<PlayerWallet>::load(Arc::clone(&fs), "wallet.bin", StorageFormat::Binary);
        store.mutate(|w| {
            w.coins = 999_999;
            w.tag = "vip".into();
        });
        assert_eq!(store.flush().ok(), Some(true));

        let reloaded = DirtyStore::<PlayerWallet>::load(Arc::clone(&fs), "wallet.bin", StorageFormat::Binary);
        assert_eq!(reloaded.snapshot(), PlayerWallet { coins: 999_999, tag: "vip".into() });

        let p1 = ExaUuid(0xABCD);
        let sharded = ShardedPlayerStore::<PlayerWallet>::load(Arc::clone(&fs), "players_bin", StorageFormat::Binary);
        assert!(sharded.mutate(p1, |w| w.coins = 123).is_ok());
        assert!(sharded.unload_player(p1).is_ok());
        assert_eq!(sharded.get_or_load(p1).ok().map(|w| w.coins), Some(123));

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

        assert_eq!(store.get_or_load(p1).ok(), Some(PlayerWallet { coins: 777, tag: String::new() }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sharded_store_flush_player_budget_and_cold_mutate() {
        let dir = std::env::temp_dir().join(format!("exa_core_shard_v5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let p1 = ExaUuid(0xAAAA);
        let p2 = ExaUuid(0xBBBB);
        let store = ShardedPlayerStore::<PlayerWallet>::load(
            Arc::clone(&fs),
            "wallets",
            StorageFormat::Binary,
        );

        assert!(store.mutate(p1, |w| w.coins = 500).is_ok());
        assert!(store.mutate(p2, |w| w.coins = 900).is_ok());
        assert_eq!(store.flush_player(p1).ok(), Some(true));
        assert_eq!(store.flush_player(p1).ok(), Some(false));
        assert_eq!(store.flush_dirty_budget(1).ok(), Some(1));

        // Выгружаем p1 и мутируем на холодном пути — данные не должны затереться T::default()
        assert!(store.unload_player(p1).is_ok());
        assert_eq!(
            store.mutate_if(p1, |w| {
                w.coins += 250;
                (w.coins, true)
            }).ok(),
            Some(750)
        );
        assert_eq!(store.read_cached(p1, |w| w.coins), Some(750));

        let mut listed = store.list_persisted_uuids().unwrap_or_default();
        listed.sort();
        assert_eq!(listed, vec![p1, p2]);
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