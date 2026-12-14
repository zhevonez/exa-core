use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use pumpkin_plugin_api::events::{EventHandler, EventPriority, EventRef, PlayerJoinEvent};
use pumpkin_plugin_api::{Context, Server};

use crate::fs_safe::PluginFs;
use crate::storage::{AutoSaveHandle, DirtyStore, JsonFormat};
use crate::uuid::ExaUuid;

/// Кэш соответствий `lowercase_name <-> ExaUuid` с хранением на диске и авто-обновлением при входе игроков.
///
/// На диск пишется только `ExaUuid -> OriginalName` (без дублирования), а обратный индекс
/// `lowercase_name -> ExaUuid` поддерживается в памяти для мгновенного поиска оффлайн-игроков.
#[derive(Debug)]
pub struct PlayerNameCache {
    store: Arc<DirtyStore<HashMap<ExaUuid, String>>>,
    by_lower: RwLock<HashMap<String, ExaUuid>>,
}

impl PlayerNameCache {
    #[must_use]
    pub fn load_default(fs: Arc<PluginFs>) -> Arc<Self> {
        Self::load(fs, "player_names.json")
    }

    #[must_use]
    pub fn load(fs: Arc<PluginFs>, file_name: impl Into<String>) -> Arc<Self> {
        let store = DirtyStore::<HashMap<ExaUuid, String>>::load(fs, file_name, JsonFormat::Pretty);
        let initial_lower = store.read(|map| {
            let mut idx = HashMap::with_capacity(map.len());
            for (&uuid, name) in map {
                idx.insert(name.to_ascii_lowercase(), uuid);
            }
            idx
        });

        Arc::new(Self {
            store,
            by_lower: RwLock::new(initial_lower),
        })
    }

    #[must_use]
    pub fn store(&self) -> &Arc<DirtyStore<HashMap<ExaUuid, String>>> {
        &self.store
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

        let mut idx = self.by_lower.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(old_name) = previous_name {
            let old_lower = old_name.to_ascii_lowercase();
            if old_lower != lower_new && idx.get(&old_lower) == Some(&uuid) {
                idx.remove(&old_lower);
            }
        }
        idx.insert(lower_new, uuid);
    }

    /// Ищет UUID по нику (без учёта регистра).
    #[must_use]
    pub fn uuid_by_name(&self, name: &str) -> Option<ExaUuid> {
        let key = name.trim().to_ascii_lowercase();
        let idx = self.by_lower.read().unwrap_or_else(PoisonError::into_inner);
        idx.get(&key).copied()
    }

    /// Ищет последний известный ник по UUID.
    #[must_use]
    pub fn name_by_uuid(&self, uuid: ExaUuid) -> Option<String> {
        self.store.read(|map| map.get(&uuid).cloned())
    }

    /// Подсказки ников по префиксу (удобно для автодополнения оффлайн-игроков в командах).
    #[must_use]
    pub fn suggest_names(&self, prefix: &str, limit: usize) -> Vec<String> {
        let needle = prefix.trim().to_ascii_lowercase();
        self.store.read(|map| {
            let mut matches: Vec<String> = map
                .values()
                .filter(|name| name.to_ascii_lowercase().starts_with(&needle))
                .take(limit)
                .cloned()
                .collect();
            matches.sort_unstable();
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
    fn resolves_and_updates_renamed_players() {
        let dir = std::env::temp_dir().join(format!("exa_core_names_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let cache = PlayerNameCache::load_default(Arc::clone(&fs));
        let u1 = ExaUuid(1);
        cache.record(u1, "Steve");
        assert_eq!(cache.uuid_by_name("sTeVe"), Some(u1));
        assert_eq!(cache.name_by_uuid(u1).as_deref(), Some("Steve"));

        // Игрок сменил ник — старый индекс должен очиститься
        cache.record(u1, "Alex");
        assert_eq!(cache.uuid_by_name("steve"), None);
        assert_eq!(cache.uuid_by_name("alex"), Some(u1));

        cache.flush_on_unload();
        let reloaded = PlayerNameCache::load_default(fs);
        assert_eq!(reloaded.uuid_by_name("ALEX"), Some(u1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}