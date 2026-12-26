use std::sync::{Arc, Mutex, PoisonError};

use pumpkin_plugin_api::Context;
use pumpkin_plugin_api::command::Command;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::ExaMeta;
use crate::commands::ExaCommandKit;
use crate::config::JsonConfig;
use crate::error::Result;
use crate::fs_safe::PluginFs;
use crate::i18n::{I18n, PlayerLocaleStore};
use crate::log_store::BufferedNdjsonLog;
use crate::name_cache::PlayerNameCache;
use crate::perm::{PermBuilder, PermRegistry};
use crate::spatial_journal::SpatialJournal;
use crate::storage::{AutoSaveHandle, DirtyStore, ShardedPlayerStore};
use crate::text::{ExaPrefix, ExaTheme, PrefixStyle};

#[cfg(feature = "gui")]
use crate::gui::GuiManager;

#[cfg(feature = "updater")]
use crate::updater::GitHubUpdater;

/// Настройка и запуск стандартной инфраструктуры `Exa*`-плагина.
pub struct ExaAppBuilder<C> {
    meta: ExaMeta,
    root_command: String,
    description: String,
    authors: String,
    config_file: String,
    embedded_locales: Vec<(&'static str, &'static str)>,
    locale_extractor: fn(&C) -> String,
    prefix_extractor: Option<fn(&C) -> String>,
    theme: ExaTheme,
    prefix_style: PrefixStyle,
    langs_autosave_ticks: Option<u64>,
    permissions: Vec<PermBuilder>,
    #[cfg(feature = "gui")]
    enable_gui: bool,
    #[cfg(feature = "updater")]
    updater_repo: Option<(String, String)>,
}

impl<C> ExaAppBuilder<C>
where
    C: Default + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    #[must_use]
    pub fn new(meta: ExaMeta, locale_extractor: fn(&C) -> String) -> Self {
        Self {
            meta,
            root_command: meta.name.to_ascii_lowercase(),
            description: String::new(),
            authors: String::new(),
            config_file: "config.json".to_owned(),
            embedded_locales: Vec::new(),
            locale_extractor,
            prefix_extractor: None,
            theme: ExaTheme::pumpkin(),
            prefix_style: PrefixStyle::Brackets,
            langs_autosave_ticks: Some(20 * 60),
            permissions: Vec::new(),
            #[cfg(feature = "gui")]
            enable_gui: false,
            #[cfg(feature = "updater")]
            updater_repo: None,
        }
    }

    #[must_use]
    pub fn root_command(mut self, cmd: impl Into<String>) -> Self {
        self.root_command = cmd.into().trim_start_matches('/').to_owned();
        self
    }

    #[must_use]
    pub fn theme(mut self, theme: ExaTheme) -> Self {
        self.theme = theme;
        self
    }

    #[must_use]
    pub const fn prefix_style(mut self, style: PrefixStyle) -> Self {
        self.prefix_style = style;
        self
    }

    #[must_use]
    pub fn info(mut self, description: impl Into<String>, authors: impl Into<String>) -> Self {
        self.description = description.into();
        self.authors = authors.into();
        self
    }

    #[must_use]
    pub fn config_file(mut self, file: impl Into<String>) -> Self {
        self.config_file = file.into();
        self
    }

    #[must_use]
    pub fn locales(mut self, embedded: &[(&'static str, &'static str)]) -> Self {
        self.embedded_locales = embedded.to_vec();
        self
    }

    #[must_use]
    pub fn prefix_from_config(mut self, extractor: fn(&C) -> String) -> Self {
        self.prefix_extractor = Some(extractor);
        self
    }

    #[must_use]
    pub const fn langs_autosave_ticks(mut self, ticks: Option<u64>) -> Self {
        self.langs_autosave_ticks = ticks;
        self
    }

    #[must_use]
    pub fn permissions(mut self, perms: impl IntoIterator<Item = PermBuilder>) -> Self {
        self.permissions.extend(perms);
        self
    }

    #[cfg(feature = "gui")]
    #[must_use]
    pub const fn with_gui(mut self) -> Self {
        self.enable_gui = true;
        self
    }

    #[cfg(feature = "updater")]
    #[must_use]
    pub fn with_github_updater(
        mut self,
        owner: impl Into<String>,
        repo: impl Into<String>,
    ) -> Self {
        self.updater_repo = Some((owner.into(), repo.into()));
        self
    }

    /// Инициализирует подсистемы, регистрирует права и события (если включён GUI).
    pub fn init(self, context: &Context) -> Result<Arc<ExaApp<C>>> {
        let fs = Arc::new(PluginFs::from_context(self.meta.name, context));
        let config = Arc::new(JsonConfig::<C>::load(Arc::clone(&fs), self.config_file));

        let (default_locale, custom_prefix) = config.read(|cfg| {
            let loc = (self.locale_extractor)(cfg);
            let custom = self.prefix_extractor.map(|ext| ExaPrefix::from_legacy(ext(cfg)));
            (loc, custom)
        });
        let prefix = custom_prefix
            .clone()
            .unwrap_or_else(|| self.theme.prefix(self.meta.name, self.prefix_style));

        let i18n = I18n::load(Arc::clone(&fs), &self.embedded_locales, &default_locale);
        let player_langs = PlayerLocaleStore::load(Arc::clone(&fs), Arc::clone(&i18n));
        let langs_autosave = self
            .langs_autosave_ticks
            .map(|t| player_langs.store().start_autosave(t, t));

        let perms = PermRegistry::new(self.meta.name);
        if !self.permissions.is_empty() {
            perms.register_all(context, self.permissions)?;
        }

        #[cfg(feature = "gui")]
        let gui = if self.enable_gui {
            let mgr = GuiManager::new();
            mgr.register_events(context);
            Some(mgr)
        } else {
            None
        };

        #[cfg(feature = "updater")]
        let updater = self
            .updater_repo
            .map(|(owner, repo)| Arc::new(GitHubUpdater::new(owner, repo, self.meta.version)));

        let mut kit = ExaCommandKit::new(self.meta)
            .root_command(self.root_command)
            .theme(self.theme.clone())
            .prefix_style(self.prefix_style)
            .info(self.description, self.authors)
            .with_i18n(Arc::clone(&i18n), Some(Arc::clone(&player_langs)));
        if let Some(cpfx) = custom_prefix {
            kit = kit.prefix(cpfx);
        }

        let cfg_reload = Arc::clone(&config);
        let i18n_reload = Arc::clone(&i18n);
        let loc_extractor = self.locale_extractor;
        let pfx_extractor = self.prefix_extractor;
        let kit_for_reload = kit.clone();
        kit = kit.on_reload(move || {
            cfg_reload.reload().map_err(|e| e.to_string())?;
            let (new_loc, new_pfx) =
                cfg_reload.read(|c| (loc_extractor(c), pfx_extractor.map(|ext| ext(c))));
            i18n_reload.set_default_locale(&new_loc);
            if let Some(raw_pfx) = new_pfx {
                kit_for_reload.set_custom_prefix(ExaPrefix::from_legacy(raw_pfx));
            }
            Ok(())
        });

        #[cfg(feature = "updater")]
        let kit = if let Some(ref upd) = updater {
            kit.with_updater(Arc::clone(upd))
        } else {
            kit
        };

        let locales_list = i18n.available_locales().join(",");
        #[cfg(feature = "gui")]
        let gui_on = gui.is_some();
        #[cfg(not(feature = "gui"))]
        let gui_on = false;

        tracing::info!(
            plugin = self.meta.name,
            version = self.meta.version,
            theme = self.theme.preset.as_str(),
            prefix = self.prefix_style.as_str(),
            locales = %locales_list,
            gui = gui_on,
            "ExaApp initialized"
        );

        let _ = prefix;
        let autosaves = langs_autosave.into_iter().collect();
        Ok(Arc::new(ExaApp {
            meta: self.meta,
            fs,
            config,
            i18n,
            player_langs,
            perms,
            kit,
            autosaves: Mutex::new(autosaves),
            unload_hooks: Mutex::new(Vec::new()),
            #[cfg(feature = "gui")]
            gui,
            #[cfg(feature = "updater")]
            updater,
        }))
    }
}

type UnloadHook = Box<dyn FnOnce() + Send + Sync>;

/// Готовый рантайм-контейнер инфраструктуры `Exa*`-плагина.
pub struct ExaApp<C> {
    pub meta: ExaMeta,
    pub fs: Arc<PluginFs>,
    pub config: Arc<JsonConfig<C>>,
    pub i18n: Arc<I18n>,
    pub player_langs: Arc<PlayerLocaleStore>,
    pub perms: PermRegistry,
    pub kit: ExaCommandKit,
    autosaves: Mutex<Vec<AutoSaveHandle>>,
    unload_hooks: Mutex<Vec<UnloadHook>>,
    #[cfg(feature = "gui")]
    pub gui: Option<Arc<GuiManager>>,
    #[cfg(feature = "updater")]
    pub updater: Option<Arc<GitHubUpdater>>,
}

impl<C> ExaApp<C> {
    /// Возвращает актуальный префикс плагина (синхронизируется с `/style` и `/reload`).
    #[must_use]
    pub fn prefix(&self) -> ExaPrefix {
        self.kit.current_prefix()
    }

    /// Возвращает актуальную цветовую тему плагина.
    #[must_use]
    pub fn theme(&self) -> ExaTheme {
        self.kit.current_theme()
    }

    /// Включены ли декоративные стеклянные рамки/панели в GUI (по умолчанию `false`).
    #[must_use]
    pub fn gui_borders(&self) -> bool {
        self.kit.current_gui_borders()
    }

    /// Регистрирует команду в `Context` с правом `<plugin_name>:<perm_short>`.
    pub async fn register_command(&self, context: &Context, command: Command, perm_short: &str) {
        context
            .register_command(command, self.perms.node(perm_short))
            .await;
    }

    /// Возвращает `GuiManager` (если фича `gui` и `.with_gui()` были включены).
    #[cfg(feature = "gui")]
    #[must_use]
    pub fn gui(&self) -> Option<&Arc<GuiManager>> {
        self.gui.as_ref()
    }

    /// Регистрирует `AutoSaveHandle`, чтобы он жил до `shutdown()`.
    pub fn track_autosave(&self, handle: AutoSaveHandle) {
        self.autosaves
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(handle);
    }

    /// Регистрирует произвольный синхронный хук сброса/очистки при `shutdown()`.
    pub fn track_unload<F>(&self, hook: F)
    where
        F: FnOnce() + Send + Sync + 'static,
    {
        self.unload_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Box::new(hook));
    }

    /// Привязывает `DirtyStore`: опционально запускает автосейв и гарантирует `flush_on_unload()` в `shutdown()`.
    pub fn track_dirty<T>(&self, store: &Arc<DirtyStore<T>>, autosave_ticks: Option<u64>)
    where
        T: Default + Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        if let Some(t) = autosave_ticks {
            let ticks = t.max(1);
            self.track_autosave(store.start_autosave(ticks, ticks));
        }
        let s = Arc::clone(store);
        self.track_unload(move || s.flush_on_unload());
    }

    /// Привязывает `ShardedPlayerStore`: опционально запускает автосейв и гарантирует `flush_on_unload()` в `shutdown()`.
    pub fn track_sharded<T>(
        &self,
        store: &Arc<ShardedPlayerStore<T>>,
        autosave_ticks: Option<u64>,
    ) where
        T: Default + Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        if let Some(t) = autosave_ticks {
            let ticks = t.max(1);
            self.track_autosave(store.start_autosave(ticks, ticks));
        }
        let s = Arc::clone(store);
        self.track_unload(move || s.flush_on_unload());
    }

    /// Привязывает `PlayerNameCache`: опционально запускает автосейв и гарантирует `flush_on_unload()` в `shutdown()`.
    pub fn track_name_cache(&self, cache: &Arc<PlayerNameCache>, autosave_ticks: Option<u64>) {
        if let Some(t) = autosave_ticks {
            let ticks = t.max(1);
            self.track_autosave(cache.start_autosave(ticks, ticks));
        }
        let c = Arc::clone(cache);
        self.track_unload(move || c.flush_on_unload());
    }

    /// Привязывает `BufferedNdjsonLog`: опционально запускает автосброс и гарантирует `flush_on_unload()` в `shutdown()`.
    pub fn track_log<T>(&self, log: &Arc<BufferedNdjsonLog<T>>, autoflush_ticks: Option<u64>)
    where
        T: Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        if let Some(t) = autoflush_ticks {
            let ticks = t.max(1);
            self.track_autosave(log.start_autoflush(ticks, ticks));
        }
        let l = Arc::clone(log);
        self.track_unload(move || l.flush_on_unload());
    }

    /// Привязывает `SpatialJournal`: запускает фоновый автосброс с бюджетом и гарантирует `flush_on_unload()` в `shutdown()`.
    pub fn track_spatial_journal(
        &self,
        journal: &Arc<SpatialJournal>,
        autoflush_ticks: Option<u64>,
        max_records_per_tick: usize,
    ) {
        if let Some(t) = autoflush_ticks {
            let ticks = t.max(1);
            self.track_autosave(journal.start_autoflush_budget(
                ticks,
                ticks,
                max_records_per_tick.max(1),
            ));
        }
        let j = Arc::clone(journal);
        self.track_unload(move || j.flush_on_unload());
    }

    /// Корректно завершает работу: останавливает все отслеживаемые задачи,
    /// сбрасывает все хранилища/логи и закрывает GUI (вызывать в `on_unload`).
    pub fn shutdown(&self) {
        let handles: Vec<AutoSaveHandle> = {
            let mut guard = self
                .autosaves
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for h in handles {
            h.cancel();
        }

        let hooks: Vec<UnloadHook> = {
            let mut guard = self
                .unload_hooks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for hook in hooks {
            hook();
        }

        #[cfg(feature = "gui")]
        if let Some(ref mgr) = self.gui {
            mgr.shutdown();
        }
        self.player_langs.flush_on_unload();
    }
}