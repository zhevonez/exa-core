use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::error::{ExaError, Result};
use crate::fs_safe::{PluginFs, SafeReadBytes, SafeWrite};
use crate::money::Money;
use crate::time_fmt::unix_timestamp_secs;
use crate::uuid::ExaUuid;

const WAL_FRAME_MAGIC: u8 = 0xEA;
const WAL_HEADER_LEN: usize = 9; // [magic: u8][len: u32 BE][crc32: u32 BE]
const MAX_WAL_RECORD_BYTES: usize = 64 * 1024;

/// Незавершённый перевод, извлечённый из WAL при восстановлении после краша.
///
/// Содержит идемпотентные целевые балансы `from_after` и `to_after`, благодаря чему
/// повторное применение (roll-forward) безопасно независимо от того, успел ли один из
/// шардов сохраниться на диск до падения сервера.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingTransfer {
    pub tx_id: u64,
    pub ts_secs: u64,
    pub from: ExaUuid,
    pub to: ExaUuid,
    pub amount: Money,
    pub fee: Money,
    pub from_after: Money,
    pub to_after: Money,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum WalRecord {
    Begin(PendingTransfer),
    Commit { tx_id: u64 },
    Abort { tx_id: u64 },
}

#[derive(Debug, Default)]
struct WalState {
    in_flight: HashSet<u64>,
    committed_since_compact: usize,
}

/// Легковесный бинарный Write-Ahead Log (WAL) с контрольной суммой CRC32 для атомарных
/// переводов между шардированными файлами игроков (`ShardedPlayerStore`).
///
/// Протокол работы:
/// 1. На старте плагина вызовите [`Self::recover_pending`] — если есть незавершённые переводы,
///    идемпотентно установите `from_after` / `to_after`, сбросьте шарды и вызовите [`Self::checkpoint`].
/// 2. При каждом переводе используйте [`Self::execute_transfer`] (или пару `begin` -> apply+flush -> `commit`/`abort`).
/// 3. По достижении `compact_threshold` (когда нет активных in-flight переводов) файл WAL
///    автоматически сжимается, чтобы не расти бесконечно.
#[derive(Debug)]
pub struct AtomicTransferWal {
    fs: Arc<PluginFs>,
    file_name: String,
    compact_threshold: usize,
    next_tx_id: AtomicU64,
    state: Mutex<WalState>,
    io_lock: Mutex<()>,
}

impl AtomicTransferWal {
    /// Открывает (или создаёт при первой записи) журнал WAL по относительному пути `file_name`
    /// (например, `"transfers.wal"`).
    #[must_use]
    pub fn open(
        fs: Arc<PluginFs>,
        file_name: impl Into<String>,
        compact_threshold: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            fs,
            file_name: file_name.into(),
            compact_threshold: compact_threshold.max(16),
            next_tx_id: AtomicU64::new(1),
            state: Mutex::new(WalState::default()),
            io_lock: Mutex::new(()),
        })
    }

    /// Читает файл WAL, проверяет CRC32 каждого фрейма (безопасно игнорируя оборванный хвост
    /// после аварийного отключения питания) и возвращает незавершённые переводы в порядке `tx_id`.
    ///
    /// Также синхронизирует внутренний генератор `next_tx_id`, чтобы новые ID были строго монотонны.
    pub fn recover_pending(&self) -> Result<Vec<PendingTransfer>> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = match self.fs.read_bytes(&self.file_name)? {
            SafeReadBytes::Found(b) => b,
            SafeReadBytes::NotFound | SafeReadBytes::PermissionDenied => return Ok(Vec::new()),
        };

        let mut pending: BTreeMap<u64, PendingTransfer> = BTreeMap::new();
        let mut max_tx_id: u64 = 0;
        let mut cursor = 0usize;
        let mut valid_prefix_end = 0usize;

        while cursor + WAL_HEADER_LEN <= bytes.len() {
            if bytes[cursor] != WAL_FRAME_MAGIC {
                tracing::warn!(
                    plugin = self.fs.plugin_name(),
                    file = %self.file_name,
                    offset = cursor,
                    "corrupted WAL frame magic; truncating torn tail"
                );
                break;
            }
            let payload_len = u32::from_be_bytes([
                bytes[cursor + 1],
                bytes[cursor + 2],
                bytes[cursor + 3],
                bytes[cursor + 4],
            ]) as usize;
            let expected_crc = u32::from_be_bytes([
                bytes[cursor + 5],
                bytes[cursor + 6],
                bytes[cursor + 7],
                bytes[cursor + 8],
            ]);

            if payload_len == 0
                || payload_len > MAX_WAL_RECORD_BYTES
                || cursor + WAL_HEADER_LEN + payload_len > bytes.len()
            {
                tracing::warn!(
                    plugin = self.fs.plugin_name(),
                    file = %self.file_name,
                    offset = cursor,
                    "incomplete WAL frame at tail; ignoring torn write"
                );
                break;
            }

            let payload = &bytes[cursor + WAL_HEADER_LEN..cursor + WAL_HEADER_LEN + payload_len];
            if crc32_ieee(payload) != expected_crc {
                tracing::warn!(
                    plugin = self.fs.plugin_name(),
                    file = %self.file_name,
                    offset = cursor,
                    "WAL frame CRC32 mismatch; ignoring torn tail"
                );
                break;
            }

            let Ok(rec) = postcard::from_bytes::<WalRecord>(payload) else {
                tracing::warn!(
                    plugin = self.fs.plugin_name(),
                    file = %self.file_name,
                    offset = cursor,
                    "failed to decode WAL record; ignoring torn tail"
                );
                break;
            };

            match rec {
                WalRecord::Begin(tx) => {
                    max_tx_id = max_tx_id.max(tx.tx_id);
                    pending.insert(tx.tx_id, tx);
                }
                WalRecord::Commit { tx_id } | WalRecord::Abort { tx_id } => {
                    max_tx_id = max_tx_id.max(tx_id);
                    pending.remove(&tx_id);
                }
            }

            cursor += WAL_HEADER_LEN + payload_len;
            valid_prefix_end = cursor;
        }

        if max_tx_id > 0 {
            self.next_tx_id
                .fetch_max(max_tx_id.saturating_add(1), Ordering::SeqCst);
        }

        // Если хвост файла был битым — аккуратно усекаем его до последней валидной записи.
        if valid_prefix_end < bytes.len() {
            let _ = self
                .fs
                .write_bytes_atomic(&self.file_name, &bytes[..valid_prefix_end])?;
        }

        let recovered: Vec<PendingTransfer> = pending.into_values().collect();
        if recovered.is_empty() && !bytes.is_empty() {
            // Все транзакции из предыдущей сессии завершены — очищаем файл WAL.
            let _ = self.fs.write_bytes_atomic(&self.file_name, &[])?;
        }
        Ok(recovered)
    }

    /// Фиксирует начало перевода в WAL и возвращает уникальный `tx_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &self,
        from: ExaUuid,
        to: ExaUuid,
        amount: Money,
        fee: Money,
        from_after: Money,
        to_after: Money,
        reason: impl Into<String>,
    ) -> Result<u64> {
        let tx_id = self.next_tx_id.fetch_add(1, Ordering::SeqCst);
        let record = WalRecord::Begin(PendingTransfer {
            tx_id,
            ts_secs: unix_timestamp_secs(),
            from,
            to,
            amount,
            fee,
            from_after,
            to_after,
            reason: reason.into(),
        });

        let frame = encode_frame(&record, &self.file_name)?;
        {
            let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = self.fs.append_bytes(&self.file_name, &frame)?;
        }

        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight.insert(tx_id);
        Ok(tx_id)
    }

    /// Фиксирует успешное завершение перевода (вызывать после сброса обоих шардов).
    pub fn commit(&self, tx_id: u64) -> Result<()> {
        self.finish(tx_id, WalRecord::Commit { tx_id })
    }

    /// Фиксирует отмену перевода до применения изменений.
    pub fn abort(&self, tx_id: u64) -> Result<()> {
        self.finish(tx_id, WalRecord::Abort { tx_id })
    }

    fn finish(&self, tx_id: u64, record: WalRecord) -> Result<()> {
        let frame = encode_frame(&record, &self.file_name)?;
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self.fs.append_bytes(&self.file_name, &frame)?;

        let should_compact = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.in_flight.remove(&tx_id);
            st.committed_since_compact += 1;
            if st.in_flight.is_empty() && st.committed_since_compact >= self.compact_threshold {
                st.committed_since_compact = 0;
                true
            } else {
                false
            }
        };

        if should_compact {
            let _ = self.fs.write_bytes_atomic(&self.file_name, &[])?;
        }
        Ok(())
    }

    /// Выполняет перевод в обёртке WAL: `begin` -> `apply_and_flush(tx_id)` -> `commit` (или `abort` при ошибке).
    #[allow(clippy::too_many_arguments)]
    pub fn execute_transfer<F, R>(
        &self,
        from: ExaUuid,
        to: ExaUuid,
        amount: Money,
        fee: Money,
        from_after: Money,
        to_after: Money,
        reason: impl Into<String>,
        apply_and_flush: F,
    ) -> Result<(u64, R)>
    where
        F: FnOnce(u64) -> Result<R>,
    {
        let tx_id = self.begin(from, to, amount, fee, from_after, to_after, reason)?;
        match apply_and_flush(tx_id) {
            Ok(result) => {
                self.commit(tx_id)?;
                Ok((tx_id, result))
            }
            Err(err) => {
                if let Err(abort_err) = self.abort(tx_id) {
                    tracing::error!(
                        plugin = self.fs.plugin_name(),
                        tx_id,
                        error = %abort_err,
                        "failed to write WAL abort record"
                    );
                }
                Err(err)
            }
        }
    }

    /// Очищает файл WAL после полной синхронизации всех шардов (`flush_dirty` / после `recover_pending`).
    /// Безопасно откажется от очистки, если в памяти есть активные in-flight переводы.
    pub fn checkpoint(&self) -> Result<bool> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let can_clear = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.in_flight.is_empty() {
                st.committed_since_compact = 0;
                true
            } else {
                false
            }
        };

        if !can_clear {
            return Ok(false);
        }
        Ok(self.fs.write_bytes_atomic(&self.file_name, &[])? == SafeWrite::Written)
    }
}

fn encode_frame(record: &WalRecord, ctx: &str) -> Result<Vec<u8>> {
    let payload = postcard::to_allocvec(record).map_err(|e| ExaError::Codec {
        context: ctx.to_owned(),
        message: e.to_string(),
    })?;
    let payload_len = u32::try_from(payload.len()).map_err(|_| ExaError::Codec {
        context: ctx.to_owned(),
        message: "WAL record exceeds u32::MAX bytes".to_owned(),
    })?;
    let crc = crc32_ieee(&payload);

    let mut frame = Vec::with_capacity(WAL_HEADER_LEN + payload.len());
    frame.push(WAL_FRAME_MAGIC);
    frame.extend_from_slice(&payload_len.to_be_bytes());
    frame.extend_from_slice(&crc.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Стандартный CRC32 (IEEE 802.3, полином `0xEDB8_8320`) без внешних зависимостей.
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_recovers_uncommitted_and_ignores_torn_tail() {
        let dir = std::env::temp_dir().join(format!("exa_core_wal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let wal = AtomicTransferWal::open(Arc::clone(&fs), "transfers.wal", 32);
        let a = ExaUuid(10);
        let b = ExaUuid(20);

        // Завершённый перевод #1
        let (tx1, ()) = wal
            .execute_transfer(
                a,
                b,
                Money(500),
                Money(0),
                Money(500),
                Money(500),
                "pay",
                |_id| Ok(()),
            )
            .unwrap();
        assert_eq!(tx1, 1);

        // Незавершённый перевод #2 (имитация краша до commit)
        let tx2 = wal
            .begin(a, b, Money(200), Money(10), Money(290), Money(700), "taxed")
            .unwrap();
        assert_eq!(tx2, 2);

        // Имитируем оборванную запись (torn write) в хвосте файла
        let _ = fs.append_bytes("transfers.wal", &[WAL_FRAME_MAGIC, 0, 0, 0, 99, 1, 2]);

        // Перезапуск плагина -> восстановление
        let wal_restarted = AtomicTransferWal::open(Arc::clone(&fs), "transfers.wal", 32);
        let pending = wal_restarted.recover_pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].tx_id, 2);
        assert_eq!(pending[0].from_after, Money(290));
        assert_eq!(pending[0].to_after, Money(700));
        assert_eq!(pending[0].fee, Money(10));

        // После checkpoint файл WAL пуст, а следующий tx_id строго > 2
        assert_eq!(wal_restarted.checkpoint().ok(), Some(true));
        let tx3 = wal_restarted
            .begin(a, b, Money(10), Money(0), Money(280), Money(710), "next")
            .unwrap();
        assert_eq!(tx3, 3);
        assert!(wal_restarted.commit(tx3).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
