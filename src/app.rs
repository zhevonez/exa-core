use std::sync::Arc;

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
use crate::perm::{PermBuilder, PermRegistry};
use crate::storage::AutoSaveHandle;
use crate::text::ExaPrefix;

#[cfg(feature = "gui")]
use crate::gui::GuiManager;

#[cfg(feature = "updater")]
use crate::updater::GitHubUpdater;

/// Настройка и запуск стандартной инфраструктуры `Exa*`-плагина.
pub struct ExaAppBuilder<C> {
    meta: ExaMeta,
    description: String,
    authors: String,
    config_file: String,
    embedded_locales: Vec<(&'static str, &'static str)>,
    locale_extractor: fn(&C) -> String,
    prefix_extractor: Option<fn(&C) -> String>,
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
            description: String::new(),
            authors: String::new(),
            config_file: "config.json".to_owned(),
            embedded_locales: Vec::new(),
            locale_extractor,
            prefix_extractor: None,
            langs_autosave_ticks: Some(20 * 60),
            permissions: Vec::new(),
            #[cfg(feature = "gui")]
            enable_gui: false,
            #[cfg(feature = "updater")]
            updater_repo: None,
        }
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

        let (default_locale, prefix) = config.read(|cfg| {
            let loc = (self.locale_extractor)(cfg);
            let pfx = match self.prefix_extractor {
                Some(ext) => ExaPrefix::from_legacy(ext(cfg)),
                None => ExaPrefix::standard(self.meta.name),
            };
            (loc, pfx)
        });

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

        let cfg_reload = Arc::clone(&config);
        let i18n_reload = Arc::clone(&i18n);
        let loc_extractor = self.locale_extractor;

        let kit = ExaCommandKit::new(self.meta)
            .prefix(prefix.clone())
            .info(self.description, self.authors)
            .with_i18n(Arc::clone(&i18n), Some(Arc::clone(&player_langs)))
            .on_reload(move || {
                cfg_reload.reload().map_err(|e| e.to_string())?;
                let new_loc = cfg_reload.read(loc_extractor);
                i18n_reload.set_default_locale(&new_loc);
                Ok(())
            });

        #[cfg(feature = "updater")]
        let kit = if let Some(ref upd) = updater {
            kit.with_updater(Arc::clone(upd))
        } else {
            kit
        };

        Ok(Arc::new(ExaApp {
            meta: self.meta,
            fs,
            config,
            i18n,
            player_langs,
            perms,
            prefix,
            kit,
            _langs_autosave: langs_autosave,
            #[cfg(feature = "gui")]
            gui,
            #[cfg(feature = "updater")]
            updater,
        }))
    }
}

/// Готовый рантайм-контейнер инфраструктуры `Exa*`-плагина.
pub struct ExaApp<C> {
    pub meta: ExaMeta,
    pub fs: Arc<PluginFs>,
    pub config: Arc<JsonConfig<C>>,
    pub i18n: Arc<I18n>,
    pub player_langs: Arc<PlayerLocaleStore>,
    pub perms: PermRegistry,
    pub prefix: ExaPrefix,
    pub kit: ExaCommandKit,
    _langs_autosave: Option<AutoSaveHandle>,
    #[cfg(feature = "gui")]
    pub gui: Option<Arc<GuiManager>>,
    #[cfg(feature = "updater")]
    pub updater: Option<Arc<GitHubUpdater>>,
}

impl<C> ExaApp<C> {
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

    /// Корректно завершает работу (вызывать в `on_unload`).
    pub fn shutdown(&self) {
        #[cfg(feature = "gui")]
        if let Some(ref mgr) = self.gui {
            mgr.shutdown();
        }
        self.player_langs.flush_on_unload();
    }
}