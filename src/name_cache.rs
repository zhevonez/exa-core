use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use pumpkin_plugin_api::events::{EventHandler, EventPriority, EventRef, PlayerJoinEvent};
use pumpkin_plugin_api::{Context, Server};

use crate::fs_safe::{PluginFs, SafeRead};
use crate::storage::{AutoSaveHandle, DirtyStore, StorageFormat};
use crate::uuid::ExaUuid;

const DEFAULT_BIN_FILE: &str = "player_names.bin";
const LEGACY_JSON_FILE: &str = "player_names.json";

#[derive(Debug, Default)]
struct NameIndex {
    /// `lowercase_name -> ExaUuid` для O(1) резолва.
    by_lower: HashMap<String, ExaUuid>,
    /// Отсортированный по `(lower, uuid)` вектор `(lower, original, uuid)` для O(log N + K) `suggest_names`.
    sorted: Vec<(String, String, ExaUuid)>,
}

impl NameIndex {
    fn from_map(map: &HashMap<ExaUuid, String>) -> Self {
        let mut by_lower = HashMap::with_capacity(map.len());
        let mut sorted = Vec::with_capacity(map.len());
        for (&uuid, name) in map {
            let lower = name.to_ascii_lowercase();
            by_lower.insert(lower.clone(), uuid);
            sorted.push((lower, name.clone(), uuid));
        }
        sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        Self { by_lower, sorted }
    }

    fn remove_sorted(&mut self, lower: &str, uuid: ExaUuid) {
        if let Ok(pos) = self
            .sorted
            .binary_search_by(|(l, _, u)| l.as_str().cmp(lower).then_with(|| u.cmp(&uuid)))
        {
            self.sorted.remove(pos);
        }
    }

    fn upsert_sorted(&mut self, lower: String, original: String, uuid: ExaUuid) {
        match self
            .sorted
            .binary_search_by(|(l, _, u)| l.as_str().cmp(lower.as_str()).then_with(|| u.cmp(&uuid)))
        {
            Ok(pos) => {
                self.sorted[pos].1 = original;
            }
            Err(pos) => {
                self.sorted.insert(pos, (lower, original, uuid));
            }
        }
    }
}

/// Выполняет `f` с обрезанной и приведённой к нижнему регистру строкой без кучи для ASCII <= 64 байт.
fn with_lower_trimmed<R>(input: &str, f: impl FnOnce(&str) -> R) -> R {
    let trimmed = input.trim();
    if trimmed.is_ascii() && trimmed.len() <= 64 {
        let mut buf = [0u8; 64];
        for (dst, &src) in buf.iter_mut().zip(trimmed.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        // Гарантированно валидный UTF-8: исходная строка — чистый ASCII, to_ascii_lowercase сохраняет ASCII.
        let lower = core::str::from_utf8(&buf[..trimmed.len()]).unwrap_or("");
        f(lower)
    } else {
        let owned = trimmed.to_ascii_lowercase();
        f(&owned)
    }
}

/// Кэш соответствий `lowercase_name <-> ExaUuid` с бинарным хранением (`postcard`) и авто-обновлением при входе игроков.
///
/// На диск пишется компактная бинарная карта `ExaUuid ([u8; 16]) -> OriginalName`, а в памяти
/// поддерживается обратный `HashMap` (O(1) поиск) и отсортированный индекс для `suggest_names()`
/// за O(log N + limit) без аллокаций на каждый элемент.
#[derive(Debug)]
pub struct PlayerNameCache {
    store: Arc<DirtyStore<HashMap<ExaUuid, String>>>,
    index: RwLock<NameIndex>,
}

impl PlayerNameCache {
    /// Загружает бинарный кэш `player_names.bin` (`StorageFormat::Binary`).
    ///
    /// Если `player_names.bin` ещё отсутствует, но есть устаревший `player_names.json`,
    /// автоматически мигрирует данные в бинарный формат при первом сохранении.
    #[must_use]
    pub fn load_default(fs: Arc<PluginFs>) -> Arc<Self> {
        let had_bin = fs.exists(DEFAULT_BIN_FILE);
        let store = DirtyStore::<HashMap<ExaUuid, String>>::load(
            Arc::clone(&fs),
            DEFAULT_BIN_FILE,
            StorageFormat::Binary,
        );

        if !had_bin
            && let Ok(SafeRead::Found(raw_json)) = fs.read_string(LEGACY_JSON_FILE)
            && let Ok(legacy_map) = serde_json::from_str::<HashMap<ExaUuid, String>>(&raw_json)
            && !legacy_map.is_empty()
        {
            store.mutate(|map| {
                *map = legacy_map;
            });
            tracing::info!(
                plugin = fs.plugin_name(),
                from = LEGACY_JSON_FILE,
                to = DEFAULT_BIN_FILE,
                "migrated legacy player name cache to binary format"
            );
        }

        let initial_index = store.read(NameIndex::from_map);
        Arc::new(Self {
            store,
            index: RwLock::new(initial_index),
        })
    }

    /// Загружает кэш из указанного файла (`StorageFormat::Binary`, либо `JsonCompact` для `.json`).
    #[must_use]
    pub fn load(fs: Arc<PluginFs>, file_name: impl Into<String>) -> Arc<Self> {
        let file_name = file_name.into();
        let format = if file_name.ends_with(".json") {
            StorageFormat::JsonCompact
        } else {
            StorageFormat::Binary
        };
        Self::load_with_format(fs, file_name, format)
    }

    /// Загружает кэш с явно указанным форматом сериализации.
    #[must_use]
    pub fn load_with_format(
        fs: Arc<PluginFs>,
        file_name: impl Into<String>,
        format: impl Into<StorageFormat>,
    ) -> Arc<Self> {
        let store = DirtyStore::<HashMap<ExaUuid, String>>::load(fs, file_name, format);
        let initial_index = store.read(NameIndex::from_map);
        Arc::new(Self {
            store,
            index: RwLock::new(initial_index),
        })
    }

    #[must_use]
    pub fn store(&self) -> &Arc<DirtyStore<HashMap<ExaUuid, String>>> {
        &self.store
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index.read().unwrap_or_else(PoisonError::into_inner).sorted.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Подписывается на `PlayerJoinEvent` для автоматического обновления кэша при входе игроков.
    pub fn register_events(self: &Arc<Self>, context: &Context) {
        context.register_event_handler::<PlayerJoinEvent, _>(
            JoinRecorder(Arc::clone(self)),
            EventPriority::Lowest,
            false,
        );
    }

    /// Записывает или обновляет связку `(uuid, name)`.
    pub fn record(&self, uuid: ExaUuid, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let lower_new = trimmed.to_ascii_lowercase();

        let previous_name = self.store.mutate_if(|map| {
            if let Some(existing) = map.get(&uuid)
                && existing == trimmed
            {
                return (None, false);
            }
            let prev = map.insert(uuid, trimmed.to_owned());
            (prev, true)
        });

        let mut idx = self.index.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(old_name) = previous_name {
            let old_lower = old_name.to_ascii_lowercase();
            if old_lower != lower_new {
                if idx.by_lower.get(&old_lower) == Some(&uuid) {
                    idx.by_lower.remove(&old_lower);
                }
                idx.remove_sorted(&old_lower, uuid);
            }
        }
        if let Some(prev_owner) = idx.by_lower.insert(lower_new.clone(), uuid)
            && prev_owner != uuid
        {
            idx.remove_sorted(&lower_new, prev_owner);
        }
        idx.upsert_sorted(lower_new, trimmed.to_owned(), uuid);
    }

    /// Ищет UUID по нику (без учёта регистра, без heap-аллокаций для ASCII-ников).
    #[must_use]
    pub fn uuid_by_name(&self, name: &str) -> Option<ExaUuid> {
        with_lower_trimmed(name, |needle| {
            let idx = self.index.read().unwrap_or_else(PoisonError::into_inner);
            idx.by_lower.get(needle).copied()
        })
    }

    /// Ищет последний известный ник по UUID.
    #[must_use]
    pub fn name_by_uuid(&self, uuid: ExaUuid) -> Option<String> {
        self.store.read(|map| map.get(&uuid).cloned())
    }

    /// Подсказки ников по префиксу в детерминированном алфавитном порядке за O(log N + limit)
    /// без промежуточных аллокаций строк при фильтрации.
    #[must_use]
    pub fn suggest_names(&self, prefix: &str, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        with_lower_trimmed(prefix, |needle| {
            let idx = self.index.read().unwrap_or_else(PoisonError::into_inner);
            let start = idx
                .sorted
                .partition_point(|(lower, _, _)| lower.as_str() < needle);
            let mut matches = Vec::with_capacity(limit.min(32));
            for (lower, original, _) in &idx.sorted[start..] {
                if !lower.starts_with(needle) {
                    break;
                }
                matches.push(original.clone());
                if matches.len() >= limit {
                    break;
                }
            }
            matches
        })
    }

    /// Универсальный резолв цели для админ-команд (`/inv <игрок_или_uuid>`):
    /// 1) Ищет онлайн на сервере (и обновляет кэш);
    /// 2) Если передан валидный UUID — возвращает `(uuid, cached_name_or_uuid)`;
    /// 3) Ищет в оффлайн-кэше по нику.
    #[must_use]
    pub fn resolve_online_or_cached(
        &self,
        server: &Server,
        name_or_uuid: &str,
    ) -> Option<(ExaUuid, String)> {
        let query = name_or_uuid.trim();
        if query.is_empty() {
            return None;
        }

        if let Some(online) = server.get_player_by_name(query) {
            let uuid = ExaUuid::from_wit(online.get_id());
            let name = online.get_name();
            self.record(uuid, &name);
            return Some((uuid, name));
        }

        if let Some(uuid) = ExaUuid::parse(query) {
            let display = self
                .name_by_uuid(uuid)
                .unwrap_or_else(|| uuid.to_string());
            return Some((uuid, display));
        }

        let uuid = self.uuid_by_name(query)?;
        let canonical = self
            .name_by_uuid(uuid)
            .unwrap_or_else(|| query.to_owned());
        Some((uuid, canonical))
    }

    #[must_use]
    pub fn start_autosave(&self, delay_ticks: u64, period_ticks: u64) -> AutoSaveHandle {
        self.store.start_autosave(delay_ticks, period_ticks)
    }

    pub fn flush_on_unload(&self) {
        self.store.flush_on_unload();
    }
}

struct JoinRecorder(Arc<PlayerNameCache>);

impl EventHandler<PlayerJoinEvent> for JoinRecorder {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerJoinEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        let uuid = ExaUuid::from_wit(ev.player.get_id());
        let name = ev.player.get_name();
        self.0.record(uuid, &name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_suggests_sorted_and_persists_binary() {
        let dir = std::env::temp_dir().join(format!("exa_core_names_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let cache = PlayerNameCache::load_default(Arc::clone(&fs));
        let u1 = ExaUuid(1);
        let u2 = ExaUuid(2);
        let u3 = ExaUuid(3);
        let u4 = ExaUuid(4);
        cache.record(u1, "Steve");
        cache.record(u2, "stella");
        cache.record(u3, "Stan");
        cache.record(u4, "Alex");

        assert_eq!(cache.uuid_by_name("sTeVe"), Some(u1));
        assert_eq!(cache.name_by_uuid(u1).as_deref(), Some("Steve"));
        assert_eq!(cache.suggest_names("st", 2), vec!["Stan", "stella"]);
        assert_eq!(cache.suggest_names("ST", 10), vec!["Stan", "stella", "Steve"]);

        // Игрок сменил ник — старый индекс и отсортированный массив должны очиститься
        cache.record(u1, "Zed");
        assert_eq!(cache.uuid_by_name("steve"), None);
        assert_eq!(cache.uuid_by_name("zed"), Some(u1));
        assert_eq!(cache.suggest_names("st", 10), vec!["Stan", "stella"]);

        cache.flush_on_unload();
        assert!(fs.exists("player_names.bin"));

        let reloaded = PlayerNameCache::load_default(fs);
        assert_eq!(reloaded.uuid_by_name("ZED"), Some(u1));
        assert_eq!(reloaded.suggest_names("s", 10), vec!["Stan", "stella"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_json_to_binary() {
        let dir = std::env::temp_dir().join(format!("exa_core_names_mig_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let u1 = ExaUuid::parse("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let _ = fs.write_string(
            "player_names.json",
            "{\"00112233-4455-6677-8899-aabbccddeeff\":\"Notch\"}",
        );

        let cache = PlayerNameCache::load_default(Arc::clone(&fs));
        assert_eq!(cache.uuid_by_name("notch"), Some(u1));
        assert_eq!(cache.suggest_names("no", 5), vec!["Notch"]);
        cache.flush_on_unload();
        assert!(fs.exists("player_names.bin"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}