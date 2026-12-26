use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use pumpkin_plugin_api::scheduler;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{ExaError, Result};
use crate::fs_safe::PluginFs;
use crate::storage::AutoSaveHandle;
use crate::time_fmt::{format_utc_date, unix_timestamp_secs};

const REVERSE_CHUNK_BYTES: usize = 64 * 1024;
const MAX_NDJSON_LINE_BYTES: usize = 2 * 1024 * 1024;

/// Политика ротации файлов NDJSON-лога.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogRotation {
    /// Один файл без ротации (`"audit.ndjson"`).
    None { file_name: String },
    /// По датам UTC (`"<dir>/<prefix>2026-12-14.ndjson"`).
    Daily { dir: String, prefix: String },
    /// По размеру файла (`"<file_name>"`, архивы `"<stem>.1.ndjson"`, ...).
    MaxSize {
        file_name: String,
        max_bytes: u64,
        max_archives: usize,
    },
    /// По датам и дополнительно по размеру внутри дня (`"<dir>/<prefix>2026-12-14.ndjson"`).
    DailyAndMaxSize {
        dir: String,
        prefix: String,
        max_bytes: u64,
        max_archives: usize,
    },
}

/// Буферизованный высоконагруженный NDJSON-логгер.
///
/// `push()` / `push_batch()` **никогда не выполняют синхронный дисковый I/O** — только кладут
/// записи в `VecDeque` в памяти. Сброс на диск выполняется исключительно фоновым тикером
/// [`Self::start_autoflush`] либо явным вызовом [`Self::flush`] / [`Self::flush_budget`].
///
/// Инвариант блокировок: `io_lock` всегда берётся **до** `buffer`.
#[derive(Debug)]
pub struct BufferedNdjsonLog<T> {
    fs: Arc<PluginFs>,
    rotation: LogRotation,
    max_buffer: usize,
    buffer: Mutex<VecDeque<T>>,
    flush_recommended: AtomicBool,
    overflow_warned: AtomicBool,
    io_lock: Mutex<()>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> BufferedNdjsonLog<T>
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    #[must_use]
    pub fn new(fs: Arc<PluginFs>, rotation: LogRotation, max_buffer: usize) -> Arc<Self> {
        let max_buffer = max_buffer.max(1);
        Arc::new(Self {
            fs,
            rotation,
            max_buffer,
            buffer: Mutex::new(VecDeque::with_capacity(max_buffer.min(1024))),
            flush_recommended: AtomicBool::new(false),
            overflow_warned: AtomicBool::new(false),
            io_lock: Mutex::new(()),
            _marker: PhantomData,
        })
    }

    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Возвращает `true`, если буфер достиг порога `max_buffer` и ожидает фонового сброса.
    #[must_use]
    pub fn is_flush_recommended(&self) -> bool {
        self.flush_recommended.load(Ordering::Relaxed)
    }

    /// Добавляет запись в буфер в памяти (O(1), без дискового I/O).
    pub fn push(&self, record: T) {
        let len = {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push_back(record);
            guard.len()
        };
        self.check_watermarks(len);
    }

    /// Добавляет сразу несколько записей в буфер в памяти (без дискового I/O).
    pub fn push_batch(&self, records: impl IntoIterator<Item = T>) {
        let len = {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extend(records);
            guard.len()
        };
        self.check_watermarks(len);
    }

    fn check_watermarks(&self, len: usize) {
        if len >= self.max_buffer {
            self.flush_recommended.store(true, Ordering::Relaxed);
            if len >= self.max_buffer.saturating_mul(4)
                && !self.overflow_warned.swap(true, Ordering::Relaxed)
            {
                tracing::warn!(
                    plugin = self.fs.plugin_name(),
                    buffered = len,
                    max_buffer = self.max_buffer,
                    "BufferedNdjsonLog exceeded 4x max_buffer; ensure start_autoflush() or periodic flush() is active"
                );
            }
        }
    }

    /// Принудительно сбрасывает весь накопленный буфер на диск. Возвращает число записанных строк.
    pub fn flush(&self) -> Result<usize> {
        self.flush_budget(usize::MAX)
    }

    /// Сбрасывает не более `max_records` старейших записей из буфера на диск (ограничение нагрузки на тик).
    pub fn flush_budget(&self, max_records: usize) -> Result<usize> {
        if max_records == 0 {
            return Ok(0);
        }

        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let batch: Vec<T> = {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_empty() {
                self.flush_recommended.store(false, Ordering::Relaxed);
                self.overflow_warned.store(false, Ordering::Relaxed);
                return Ok(0);
            }
            let take = guard.len().min(max_records);
            let out: Vec<T> = guard.drain(..take).collect();
            if guard.len() < self.max_buffer {
                self.flush_recommended.store(false, Ordering::Relaxed);
                self.overflow_warned.store(false, Ordering::Relaxed);
            }
            out
        };

        let count = batch.len();
        if let Err(err) = self.write_batch_locked(&batch) {
            // Возвращаем незаписанные записи в начало очереди, чтобы не терять данные при временном сбое I/O.
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            for item in batch.into_iter().rev() {
                guard.push_front(item);
            }
            self.flush_recommended.store(true, Ordering::Relaxed);
            return Err(err);
        }
        Ok(count)
    }

    /// Принудительный сброс в `on_unload` (ошибки логируются).
    pub fn flush_on_unload(&self) {
        if let Err(err) = self.flush() {
            tracing::error!(
                plugin = self.fs.plugin_name(),
                error = %err,
                "failed to flush BufferedNdjsonLog during on_unload"
            );
        }
    }

    /// Запускает периодический сброс буфера через `scheduler`.
    #[must_use]
    pub fn start_autoflush(
        self: &Arc<Self>,
        delay_ticks: u64,
        period_ticks: u64,
    ) -> AutoSaveHandle {
        self.start_autoflush_budget(delay_ticks, period_ticks, usize::MAX)
    }

    /// Запускает периодический сброс с ограничением `max_records_per_tick` за один тик.
    #[must_use]
    pub fn start_autoflush_budget(
        self: &Arc<Self>,
        delay_ticks: u64,
        period_ticks: u64,
        max_records_per_tick: usize,
    ) -> AutoSaveHandle {
        let weak: Weak<Self> = Arc::downgrade(self);
        let plugin_name = self.fs.plugin_name();

        let task_id = scheduler::schedule_repeating_task(delay_ticks, period_ticks, move |_server| {
            let weak = weak.clone();
            async move {
                if let Some(log) = weak.upgrade()
                    && let Err(err) = log.flush_budget(max_records_per_tick)
                {
                    tracing::error!(
                        plugin = plugin_name,
                        error = %err,
                        "BufferedNdjsonLog autoflush failed"
                    );
                }
            }
        });

        AutoSaveHandle::from_task_id(task_id)
    }

    /// Потоково ищет записи с конца логов (от самых новых к самым старым),
    /// поддерживая `skip` и `limit` без загрузки всего файла в память.
    pub fn query_filtered(
        &self,
        skip: usize,
        limit: usize,
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Result<Vec<T>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        // Сбрасываем буфер перед чтением, чтобы файлы были консистентны по порядку.
        self.flush()?;

        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let files = self.collect_files_newest_first(None)?;

        let mut out = Vec::with_capacity(limit.min(256));
        let mut skipped = 0usize;

        for rel in files {
            read_file_reverse_filtered(
                &self.fs,
                &rel,
                REVERSE_CHUNK_BYTES,
                &mut skipped,
                skip,
                limit,
                &mut predicate,
                &mut out,
            )?;
            if out.len() >= limit {
                break;
            }
        }

        Ok(out)
    }

    fn write_batch_locked(&self, batch: &[T]) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }

        let target_rel = self.active_file_rel();
        let mut buf = String::with_capacity(batch.len() * 80);
        for rec in batch {
            let line = serde_json::to_string(rec).map_err(|e| ExaError::Json {
                context: target_rel.clone(),
                message: e.to_string(),
            })?;
            buf.push_str(&line);
            buf.push('\n');
        }

        self.maybe_rotate(&target_rel, buf.len() as u64)?;
        let _ = self.fs.append_str(&target_rel, &buf)?;
        Ok(())
    }

    fn active_file_rel(&self) -> String {
        match &self.rotation {
            LogRotation::None { file_name } | LogRotation::MaxSize { file_name, .. } => {
                file_name.clone()
            }
            LogRotation::Daily { dir, prefix }
            | LogRotation::DailyAndMaxSize { dir, prefix, .. } => {
                let date = format_utc_date(unix_timestamp_secs());
                let clean_dir = dir.trim_end_matches(['/', '\\']);
                if clean_dir.is_empty() {
                    format!("{prefix}{date}.ndjson")
                } else {
                    format!("{clean_dir}/{prefix}{date}.ndjson")
                }
            }
        }
    }

    fn maybe_rotate(&self, active_rel: &str, incoming_bytes: u64) -> Result<()> {
        let (max_bytes, max_archives) = match &self.rotation {
            LogRotation::MaxSize {
                max_bytes,
                max_archives,
                ..
            }
            | LogRotation::DailyAndMaxSize {
                max_bytes,
                max_archives,
                ..
            } => (*max_bytes, *max_archives),
            LogRotation::None { .. } | LogRotation::Daily { .. } => return Ok(()),
        };

        if max_bytes == 0 {
            return Ok(());
        }

        let Some(cur_size) = self.fs.file_size(active_rel)? else {
            return Ok(());
        };
        if cur_size == 0 || cur_size.saturating_add(incoming_bytes) <= max_bytes {
            return Ok(());
        }

        if max_archives == 0 {
            let _ = self.fs.remove_file(active_rel)?;
            return Ok(());
        }

        let oldest = archive_rel_name(active_rel, max_archives);
        let _ = self.fs.remove_file(&oldest)?;

        for idx in (1..max_archives).rev() {
            let src = archive_rel_name(active_rel, idx);
            let dst = archive_rel_name(active_rel, idx + 1);
            let _ = self.fs.remove_file(&dst)?;
            let _ = self.fs.rename(&src, &dst)?;
        }

        let first_archive = archive_rel_name(active_rel, 1);
        let _ = self.fs.remove_file(&first_archive)?;
        let _ = self.fs.rename(active_rel, &first_archive)?;
        Ok(())
    }

    fn collect_files_newest_first(&self, min_date_inclusive: Option<&str>) -> Result<Vec<String>> {
        match &self.rotation {
            LogRotation::None { file_name } => Ok(vec![file_name.clone()]),
            LogRotation::MaxSize {
                file_name,
                max_archives,
                ..
            } => {
                let mut out = Vec::with_capacity(max_archives + 1);
                if self.fs.exists(file_name) {
                    out.push(file_name.clone());
                }
                for idx in 1..=*max_archives {
                    let arch = archive_rel_name(file_name, idx);
                    if self.fs.exists(&arch) {
                        out.push(arch);
                    }
                }
                Ok(out)
            }
            LogRotation::Daily { dir, prefix }
            | LogRotation::DailyAndMaxSize { dir, prefix, .. } => {
                let clean_dir = dir.trim_end_matches(['/', '\\']);
                let paths = self.fs.list_files_in(clean_dir)?;
                let mut parsed: Vec<(String, usize, String)> = Vec::new();

                for p in paths {
                    let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if let Some((date_str, arch_num)) = parse_daily_filename(fname, prefix) {
                        if let Some(min_d) = min_date_inclusive
                            && date_str < min_d
                        {
                            continue;
                        }
                        let rel = if clean_dir.is_empty() {
                            fname.to_owned()
                        } else {
                            format!("{clean_dir}/{fname}")
                        };
                        parsed.push((date_str.to_owned(), arch_num, rel));
                    }
                }

                // Сортировка: свежая дата первой, внутри даты: активный (0), затем .1, .2, ...
                parsed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                Ok(parsed.into_iter().map(|(_, _, rel)| rel).collect())
            }
        }
    }
}

impl<T> BufferedNdjsonLog<T>
where
    T: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    /// Потоково ищет записи с конца, сначала проверяя буфер в памяти (без записи на диск!),
    /// а для `Daily`/`DailyAndMaxSize` ротаций отсекая файлы строго старше `min_unix_secs`.
    pub fn query_since(
        &self,
        min_unix_secs: u64,
        skip: usize,
        limit: usize,
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Result<Vec<T>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut out = Vec::with_capacity(limit.min(256));
        let mut skipped = 0usize;

        // Берём io_lock ДО чтения buffer (строгий порядок io_lock -> buffer),
        // чтобы параллельный flush() не смог породить дубли или пропуск записей.
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);

        {
            let guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            for item in guard.iter().rev() {
                if predicate(item) {
                    if skipped < skip {
                        skipped += 1;
                    } else {
                        out.push(item.clone());
                        if out.len() >= limit {
                            return Ok(out);
                        }
                    }
                }
            }
        }

        let min_date = format_utc_date(min_unix_secs.saturating_sub(86_400));
        let files = self.collect_files_newest_first(Some(&min_date))?;

        for rel in files {
            read_file_reverse_filtered(
                &self.fs,
                &rel,
                REVERSE_CHUNK_BYTES,
                &mut skipped,
                skip,
                limit,
                &mut predicate,
                &mut out,
            )?;
            if out.len() >= limit {
                break;
            }
        }

        Ok(out)
    }
}

fn archive_rel_name(active_rel: &str, index: usize) -> String {
    if let Some(stem) = active_rel.strip_suffix(".ndjson") {
        format!("{stem}.{index}.ndjson")
    } else {
        format!("{active_rel}.{index}")
    }
}

fn is_yyyy_mm_dd(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn parse_daily_filename<'a>(fname: &'a str, prefix: &str) -> Option<(&'a str, usize)> {
    let rest = fname.strip_prefix(prefix)?.strip_suffix(".ndjson")?;
    if is_yyyy_mm_dd(rest) {
        return Some((rest, 0));
    }
    if let Some((date_part, num_part)) = rest.split_once('.')
        && is_yyyy_mm_dd(date_part)
        && let Ok(num) = num_part.parse::<usize>()
    {
        return Some((date_part, num));
    }
    None
}

/// Потоковое чтение NDJSON-файла блоками с конца (`SeekFrom::End` -> `0`)
/// с остановкой сразу по достижении `limit`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_file_reverse_filtered<T: DeserializeOwned>(
    fs: &PluginFs,
    rel_path: &str,
    chunk_size: usize,
    skipped: &mut usize,
    skip: usize,
    limit: usize,
    predicate: &mut impl FnMut(&T) -> bool,
    out: &mut Vec<T>,
) -> Result<()> {
    if out.len() >= limit {
        return Ok(());
    }
    let Some(mut file) = fs.open_read(rel_path)? else {
        return Ok(());
    };

    let file_len = file
        .metadata()
        .map_err(|source| ExaError::Io {
            path: rel_path.to_owned(),
            source,
        })?
        .len();
    if file_len == 0 {
        return Ok(());
    }

    let step = chunk_size.max(64);
    let mut pos = file_len;
    let mut carry: Vec<u8> = Vec::new();
    let mut chunk_buf: Vec<u8> = Vec::with_capacity(step);
    let mut combined: Vec<u8> = Vec::with_capacity(step + 256);

    while pos > 0 && out.len() < limit {
        let read_len = pos.min(step as u64) as usize;
        pos -= read_len as u64;

        file.seek(SeekFrom::Start(pos)).map_err(|source| ExaError::Io {
            path: rel_path.to_owned(),
            source,
        })?;

        chunk_buf.resize(read_len, 0);
        file.read_exact(&mut chunk_buf)
            .map_err(|source| ExaError::Io {
                path: rel_path.to_owned(),
                source,
            })?;

        combined.clear();
        combined.extend_from_slice(&chunk_buf);
        combined.extend_from_slice(&carry);
        carry.clear();

        let mut end = combined.len();
        for idx in (0..combined.len()).rev() {
            if combined[idx] == b'\n' {
                let raw_line = &combined[idx + 1..end];
                if process_reverse_line(
                    fs.plugin_name(),
                    rel_path,
                    raw_line,
                    skipped,
                    skip,
                    limit,
                    predicate,
                    out,
                ) {
                    return Ok(());
                }
                end = idx;
            }
        }

        if pos == 0 {
            let raw_line = &combined[0..end];
            let _ = process_reverse_line(
                fs.plugin_name(),
                rel_path,
                raw_line,
                skipped,
                skip,
                limit,
                predicate,
                out,
            );
        } else if end > MAX_NDJSON_LINE_BYTES {
            tracing::warn!(
                plugin = fs.plugin_name(),
                file = rel_path,
                bytes = end,
                "NDJSON line exceeded 2 MiB safety cap; discarding corrupted segment"
            );
            carry.clear();
        } else {
            carry.extend_from_slice(&combined[0..end]);
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_reverse_line<T: DeserializeOwned>(
    plugin_name: &str,
    rel_path: &str,
    raw_bytes: &[u8],
    skipped: &mut usize,
    skip: usize,
    limit: usize,
    predicate: &mut impl FnMut(&T) -> bool,
    out: &mut Vec<T>,
) -> bool {
    let trimmed_bytes = raw_bytes.strip_suffix(b"\r").unwrap_or(raw_bytes);
    if trimmed_bytes.is_empty() {
        return false;
    }

    let Ok(line_str) = std::str::from_utf8(trimmed_bytes) else {
        tracing::warn!(plugin = plugin_name, file = rel_path, "skipping non-UTF8 NDJSON line");
        return false;
    };

    let trimmed = line_str.trim();
    if trimmed.is_empty() {
        return false;
    }

    match serde_json::from_str::<T>(trimmed) {
        Ok(item) => {
            if predicate(&item) {
                if *skipped < skip {
                    *skipped += 1;
                } else {
                    out.push(item);
                    if out.len() >= limit {
                        return true;
                    }
                }
            }
        }
        Err(err) => {
            tracing::warn!(
                plugin = plugin_name,
                file = rel_path,
                error = %err,
                "skipping malformed NDJSON line"
            );
        }
    }
    false
}

/// Удобный вспомогательный буфер для чтения последних N строк (для мелких логов).
pub(crate) fn read_forward_tail<T: DeserializeOwned>(
    fs: &PluginFs,
    rel_path: &str,
    limit: usize,
    mut predicate: impl FnMut(&T) -> bool,
) -> Result<Vec<T>> {
    let mut ring: VecDeque<T> = VecDeque::with_capacity(limit.min(256));
    let mut dummy_skip = 0usize;
    let mut tmp = Vec::new();
    read_file_reverse_filtered(
        fs,
        rel_path,
        REVERSE_CHUNK_BYTES,
        &mut dummy_skip,
        0,
        limit,
        &mut predicate,
        &mut tmp,
    )?;
    for item in tmp {
        ring.push_back(item);
    }
    Ok(ring.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct LogRec {
        id: u32,
        tag: String,
    }

    #[test]
    fn reverse_chunk_reader_handles_small_chunks_and_pagination() {
        let dir = std::env::temp_dir().join(format!("exa_core_rev_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let mut content = String::new();
        for i in 1..=10 {
            let tag = if i % 2 == 0 { "even" } else { "odd" };
            content.push_str(&format!("{{\"id\":{i},\"tag\":\"{tag}\"}}\n"));
        }
        let _ = fs.write_string("test.ndjson", &content);

        // Тестируем крошечными 64-байтными чанками (разрезает строки посередине!)
        let mut out = Vec::new();
        let mut skipped = 0usize;
        let res = read_file_reverse_filtered::<LogRec>(
            &fs,
            "test.ndjson",
            64,
            &mut skipped,
            1,
            2,
            &mut |r| r.tag == "even",
            &mut out,
        );
        assert!(res.is_ok());
        // Чётные с конца: 10, 8, 6, 4, 2 -> skip 1 (10) -> [8, 6]
        assert_eq!(out.iter().map(|r| r.id).collect::<Vec<_>>(), vec![8, 6]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn buffered_log_flushes_rotates_by_size_and_queries() {
        let dir = std::env::temp_dir().join(format!("exa_core_buflog_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let log = BufferedNdjsonLog::new(
            Arc::clone(&fs),
            LogRotation::MaxSize {
                file_name: "events.ndjson".into(),
                max_bytes: 80,
                max_archives: 2,
            },
            3,
        );

        for i in 1..=7 {
            log.push(LogRec {
                id: i,
                tag: "break".into(),
            });
        }
        // push() никогда не делает синхронный I/O: все 7 записей остаются в буфере до явного flush.
        assert_eq!(log.buffered_len(), 7);
        assert!(log.is_flush_recommended());
        assert!(!fs.exists("events.ndjson"));

        assert_eq!(log.flush_budget(3).ok(), Some(3));
        assert_eq!(log.buffered_len(), 4);
        assert_eq!(log.flush().ok(), Some(4));
        assert_eq!(log.buffered_len(), 0);
        assert!(!log.is_flush_recommended());

        let latest = log.query_filtered(0, 4, |_| true).unwrap_or_default();
        assert_eq!(latest.iter().map(|r| r.id).collect::<Vec<_>>(), vec![7, 6, 5, 4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sorts_daily_and_archive_files_correctly() {
        assert_eq!(parse_daily_filename("2026-12-14.ndjson", ""), Some(("2026-12-14", 0)));
        assert_eq!(parse_daily_filename("2026-12-14.2.ndjson", ""), Some(("2026-12-14", 2)));
        assert_eq!(parse_daily_filename("log-2026-12-14.1.ndjson", "log-"), Some(("2026-12-14", 1)));
        assert_eq!(parse_daily_filename("latest_log.ndjson", ""), None);
    }

    #[test]
    fn query_since_reads_memory_buffer_and_prunes_old_daily_files() {
        let dir = std::env::temp_dir().join(format!("exa_core_qsince_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let _ = fs.write_string("logs/2020-01-01.ndjson", "{\"id\":1,\"tag\":\"old\"}\n");
        let _ = fs.write_string("logs/2026-12-14.ndjson", "{\"id\":2,\"tag\":\"disk\"}\n");

        let log = BufferedNdjsonLog::new(
            Arc::clone(&fs),
            LogRotation::Daily {
                dir: "logs".into(),
                prefix: String::new(),
            },
            10,
        );
        log.push(LogRec { id: 3, tag: "mem".into() });

        // 2026-12-14 00:00:00 UTC ~= 1_797_206_400; отсекает 2020-01-01 и читает буфер без flush
        let res = log.query_since(1_797_206_400, 0, 10, |_| true).unwrap_or_default();
        assert_eq!(res.iter().map(|r| r.id).collect::<Vec<_>>(), vec![3, 2]);
        assert_eq!(log.buffered_len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}