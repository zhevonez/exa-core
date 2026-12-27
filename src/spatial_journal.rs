use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

use pumpkin_plugin_api::scheduler;
use serde::{Deserialize, Serialize};

use crate::error::{ExaError, Result};
use crate::fs_safe::{PluginFs, SafeWrite};
use crate::storage::{AutoSaveHandle, DirtyStore, StorageFormat};
use crate::time_fmt::unix_timestamp_secs;
use crate::uuid::ExaUuid;

/// Фиксированный размер одной бинарной записи журнала в байтах.
///
/// Формат (big-endian, 32 байта):
/// - `0..8`:   `ts_secs: u64`
/// - `8..12`:  `x: i32`
/// - `12..16`: `y: i32`
/// - `16..20`: `z: i32`
/// - `20..24`: `actor_id: u32`
/// - `24..28`: `target_id: u32`
/// - `28`:     `action: u8`
/// - `29`:     `flags: u8`
/// - `30..32`: `reserved: u16`
pub const JOURNAL_RECORD_SIZE: usize = 32;

/// Сдвиг координат блока в координаты региона: `x >> 9` (512×512 блоков = 32×32 чанка, как Anvil `.mca`).
pub const REGION_COORD_SHIFT: i32 = 9;

/// Размер буфера обратного чтения (64 KiB = ровно 2048 записей, без разрывов на границе чанка).
const REVERSE_SCAN_BYTES: usize = 64 * 1024;

/// Размер чанка чтения при очистке старых записей (`prune_older_than`).
const PRUNE_CHUNK_BYTES: usize = 64 * 1024;

/// Вычисляет координаты региона `(rx, rz)` для блока `(x, z)`.
#[must_use]
pub const fn region_coords(x: i32, z: i32) -> (i32, i32) {
    (x >> REGION_COORD_SHIFT, z >> REGION_COORD_SHIFT)
}

/// Нормализует имя мира в безопасное имя подкаталога без path traversal (`..`, `/`, `\`, `:`).
#[must_use]
pub fn sanitize_world_name(world: &str) -> String {
    let trimmed = world.trim();
    if trimmed.is_empty() {
        return "default".to_owned();
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().all(|c| c == '_') {
        "default".to_owned()
    } else {
        out
    }
}

/// Компактная фиксированная запись пространственного журнала (32 байта на диске).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalRecord {
    pub ts_secs: u64,
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub actor_id: u32,
    pub target_id: u32,
    pub action: u8,
    pub flags: u8,
}

impl JournalRecord {
    /// Кодирует запись в фиксированный 32-байтный big-endian фрейм.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; JOURNAL_RECORD_SIZE] {
        let ts = self.ts_secs.to_be_bytes();
        let x = self.x.to_be_bytes();
        let y = self.y.to_be_bytes();
        let z = self.z.to_be_bytes();
        let actor = self.actor_id.to_be_bytes();
        let target = self.target_id.to_be_bytes();
        [
            ts[0], ts[1], ts[2], ts[3], ts[4], ts[5], ts[6], ts[7],
            x[0], x[1], x[2], x[3],
            y[0], y[1], y[2], y[3],
            z[0], z[1], z[2], z[3],
            actor[0], actor[1], actor[2], actor[3],
            target[0], target[1], target[2], target[3],
            self.action,
            self.flags,
            0,
            0,
        ]
    }

    /// Декодирует запись из 32-байтного среза.
    #[must_use]
    pub fn from_slice(raw: &[u8]) -> Option<Self> {
        if raw.len() != JOURNAL_RECORD_SIZE {
            return None;
        }
        Some(Self {
            ts_secs: u64::from_be_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]),
            x: i32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]),
            y: i32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
            z: i32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]),
            actor_id: u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]),
            target_id: u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]),
            action: raw[28],
            flags: raw[29],
        })
    }

    #[inline]
    fn matches_point_raw(raw: &[u8], x: i32, y: i32, z: i32) -> bool {
        let rx = i32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if rx != x {
            return false;
        }
        let rz = i32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
        if rz != z {
            return false;
        }
        let ry = i32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        ry == y
    }
}

/// Интернированный источник события (игрок по UUID или системный актор вроде `#explosion`, `#fire`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum JournalActor {
    Player(ExaUuid),
    System(String),
}

/// Параметры радиусного/фильтрующего запроса по журналу.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadiusQuery {
    pub cx: i32,
    pub cy: i32,
    pub cz: i32,
    /// Кубический радиус (`[cx-r..=cx+r, cy-r..=cy+r, cz-r..=cz+r]`).
    /// Если `None` — сканируются регион-файлы указанного мира (в пределах `max_regions`/`max_scan_bytes`).
    pub radius: Option<i32>,
    /// Минимальный Unix timestamp (`record.ts_secs >= since_secs`). `0` — без ограничения.
    pub since_secs: u64,
    /// Опциональный фильтр по интернированному `actor_id`.
    pub actor_id: Option<u32>,
    /// Опциональный фильтр по списку `target_id` (пустой вектор = любой блок/цель).
    pub target_ids: Vec<u32>,
    /// Битовая маска разрешённых `action` (`1u64 << (action & 63)`). `u64::MAX` — все действия.
    pub action_mask: u64,
    /// Ограничение на число сканируемых файлов регионов за один запрос (защита TPS при `r:global`).
    pub max_regions: Option<usize>,
    /// Ограничение на суммарный объём чтения с диска в байтах за один запрос (защита TPS).
    pub max_scan_bytes: Option<u64>,
    pub skip: usize,
    pub limit: usize,
}

impl RadiusQuery {
    /// Создаёт базовый запрос вокруг `(cx, cy, cz)` с заданным радиусом и лимитом.
    #[must_use]
    pub const fn new(cx: i32, cy: i32, cz: i32, radius: Option<i32>, limit: usize) -> Self {
        Self {
            cx,
            cy,
            cz,
            radius,
            since_secs: 0,
            actor_id: None,
            target_ids: Vec::new(),
            action_mask: u64::MAX,
            max_regions: None,
            max_scan_bytes: None,
            skip: 0,
            limit,
        }
    }

    /// Проверяет, подходит ли запись под фильтры запроса.
    #[inline]
    #[must_use]
    pub fn matches(&self, rec: &JournalRecord) -> bool {
        if rec.ts_secs < self.since_secs {
            return false;
        }
        if let Some(actor) = self.actor_id
            && rec.actor_id != actor
        {
            return false;
        }
        if !self.target_ids.is_empty() && !self.target_ids.contains(&rec.target_id) {
            return false;
        }
        let bit = 1u64 << (u32::from(rec.action) & 63);
        if (self.action_mask & bit) == 0 {
            return false;
        }
        if let Some(r) = self.radius {
            let r64 = i64::from(r.max(0));
            if (i64::from(rec.x) - i64::from(self.cx)).abs() > r64
                || (i64::from(rec.y) - i64::from(self.cy)).abs() > r64
                || (i64::from(rec.z) - i64::from(self.cz)).abs() > r64
            {
                return false;
            }
        }
        true
    }
}

/// Расширенный результат радиусного запроса с флагом срабатывания лимита сканирования.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadiusQueryReport {
    pub records: Vec<JournalRecord>,
    pub regions_scanned: usize,
    pub bytes_scanned: u64,
    pub scan_limit_hit: bool,
}

/// Статистика пространственного журнала (для `/status`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalStats {
    pub buffered_records: usize,
    pub region_files: usize,
    pub worlds: usize,
    pub total_disk_bytes: u64,
    pub total_disk_records: u64,
    pub interned_actors: usize,
    pub interned_symbols: usize,
}

/// Результат очистки старых записей (`prune_older_than`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneStats {
    pub removed_records: u64,
    pub kept_records: u64,
    pub files_rewritten: usize,
    pub files_removed: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ActorTableData {
    /// 1-based таблица акторов (`actor_id = index + 1`). `0` зарезервирован как неизвестный.
    entries: Vec<JournalActor>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SymbolTableData {
    /// 1-based таблица символов (`target_id = index + 1`). `0` зарезервирован как пустой.
    entries: Vec<String>,
}

#[derive(Debug)]
struct ActorTable {
    store: Arc<DirtyStore<ActorTableData>>,
    to_id: RwLock<HashMap<JournalActor, u32>>,
}

impl ActorTable {
    fn load(fs: Arc<PluginFs>, rel_path: String) -> Self {
        let store = DirtyStore::<ActorTableData>::load(fs, rel_path, StorageFormat::Binary);
        let map = store.read(|data| {
            let mut m = HashMap::with_capacity(data.entries.len());
            for (idx, actor) in data.entries.iter().enumerate() {
                if let Ok(id) = u32::try_from(idx + 1) {
                    m.insert(actor.clone(), id);
                }
            }
            m
        });
        Self {
            store,
            to_id: RwLock::new(map),
        }
    }

    fn intern(&self, actor: JournalActor) -> u32 {
        {
            let guard = self.to_id.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(&id) = guard.get(&actor) {
                return id;
            }
        }

        let mut guard = self.to_id.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(&id) = guard.get(&actor) {
            return id;
        }
        let id = self.store.mutate(|data| {
            data.entries.push(actor.clone());
            u32::try_from(data.entries.len()).unwrap_or(u32::MAX)
        });
        guard.insert(actor, id);
        id
    }

    fn lookup(&self, actor: &JournalActor) -> Option<u32> {
        let guard = self.to_id.read().unwrap_or_else(PoisonError::into_inner);
        guard.get(actor).copied()
    }

    fn resolve(&self, id: u32) -> Option<JournalActor> {
        let idx = usize::try_from(id.checked_sub(1)?).ok()?;
        self.store.read(|data| data.entries.get(idx).cloned())
    }

    fn len(&self) -> usize {
        self.to_id.read().unwrap_or_else(PoisonError::into_inner).len()
    }

    fn flush_if_dirty(&self) -> Result<bool> {
        self.store.flush()
    }

    fn flush_on_unload(&self) {
        self.store.flush_on_unload();
    }
}

#[derive(Debug)]
struct SymbolTable {
    store: Arc<DirtyStore<SymbolTableData>>,
    to_id: RwLock<HashMap<String, u32>>,
}

impl SymbolTable {
    fn load(fs: Arc<PluginFs>, rel_path: String) -> Self {
        let store = DirtyStore::<SymbolTableData>::load(fs, rel_path, StorageFormat::Binary);
        let map = store.read(|data| {
            let mut m = HashMap::with_capacity(data.entries.len());
            for (idx, sym) in data.entries.iter().enumerate() {
                if let Ok(id) = u32::try_from(idx + 1) {
                    m.insert(sym.clone(), id);
                }
            }
            m
        });
        Self {
            store,
            to_id: RwLock::new(map),
        }
    }

    fn intern(&self, symbol: &str) -> u32 {
        let trimmed = symbol.trim();
        if trimmed.is_empty() {
            return 0;
        }
        {
            let guard = self.to_id.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(&id) = guard.get(trimmed) {
                return id;
            }
        }

        let owned = trimmed.to_owned();
        let mut guard = self.to_id.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(&id) = guard.get(owned.as_str()) {
            return id;
        }
        let id = self.store.mutate(|data| {
            data.entries.push(owned.clone());
            u32::try_from(data.entries.len()).unwrap_or(u32::MAX)
        });
        guard.insert(owned, id);
        id
    }

    fn resolve(&self, id: u32) -> Option<String> {
        let idx = usize::try_from(id.checked_sub(1)?).ok()?;
        self.store.read(|data| data.entries.get(idx).cloned())
    }

    fn lookup(&self, symbol: &str) -> Option<u32> {
        let trimmed = symbol.trim();
        if trimmed.is_empty() {
            return None;
        }
        let guard = self.to_id.read().unwrap_or_else(PoisonError::into_inner);
        guard.get(trimmed).copied()
    }

    fn lookup_matching(&self, pattern: &str) -> Vec<u32> {
        let needle = pattern.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let needle_short = needle.strip_prefix("minecraft:").unwrap_or(&needle);
        let guard = self.to_id.read().unwrap_or_else(PoisonError::into_inner);
        let mut ids = Vec::new();
        for (sym, &id) in guard.iter() {
            let sym_lower = sym.to_ascii_lowercase();
            let sym_short = sym_lower.strip_prefix("minecraft:").unwrap_or(&sym_lower);
            let matched = if let Some(suffix) = needle_short.strip_prefix('*') {
                sym_short.ends_with(suffix)
            } else if let Some(prefix) = needle_short.strip_suffix('*') {
                sym_short.starts_with(prefix)
            } else {
                sym_lower == needle || sym_short == needle_short
            };
            if matched {
                ids.push(id);
            }
        }
        ids
    }

    fn len(&self) -> usize {
        self.to_id.read().unwrap_or_else(PoisonError::into_inner).len()
    }

    fn flush_if_dirty(&self) -> Result<bool> {
        self.store.flush()
    }

    fn flush_on_unload(&self) {
        self.store.flush_on_unload();
    }
}

#[derive(Debug, Clone)]
struct BufferedEntry {
    world: String,
    record: JournalRecord,
}

/// Регионно-секционированный бинарный пространственный журнал событий.
///
/// Хранит события в компактных фиксированных 32-байтных записях по пути
/// `<root_dir>/<world>/r.<rx>.<rz>.bin`, где `rx = x >> 9`, `rz = z >> 9` (регион 32×32 чанка),
/// а идентификаторы игроков, системных акторов и блоков интернирует в компактные бинарные таблицы
/// `actors.bin` и `symbols.bin` (`StorageFormat::Binary`).
///
/// Гарантии производительности и надёжности:
/// - [`Self::record`] и [`Self::record_at`] работают за **O(1) в памяти без дискового I/O**.
/// - Сброс на диск выполняется фоново через [`Self::start_autoflush_budget`] или явно через [`Self::flush`].
/// - Инвариант блокировок: `io_lock` всегда берётся **до** `buffer` (исключает гонки и дубликаты при чтении).
/// - [`Self::query_block`] читает только буфер + **один** файл региона `r.<rx>.<rz>.bin` с конца чанками по 64 KiB.
#[derive(Debug)]
pub struct SpatialJournal {
    fs: Arc<PluginFs>,
    root_dir: String,
    max_buffer: usize,
    actors: ActorTable,
    symbols: SymbolTable,
    buffer: Mutex<VecDeque<BufferedEntry>>,
    flush_recommended: AtomicBool,
    overflow_warned: AtomicBool,
    io_lock: Mutex<()>,
}

impl SpatialJournal {
    /// Открывает (или создаёт) пространственный журнал в подкаталоге `root_dir` (например, `"journal"`).
    #[must_use]
    pub fn open(fs: Arc<PluginFs>, root_dir: impl Into<String>, max_buffer: usize) -> Arc<Self> {
        let root = root_dir.into().trim_matches('/').to_owned();
        let root_dir = if root.is_empty() {
            "journal".to_owned()
        } else {
            root
        };
        let max_buffer = max_buffer.max(64);
        let actors = ActorTable::load(Arc::clone(&fs), format!("{root_dir}/actors.bin"));
        let symbols = SymbolTable::load(Arc::clone(&fs), format!("{root_dir}/symbols.bin"));

        Arc::new(Self {
            fs,
            root_dir,
            max_buffer,
            actors,
            symbols,
            buffer: Mutex::new(VecDeque::with_capacity(max_buffer.min(2048))),
            flush_recommended: AtomicBool::new(false),
            overflow_warned: AtomicBool::new(false),
            io_lock: Mutex::new(()),
        })
    }

    #[must_use]
    pub fn root_dir(&self) -> &str {
        &self.root_dir
    }

    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    #[must_use]
    pub fn is_flush_recommended(&self) -> bool {
        self.flush_recommended.load(Ordering::Relaxed)
    }

    /// Интернирует игрока по UUID (O(1) read-lock на попадании в кэш).
    #[must_use]
    pub fn intern_player(&self, uuid: ExaUuid) -> u32 {
        self.actors.intern(JournalActor::Player(uuid))
    }

    /// Интернирует системный источник (например, `"#explosion"`, `"#fire"`, `"#world"`).
    #[must_use]
    pub fn intern_system(&self, name: &str) -> u32 {
        self.actors.intern(JournalActor::System(name.to_owned()))
    }

    /// Ищет `actor_id` игрока без добавления новой записи в таблицу.
    #[must_use]
    pub fn lookup_player_id(&self, uuid: ExaUuid) -> Option<u32> {
        self.actors.lookup(&JournalActor::Player(uuid))
    }

    /// Ищет `actor_id` системного актора без добавления новой записи в таблицу.
    #[must_use]
    pub fn lookup_system_id(&self, name: &str) -> Option<u32> {
        self.actors.lookup(&JournalActor::System(name.to_owned()))
    }

    /// Разрешает `actor_id` обратно в `JournalActor`.
    #[must_use]
    pub fn resolve_actor(&self, actor_id: u32) -> Option<JournalActor> {
        self.actors.resolve(actor_id)
    }

    /// Интернирует строковый символ (например, `"minecraft:chest"`).
    #[must_use]
    pub fn intern_symbol(&self, symbol: &str) -> u32 {
        self.symbols.intern(symbol)
    }

    /// Ищет `target_id` символа без добавления новой записи в таблицу.
    #[must_use]
    pub fn lookup_symbol_id(&self, symbol: &str) -> Option<u32> {
        self.symbols.lookup(symbol)
    }

    /// Ищет все `target_id` символов, совпадающих с именем или wildcard-паттерном
    /// (`"diamond_ore"`, `"minecraft:chest"`, `"*_door"`), без добавления в таблицу.
    #[must_use]
    pub fn lookup_symbol_ids_matching(&self, pattern: &str) -> Vec<u32> {
        self.symbols.lookup_matching(pattern)
    }

    /// Разрешает `target_id` обратно в строку.
    #[must_use]
    pub fn resolve_symbol(&self, target_id: u32) -> Option<String> {
        self.symbols.resolve(target_id)
    }

    /// Записывает событие с текущим Unix-временем в буфер памяти (O(1), строго без дискового I/O).
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        world: &str,
        x: i32,
        y: i32,
        z: i32,
        actor_id: u32,
        action: u8,
        target_id: u32,
    ) {
        self.record_with_flags(world, x, y, z, actor_id, action, target_id, 0);
    }

    /// Записывает событие с текущим Unix-временем и дополнительным 1-байтным полем `flags`
    /// (например, количество предметов воронки или номер слота стойки брони).
    #[allow(clippy::too_many_arguments)]
    pub fn record_with_flags(
        &self,
        world: &str,
        x: i32,
        y: i32,
        z: i32,
        actor_id: u32,
        action: u8,
        target_id: u32,
        flags: u8,
    ) {
        self.record_at(
            world,
            JournalRecord {
                ts_secs: unix_timestamp_secs(),
                x,
                y,
                z,
                actor_id,
                target_id,
                action,
                flags,
            },
        );
    }

    /// Записывает готовую запись `JournalRecord` в буфер памяти (O(1), строго без дискового I/O).
    pub fn record_at(&self, world: &str, record: JournalRecord) {
        let safe_world = sanitize_world_name(world);
        let len = {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push_back(BufferedEntry {
                world: safe_world,
                record,
            });
            guard.len()
        };
        self.check_watermarks(len);
    }

    /// Пакетно записывает набор событий одного мира в буфер памяти (строго без дискового I/O).
    pub fn record_batch(&self, world: &str, records: impl IntoIterator<Item = JournalRecord>) {
        let safe_world = sanitize_world_name(world);
        let len = {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            for record in records {
                guard.push_back(BufferedEntry {
                    world: safe_world.clone(),
                    record,
                });
            }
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
                    "SpatialJournal exceeded 4x max_buffer; ensure start_autoflush_budget() is active"
                );
            }
        }
    }

    /// Сбрасывает все накопленные записи и интернированные таблицы на диск.
    pub fn flush(&self) -> Result<usize> {
        self.flush_budget(usize::MAX)
    }

    /// Сбрасывает не более `max_records` старейших записей, группируя их по `(world, rx, rz)`.
    ///
    /// Сначала сбрасывает `actors.bin` и `symbols.bin` (если они dirty), чтобы на диске никогда
    /// не оказалось записей со ссылками на несохранённые ID.
    pub fn flush_budget(&self, max_records: usize) -> Result<usize> {
        if max_records == 0 {
            return Ok(0);
        }

        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);

        // Всегда синхронизируем таблицы интернирования до записи фреймов.
        let _ = self.actors.flush_if_dirty()?;
        let _ = self.symbols.flush_if_dirty()?;

        let batch: Vec<BufferedEntry> = {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_empty() {
                self.flush_recommended.store(false, Ordering::Relaxed);
                self.overflow_warned.store(false, Ordering::Relaxed);
                return Ok(0);
            }
            let take = guard.len().min(max_records);
            let drained: Vec<BufferedEntry> = guard.drain(..take).collect();
            if guard.len() < self.max_buffer {
                self.flush_recommended.store(false, Ordering::Relaxed);
                self.overflow_warned.store(false, Ordering::Relaxed);
            }
            drained
        };

        // Группируем по (world, rx, rz), сохраняя порядок добавления внутри каждого файла региона.
        let mut grouped: HashMap<(String, i32, i32), Vec<BufferedEntry>> = HashMap::new();
        for entry in batch {
            let (rx, rz) = region_coords(entry.record.x, entry.record.z);
            grouped
                .entry((entry.world.clone(), rx, rz))
                .or_default()
                .push(entry);
        }

        let mut written_count = 0usize;
        let mut failed_entries: Vec<BufferedEntry> = Vec::new();
        let mut first_error: Option<ExaError> = None;

        for ((world, rx, rz), entries) in grouped {
            if first_error.is_some() {
                failed_entries.extend(entries);
                continue;
            }

            let mut bytes = Vec::with_capacity(entries.len() * JOURNAL_RECORD_SIZE);
            for e in &entries {
                bytes.extend_from_slice(&e.record.to_bytes());
            }

            let rel_path = self.region_rel_path(&world, rx, rz);
            match self.fs.append_bytes(&rel_path, &bytes) {
                Ok(SafeWrite::Written | SafeWrite::PermissionDenied) => {
                    written_count += entries.len();
                }
                Err(err) => {
                    first_error = Some(err);
                    failed_entries.extend(entries);
                }
            }
        }

        if let Some(err) = first_error {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            for item in failed_entries.into_iter().rev() {
                guard.push_front(item);
            }
            self.flush_recommended.store(true, Ordering::Relaxed);
            return Err(err);
        }

        Ok(written_count)
    }

    /// Запускает фоновый тикер автосброса с ограничением записей за один тик.
    #[must_use]
    pub fn start_autoflush_budget(
        self: &Arc<Self>,
        delay_ticks: u64,
        period_ticks: u64,
        max_records_per_tick: usize,
    ) -> AutoSaveHandle {
        let weak: Weak<Self> = Arc::downgrade(self);
        let plugin_name = self.fs.plugin_name();

        let task_id =
            scheduler::schedule_repeating_task(delay_ticks.max(1), period_ticks.max(1), move |_| {
                let weak = weak.clone();
                async move {
                    if let Some(journal) = weak.upgrade()
                        && let Err(err) = journal.flush_budget(max_records_per_tick)
                    {
                        tracing::error!(
                            plugin = plugin_name,
                            error = %err,
                            "SpatialJournal autoflush failed"
                        );
                    }
                }
            });

        AutoSaveHandle::from_task_id(task_id)
    }

    /// Принудительный сброс буфера и интернированных таблиц при `on_unload`.
    pub fn flush_on_unload(&self) {
        if let Err(err) = self.flush() {
            tracing::error!(
                plugin = self.fs.plugin_name(),
                error = %err,
                "failed to flush SpatialJournal during on_unload"
            );
        }
        self.actors.flush_on_unload();
        self.symbols.flush_on_unload();
    }

    /// Точечный запрос истории конкретного блока `(world, x, y, z)` от самых новых к старым.
    ///
    /// Сканирует сначала in-memory буфер в обратном порядке, а затем (при необходимости) читает
    /// с конца **только один** регион-файл `r.<rx>.<rz>.bin` чанками по 64 KiB без аллокаций
    /// на неподходящие записи.
    pub fn query_block(
        &self,
        world: &str,
        x: i32,
        y: i32,
        z: i32,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<JournalRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let safe_world = sanitize_world_name(world);
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);

        let mut skipped = 0usize;
        let mut results = Vec::with_capacity(limit.min(128));

        // 1. In-memory буфер (самые свежие записи, от конца к началу).
        {
            let guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            for entry in guard.iter().rev() {
                if entry.world == safe_world
                    && entry.record.x == x
                    && entry.record.y == y
                    && entry.record.z == z
                {
                    if skipped < skip {
                        skipped += 1;
                    } else {
                        results.push(entry.record);
                        if results.len() >= limit {
                            return Ok(results);
                        }
                    }
                }
            }
        }

        // 2. Один регион-файл r.<rx>.<rz>.bin (обратное чтение чанками 64 KiB).
        let (rx, rz) = region_coords(x, z);
        let rel_path = self.region_rel_path(&safe_world, rx, rz);
        let _ = self.scan_region_file_reverse(&rel_path, None, |raw| {
            if !JournalRecord::matches_point_raw(raw, x, y, z) {
                return true;
            }
            if skipped < skip {
                skipped += 1;
                return true;
            }
            if let Some(rec) = JournalRecord::from_slice(raw) {
                results.push(rec);
            }
            results.len() < limit
        })?;

        Ok(results)
    }

    /// Радиусный и/или фильтрующий поиск по миру от самых новых записей к старым.
    ///
    /// При заданном `query.radius` читает только те регион-файлы `(rx, rz)`, которые пересекаются
    /// с квадратом `[cx - r ..= cx + r, cz - r ..= cz + r]`.
    pub fn query_radius(&self, world: &str, query: &RadiusQuery) -> Result<Vec<JournalRecord>> {
        Ok(self.query_radius_report(world, query)?.records)
    }

    /// Радиусный и/или фильтрующий поиск с отчётом об объёме сканирования и срабатывании лимитов
    /// `max_regions` / `max_scan_bytes`.
    pub fn query_radius_report(
        &self,
        world: &str,
        query: &RadiusQuery,
    ) -> Result<RadiusQueryReport> {
        if query.limit == 0 || query.action_mask == 0 {
            return Ok(RadiusQueryReport::default());
        }

        let safe_world = sanitize_world_name(world);
        let needed = query.skip.saturating_add(query.limit);
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);

        let mut collected: Vec<(u64, u64, JournalRecord)> = Vec::new();
        let mut seq_from_end: u64 = u64::MAX;

        // 1. Буфер в памяти (в обратном порядке).
        {
            let guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            let mut matched_in_buf = 0usize;
            for entry in guard.iter().rev() {
                if entry.world == safe_world && query.matches(&entry.record) {
                    collected.push((entry.record.ts_secs, seq_from_end, entry.record));
                    seq_from_end = seq_from_end.saturating_sub(1);
                    matched_in_buf += 1;
                    if matched_in_buf >= needed {
                        break;
                    }
                }
            }
        }

        // 2. Определяем список релевантных регион-файлов (ближайшие к центру — первыми).
        let mut rel_paths = self.resolve_query_region_files(&safe_world, query)?;
        let mut scan_limit_hit = false;
        if let Some(max_reg) = query.max_regions
            && rel_paths.len() > max_reg
        {
            rel_paths.truncate(max_reg);
            scan_limit_hit = true;
        }

        let mut regions_scanned = 0usize;
        let mut bytes_scanned = 0u64;

        // 3. Сканируем каждый релевантный файл региона с конца (с контролем бюджета байт).
        for rel_path in rel_paths {
            let remaining_budget = match query.max_scan_bytes {
                Some(cap) => {
                    if bytes_scanned >= cap {
                        scan_limit_hit = true;
                        break;
                    }
                    Some(cap - bytes_scanned)
                }
                None => None,
            };

            regions_scanned += 1;
            let mut file_matches = 0usize;
            let (read_here, hit_cap) =
                self.scan_region_file_reverse(&rel_path, remaining_budget, |raw| {
                    if let Some(rec) = JournalRecord::from_slice(raw)
                        && query.matches(&rec)
                    {
                        collected.push((rec.ts_secs, seq_from_end, rec));
                        seq_from_end = seq_from_end.saturating_sub(1);
                        file_matches += 1;
                        return file_matches < needed;
                    }
                    true
                })?;
            bytes_scanned = bytes_scanned.saturating_add(read_here);
            if hit_cap {
                scan_limit_hit = true;
                break;
            }
        }

        // 4. Сортируем объединённую выборку строго от новых к старым и применяем skip/limit.
        collected.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let records = collected
            .into_iter()
            .skip(query.skip)
            .take(query.limit)
            .map(|(_, _, rec)| rec)
            .collect();

        Ok(RadiusQueryReport {
            records,
            regions_scanned,
            bytes_scanned,
            scan_limit_hit,
        })
    }

    /// Удаляет все записи со временем `ts_secs < cutoff_ts` из буфера и со всех регион-файлов на диске.
    /// Пустые после очистки файлы регионов удаляются.
    pub fn prune_older_than(&self, cutoff_ts: u64) -> Result<PruneStats> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut stats = PruneStats::default();

        // 1. Очищаем буфер в памяти.
        {
            let mut guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            let before = guard.len();
            guard.retain(|e| e.record.ts_secs >= cutoff_ts);
            let after = guard.len();
            stats.removed_records += (before - after) as u64;
            stats.kept_records += after as u64;
        }

        // 2. Обходим каталоги миров и все файлы `r.*.bin`.
        let world_dirs = self.fs.list_dirs_in(&self.root_dir)?;
        for world_dir in world_dirs {
            let Some(world_name) = world_dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let world_rel = format!("{}/{world_name}", self.root_dir);
            let files = self.fs.list_files_in(&world_rel)?;

            for file_path in files {
                let Some(file_name) = file_path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !is_region_file_name(file_name) {
                    continue;
                }
                let rel_path = format!("{world_rel}/{file_name}");
                self.prune_single_region_file(&rel_path, cutoff_ts, &mut stats)?;
            }
        }

        Ok(stats)
    }

    /// Собирает статистику журнала (буфер, число миров/регионов, размер на диске, таблицы).
    pub fn stats(&self) -> Result<JournalStats> {
        let _io_guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let buffered_records = self
            .buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();

        let mut region_files = 0usize;
        let mut total_disk_bytes = 0u64;
        let mut worlds = 0usize;

        let world_dirs = self.fs.list_dirs_in(&self.root_dir)?;
        for world_dir in world_dirs {
            let Some(world_name) = world_dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let world_rel = format!("{}/{world_name}", self.root_dir);
            let files = self.fs.list_files_in(&world_rel)?;
            let mut world_has_regions = false;

            for file_path in files {
                let Some(file_name) = file_path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !is_region_file_name(file_name) {
                    continue;
                }
                world_has_regions = true;
                region_files += 1;
                let rel_path = format!("{world_rel}/{file_name}");
                if let Some(size) = self.fs.file_size(&rel_path)? {
                    total_disk_bytes += size;
                }
            }
            if world_has_regions {
                worlds += 1;
            }
        }

        Ok(JournalStats {
            buffered_records,
            region_files,
            worlds,
            total_disk_bytes,
            total_disk_records: total_disk_bytes / (JOURNAL_RECORD_SIZE as u64),
            interned_actors: self.actors.len(),
            interned_symbols: self.symbols.len(),
        })
    }

    fn region_rel_path(&self, safe_world: &str, rx: i32, rz: i32) -> String {
        format!("{}/{safe_world}/r.{rx}.{rz}.bin", self.root_dir)
    }

    fn resolve_query_region_files(
        &self,
        safe_world: &str,
        query: &RadiusQuery,
    ) -> Result<Vec<String>> {
        if let Some(radius) = query.radius {
            let r = radius.max(0);
            let min_x = query.cx.saturating_sub(r);
            let max_x = query.cx.saturating_add(r);
            let min_z = query.cz.saturating_sub(r);
            let max_z = query.cz.saturating_add(r);

            let (min_rx, min_rz) = region_coords(min_x, min_z);
            let (max_rx, max_rz) = region_coords(max_x, max_z);

            let mut paths = Vec::new();
            for rx in min_rx..=max_rx {
                for rz in min_rz..=max_rz {
                    let rel = self.region_rel_path(safe_world, rx, rz);
                    if self.fs.exists(&rel) {
                        paths.push(rel);
                    }
                }
            }
            Ok(paths)
        } else {
            let world_rel = format!("{}/{safe_world}", self.root_dir);
            let files = self.fs.list_files_in(&world_rel)?;
            let (center_rx, center_rz) = region_coords(query.cx, query.cz);
            let mut scored: Vec<(i64, String)> = Vec::new();
            for path in files {
                if let Some(name) = path.file_name().and_then(|s| s.to_str())
                    && let Some((rx, rz)) = parse_region_coords(name)
                {
                    let dist = (i64::from(rx) - i64::from(center_rx)).abs()
                        + (i64::from(rz) - i64::from(center_rz)).abs();
                    scored.push((dist, format!("{world_rel}/{name}")));
                }
            }
            // При глобальном поиске сначала сканируем ближайшие к игроку регионы.
            scored.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            Ok(scored.into_iter().map(|(_, p)| p).collect())
        }
    }

    /// Читает файл региона с конца чанками по `REVERSE_SCAN_BYTES` (ровное кратное `JOURNAL_RECORD_SIZE`).
    ///
    /// Возвращает `(прочитано_байт, сработал_ли_лимит_байт)`.
    fn scan_region_file_reverse(
        &self,
        rel_path: &str,
        max_bytes: Option<u64>,
        mut on_record: impl FnMut(&[u8]) -> bool,
    ) -> Result<(u64, bool)> {
        let Some(mut file) = self.fs.open_read(rel_path)? else {
            return Ok((0, false));
        };
        let path_str = self.fs.resolve(rel_path).display().to_string();

        let file_len = file
            .seek(SeekFrom::End(0))
            .map_err(|source| ExaError::Io {
                path: path_str.clone(),
                source,
            })?;
        // Игнорируем возможный неполный хвост (< 32 байт) после аварийного падения сервера.
        let mut pos = file_len - (file_len % (JOURNAL_RECORD_SIZE as u64));
        if pos == 0 {
            return Ok((0, false));
        }

        let mut total_read = 0u64;
        let mut buf = vec![0u8; REVERSE_SCAN_BYTES];
        while pos > 0 {
            if let Some(cap) = max_bytes
                && total_read >= cap
            {
                return Ok((total_read, true));
            }
            let remaining_cap = max_bytes.map_or(u64::MAX, |cap| cap.saturating_sub(total_read));
            let want = pos.min(REVERSE_SCAN_BYTES as u64).min(remaining_cap);
            let chunk_size = usize::try_from(want).unwrap_or(REVERSE_SCAN_BYTES);
            let aligned_size = chunk_size - (chunk_size % JOURNAL_RECORD_SIZE);
            if aligned_size == 0 {
                return Ok((total_read, max_bytes.is_some()));
            }
            pos -= aligned_size as u64;

            file.seek(SeekFrom::Start(pos))
                .map_err(|source| ExaError::Io {
                    path: path_str.clone(),
                    source,
                })?;
            file.read_exact(&mut buf[..aligned_size])
                .map_err(|source| ExaError::Io {
                    path: path_str.clone(),
                    source,
                })?;
            total_read = total_read.saturating_add(aligned_size as u64);

            for raw in buf[..aligned_size]
                .as_chunks::<JOURNAL_RECORD_SIZE>()
                .0
                .iter()
                .rev()
            {
                if !on_record(raw.as_slice()) {
                    return Ok((total_read, false));
                }
            }
        }

        Ok((total_read, false))
    }

    fn prune_single_region_file(
        &self,
        rel_path: &str,
        cutoff_ts: u64,
        stats: &mut PruneStats,
    ) -> Result<()> {
        let Some(mut file) = self.fs.open_read(rel_path)? else {
            return Ok(());
        };
        let path_str = self.fs.resolve(rel_path).display().to_string();

        let mut kept_bytes: Vec<u8> = Vec::new();
        let mut removed_here = 0u64;
        let mut kept_here = 0u64;
        let mut chunk = vec![0u8; PRUNE_CHUNK_BYTES];
        let mut leftover_len = 0usize;

        loop {
            let n = file
                .read(&mut chunk[leftover_len..])
                .map_err(|source| ExaError::Io {
                    path: path_str.clone(),
                    source,
                })?;
            let valid_len = leftover_len + n;
            if valid_len < JOURNAL_RECORD_SIZE {
                break;
            }

            let usable = valid_len - (valid_len % JOURNAL_RECORD_SIZE);
            for raw in chunk[..usable].as_chunks::<JOURNAL_RECORD_SIZE>().0 {
                let ts = u64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]);
                if ts >= cutoff_ts {
                    kept_bytes.extend_from_slice(raw);
                    kept_here += 1;
                } else {
                    removed_here += 1;
                }
            }

            leftover_len = valid_len - usable;
            if leftover_len > 0 {
                chunk.copy_within(usable..valid_len, 0);
            }
            if n == 0 {
                break;
            }
        }

        drop(file);

        stats.removed_records += removed_here;
        stats.kept_records += kept_here;

        if removed_here == 0 {
            return Ok(());
        }

        if kept_here == 0 {
            if self.fs.remove_file(rel_path)? {
                stats.files_removed += 1;
            }
        } else {
            let _ = self.fs.write_bytes_atomic(rel_path, &kept_bytes)?;
            stats.files_rewritten += 1;
        }
        Ok(())
    }
}

fn is_region_file_name(name: &str) -> bool {
    parse_region_coords(name).is_some()
}

fn parse_region_coords(name: &str) -> Option<(i32, i32)> {
    let inner = name.strip_prefix("r.")?.strip_suffix(".bin")?;
    let (rx_str, rz_str) = inner.split_once('.')?;
    let rx = rx_str.parse::<i32>().ok()?;
    let rz = rz_str.parse::<i32>().ok()?;
    Some((rx, rz))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_fs(tag: &str) -> Arc<PluginFs> {
        let dir = std::env::temp_dir().join(format!(
            "exa_core_spatial_journal_{tag}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        Arc::new(PluginFs::new("TestJournal", dir))
    }

    #[test]
    fn record_roundtrip_and_region_math() {
        let rec = JournalRecord {
            ts_secs: 1_735_000_123,
            x: -513,
            y: 64,
            z: 512,
            actor_id: 7,
            target_id: 42,
            action: 3,
            flags: 1,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), JOURNAL_RECORD_SIZE);
        assert_eq!(JournalRecord::from_slice(&bytes), Some(rec));

        assert_eq!(region_coords(0, 0), (0, 0));
        assert_eq!(region_coords(511, 511), (0, 0));
        assert_eq!(region_coords(512, 0), (1, 0));
        assert_eq!(region_coords(-1, -1), (-1, -1));
        assert_eq!(region_coords(-512, -513), (-1, -2));

        assert_eq!(sanitize_world_name("minecraft:overworld"), "minecraft_overworld");
        assert_eq!(sanitize_world_name("../etc/passwd"), "___etc_passwd");
    }

    #[test]
    fn buffer_and_disk_point_query_no_duplicates() {
        let fs = temp_fs("point_query");
        let journal = SpatialJournal::open(Arc::clone(&fs), "journal", 64);

        let p1 = journal.intern_player(ExaUuid::from_u128(1));
        let p2 = journal.intern_player(ExaUuid::from_u128(2));
        let chest = journal.intern_symbol("minecraft:chest");
        let oak = journal.intern_symbol("minecraft:oak_planks");

        // Две записи сбрасываются на диск.
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 100,
                x: 10,
                y: 64,
                z: -20,
                actor_id: p1,
                target_id: oak,
                action: 1,
                flags: 0,
            },
        );
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 200,
                x: 10,
                y: 64,
                z: -20,
                actor_id: p2,
                target_id: chest,
                action: 2,
                flags: 0,
            },
        );
        // Шум на соседнем блоке.
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 250,
                x: 11,
                y: 64,
                z: -20,
                actor_id: p1,
                target_id: chest,
                action: 1,
                flags: 0,
            },
        );
        assert_eq!(journal.flush().ok(), Some(3));
        assert_eq!(journal.buffered_len(), 0);

        // Третья запись остаётся в памяти (без flush).
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 300,
                x: 10,
                y: 64,
                z: -20,
                actor_id: p1,
                target_id: chest,
                action: 3,
                flags: 0,
            },
        );

        let all = journal.query_block("world", 10, 64, -20, 0, 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].ts_secs, 300);
        assert_eq!(all[1].ts_secs, 200);
        assert_eq!(all[2].ts_secs, 100);

        // Пагинация (skip=1, limit=1).
        let page2 = journal.query_block("world", 10, 64, -20, 1, 1).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].ts_secs, 200);

        // После переоткрытия таблицы акторов и символов сохраняются.
        journal.flush_on_unload();
        let reopened = SpatialJournal::open(Arc::clone(&fs), "journal", 64);
        assert_eq!(
            reopened.resolve_actor(p1),
            Some(JournalActor::Player(ExaUuid::from_u128(1)))
        );
        assert_eq!(reopened.resolve_symbol(chest).as_deref(), Some("minecraft:chest"));

        let _ = fs::remove_dir_all(fs.data_dir());
    }

    #[test]
    fn radius_query_spans_regions_and_filters() {
        let fs = temp_fs("radius_query");
        let journal = SpatialJournal::open(Arc::clone(&fs), "journal", 64);

        let alice = journal.intern_player(ExaUuid::from_u128(10));
        let bob = journal.intern_player(ExaUuid::from_u128(20));
        let boom = journal.intern_system("#explosion");
        let stone = journal.intern_symbol("minecraft:stone");

        // Граница регионов x = -1 (rx=-1) и x = 1 (rx=0).
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 1000,
                x: -2,
                y: 70,
                z: 0,
                actor_id: alice,
                target_id: stone,
                action: 1,
                flags: 0,
            },
        );
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 1100,
                x: 2,
                y: 70,
                z: 0,
                actor_id: bob,
                target_id: stone,
                action: 2,
                flags: 0,
            },
        );
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 1200,
                x: 1,
                y: 70,
                z: 1,
                actor_id: boom,
                target_id: stone,
                action: 7,
                flags: 0,
            },
        );
        // Вне радиуса 5.
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 1300,
                x: 20,
                y: 70,
                z: 0,
                actor_id: alice,
                target_id: stone,
                action: 1,
                flags: 0,
            },
        );
        journal.flush().unwrap();

        let mut q = RadiusQuery::new(0, 70, 0, Some(5), 10);
        let hits = journal.query_radius("world", &q).unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].ts_secs, 1200);
        assert_eq!(hits[1].ts_secs, 1100);
        assert_eq!(hits[2].ts_secs, 1000);

        // Фильтр по времени и действию.
        q.since_secs = 1050;
        q.action_mask = (1u64 << 2) | (1u64 << 7);
        let filtered = journal.query_radius("world", &q).unwrap();
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].actor_id, boom);
        assert_eq!(filtered[1].actor_id, bob);

        // Фильтр по актору (без радиуса, по всему миру).
        let mut by_alice = RadiusQuery::new(0, 70, 0, None, 10);
        by_alice.actor_id = Some(alice);
        let alice_hits = journal.query_radius("world", &by_alice).unwrap();
        assert_eq!(alice_hits.len(), 2);
        assert_eq!(alice_hits[0].ts_secs, 1300);
        assert_eq!(alice_hits[1].ts_secs, 1000);

        let _ = fs::remove_dir_all(fs.data_dir());
    }

    #[test]
    fn prune_removes_old_records_and_empty_files() {
        let fs = temp_fs("prune");
        let journal = SpatialJournal::open(Arc::clone(&fs), "journal", 64);

        let actor = journal.intern_system("#fire");
        let wood = journal.intern_symbol("minecraft:oak_log");

        // Регион (0, 0): 1 старая, 1 новая запись.
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 100,
                x: 5,
                y: 64,
                z: 5,
                actor_id: actor,
                target_id: wood,
                action: 5,
                flags: 0,
            },
        );
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 500,
                x: 5,
                y: 64,
                z: 5,
                actor_id: actor,
                target_id: wood,
                action: 5,
                flags: 0,
            },
        );
        // Регион (2, 0): только старая запись -> файл должен удалиться.
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 120,
                x: 1100,
                y: 64,
                z: 5,
                actor_id: actor,
                target_id: wood,
                action: 5,
                flags: 0,
            },
        );
        journal.flush().unwrap();

        let stats_before = journal.stats().unwrap();
        assert_eq!(stats_before.region_files, 2);
        assert_eq!(stats_before.total_disk_records, 3);

        let pruned = journal.prune_older_than(300).unwrap();
        assert_eq!(pruned.removed_records, 2);
        assert_eq!(pruned.kept_records, 1);
        assert_eq!(pruned.files_rewritten, 1);
        assert_eq!(pruned.files_removed, 1);

        let stats_after = journal.stats().unwrap();
        assert_eq!(stats_after.region_files, 1);
        assert_eq!(stats_after.total_disk_records, 1);

        let remaining = journal.query_block("world", 5, 64, 5, 0, 10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].ts_secs, 500);

        let _ = fs::remove_dir_all(fs.data_dir());
    }

    #[test]
    fn target_filter_flags_and_scan_limits_work() {
        let fs = temp_fs("target_and_caps");
        let journal = SpatialJournal::open(Arc::clone(&fs), "journal", 64);

        let hopper = journal.intern_system("#hopper");
        let diamond = journal.intern_symbol("minecraft:diamond");
        let oak_door = journal.intern_symbol("minecraft:oak_door");

        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 1000,
                x: 10,
                y: 64,
                z: 10,
                actor_id: hopper,
                target_id: diamond,
                action: 10,
                flags: 16,
            },
        );
        journal.record_at(
            "world",
            JournalRecord {
                ts_secs: 1010,
                x: 1024,
                y: 64,
                z: 10,
                actor_id: hopper,
                target_id: oak_door,
                action: 4,
                flags: 0,
            },
        );
        journal.flush().unwrap();

        let door_ids = journal.lookup_symbol_ids_matching("*_door");
        assert_eq!(door_ids, vec![oak_door]);

        let mut q = RadiusQuery::new(0, 64, 0, None, 10);
        q.target_ids = journal.lookup_symbol_ids_matching("diamond");
        let rep = journal.query_radius_report("world", &q).unwrap();
        assert_eq!(rep.records.len(), 1);
        assert_eq!(rep.records[0].flags, 16);
        assert!(!rep.scan_limit_hit);

        let mut capped = RadiusQuery::new(0, 64, 0, None, 10);
        capped.max_regions = Some(1);
        let rep_capped = journal.query_radius_report("world", &capped).unwrap();
        assert!(rep_capped.scan_limit_hit);
        assert_eq!(rep_capped.regions_scanned, 1);

        let _ = fs::remove_dir_all(fs.data_dir());
    }
}
