use std::sync::Arc;

use pumpkin_plugin_api::TextComponent;
use pumpkin_plugin_api::command::{
    Arg, CommandError, CommandNode, CommandSender, ConsumedArgs,
};
#[cfg(feature = "i18n")]
use pumpkin_plugin_api::command::{ArgumentType, StringType};
#[cfg(any(feature = "i18n", feature = "storage"))]
use pumpkin_plugin_api::command::{CommandSuggestion, CommandSuggestions, SuggestionRequest};
use pumpkin_plugin_api::command_wit::Number;
use pumpkin_plugin_api::commands::CommandHandler;
#[cfg(any(feature = "i18n", feature = "storage"))]
use pumpkin_plugin_api::commands::CommandSuggestionHandler;
use pumpkin_plugin_api::common::BlockPos;
use pumpkin_plugin_api::player::Player;
#[cfg(feature = "storage")]
use pumpkin_plugin_api::Server;

#[cfg(feature = "storage")]
use crate::name_cache::PlayerNameCache;

use crate::ExaMeta;
use crate::perm::PermRegistry;
use crate::text::{ExaPrefix, legacy};

#[cfg(feature = "i18n")]
use crate::i18n::{I18n, PlayerLocaleStore};

#[cfg(feature = "updater")]
use crate::updater::{GitHubUpdater, UpdateCheckResult};

/// Отправляет `TextComponent` отправителю команды (`CommandSender`).
pub fn send_reply(sender: &CommandSender, comp: TextComponent) {
    sender.send_message(comp);
}

/// Проверяет, что команду вызвал игрок, иначе возвращает `CommandError::CommandFailed`.
pub fn require_player(
    sender: &CommandSender,
    error_legacy: &str,
    prefix: Option<&ExaPrefix>,
) -> Result<Player, CommandError> {
    sender.as_player().ok_or_else(|| {
        let comp = match prefix {
            Some(pfx) => pfx.legacy(error_legacy),
            None => legacy(error_legacy),
        };
        CommandError::CommandFailed(comp)
    })
}

/// Асинхронная проверка права `<plugin>:<short_node>` у `CommandSender`.
pub async fn require_perm(
    sender: &CommandSender,
    perms: PermRegistry,
    short_node: &str,
) -> Result<(), CommandError> {
    if sender.has_permission(perms.node(short_node)).await {
        Ok(())
    } else {
        Err(CommandError::PermissionDenied)
    }
}

/// Извлекает строковый аргумент из `ConsumedArgs`.
#[must_use]
pub fn get_arg_str(args: &ConsumedArgs, key: &str) -> Option<String> {
    match args.get_value(key) {
        Arg::Simple(s)
        | Arg::Msg(s)
        | Arg::ResourceLocation(s)
        | Arg::Item(s)
        | Arg::Block(s) => Some(s),
        _ => None,
    }
}

/// Извлекает целочисленный аргумент (`int32`, `int64`, `time`) из `ConsumedArgs`.
#[must_use]
pub fn get_arg_i64(args: &ConsumedArgs, key: &str) -> Option<i64> {
    match args.get_value(key) {
        Arg::Num(Ok(Number::Int64(n))) => Some(n),
        Arg::Num(Ok(Number::Int32(n))) => Some(i64::from(n)),
        Arg::Time(t) => Some(i64::from(t)),
        _ => None,
    }
}

/// Извлекает число с плавающей точкой (`float64`, `float32`, `int*`) из `ConsumedArgs`.
#[must_use]
pub fn get_arg_f64(args: &ConsumedArgs, key: &str) -> Option<f64> {
    match args.get_value(key) {
        Arg::Num(Ok(Number::Float64(n))) => Some(n),
        Arg::Num(Ok(Number::Float32(n))) => Some(f64::from(n)),
        Arg::Num(Ok(Number::Int64(n))) => Some(n as f64),
        Arg::Num(Ok(Number::Int32(n))) => Some(f64::from(n)),
        _ => None,
    }
}

/// Извлекает булев аргумент из `ConsumedArgs`.
#[must_use]
pub fn get_arg_bool(args: &ConsumedArgs, key: &str) -> Option<bool> {
    match args.get_value(key) {
        Arg::Bool(b) => Some(b),
        _ => None,
    }
}

/// Извлекает список игроков (селектор `@p`, `@a`, ник) из `ConsumedArgs`.
#[must_use]
pub fn get_arg_players(args: &ConsumedArgs, key: &str) -> Option<Vec<Player>> {
    match args.get_value(key) {
        Arg::Players(list) => Some(list),
        _ => None,
    }
}

/// Извлекает целочисленную позицию блока (`BlockPos`) из `ConsumedArgs`.
#[must_use]
pub fn get_arg_block_pos(args: &ConsumedArgs, key: &str) -> Option<BlockPos> {
    match args.get_value(key) {
        Arg::BlockPos(pos) => Some(pos),
        _ => None,
    }
}

/// Запись справки для `/<plugin> help`.
#[derive(Debug, Clone)]
pub struct HelpEntry {
    pub usage: String,
    pub description: String,
    /// Опциональный ключ перевода в `I18n` (если не найден — используется `description`).
    pub description_key: Option<String>,
    /// Опциональное короткое право (без `<plugin>:`): если задано, строка скрывается без права.
    pub perm_short: Option<String>,
}

impl HelpEntry {
    #[must_use]
    pub fn new(usage: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            usage: usage.into(),
            description: description.into(),
            description_key: None,
            perm_short: None,
        }
    }

    /// Задаёт ключ локализации для описания команды (с запасным английским текстом в `description`).
    #[must_use]
    pub fn desc_key(mut self, key: impl Into<String>) -> Self {
        self.description_key = Some(key.into());
        self
    }

    #[must_use]
    pub fn perm(mut self, short_node: impl Into<String>) -> Self {
        self.perm_short = Some(short_node.into());
        self
    }
}

/// Общий контекст для построения стандартных подкоманд экосистемы `Exa*`.
#[derive(Clone)]
pub struct ExaCommandKit {
    pub meta: ExaMeta,
    pub perms: PermRegistry,
    pub prefix: ExaPrefix,
    pub description: String,
    pub authors: String,
    pub reload_hook: Option<Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    #[cfg(feature = "i18n")]
    pub i18n: Option<Arc<I18n>>,
    #[cfg(feature = "i18n")]
    pub player_langs: Option<Arc<PlayerLocaleStore>>,
    #[cfg(feature = "updater")]
    pub updater: Option<Arc<GitHubUpdater>>,
}

impl ExaCommandKit {
    #[must_use]
    pub fn new(meta: ExaMeta) -> Self {
        Self {
            meta,
            perms: PermRegistry::new(meta.name),
            prefix: ExaPrefix::standard(meta.name),
            description: String::new(),
            authors: String::new(),
            reload_hook: None,
            #[cfg(feature = "i18n")]
            i18n: None,
            #[cfg(feature = "i18n")]
            player_langs: None,
            #[cfg(feature = "updater")]
            updater: None,
        }
    }

    #[must_use]
    pub fn prefix(mut self, prefix: ExaPrefix) -> Self {
        self.prefix = prefix;
        self
    }

    #[must_use]
    pub fn info(mut self, description: impl Into<String>, authors: impl Into<String>) -> Self {
        self.description = description.into();
        self.authors = authors.into();
        self
    }

    #[must_use]
    pub fn on_reload<F>(mut self, hook: F) -> Self
    where
        F: Fn() -> Result<(), String> + Send + Sync + 'static,
    {
        self.reload_hook = Some(Arc::new(hook));
        self
    }

    #[cfg(feature = "i18n")]
    #[must_use]
    pub fn with_i18n(
        mut self,
        i18n: Arc<I18n>,
        player_langs: Option<Arc<PlayerLocaleStore>>,
    ) -> Self {
        self.i18n = Some(i18n);
        self.player_langs = player_langs;
        self
    }

    #[cfg(feature = "updater")]
    #[must_use]
    pub fn with_updater(mut self, updater: Arc<GitHubUpdater>) -> Self {
        self.updater = Some(updater);
        self
    }

    /// Подкоманда `about`.
    #[must_use]
    pub fn about_node(&self, literal_name: &str) -> CommandNode {
        CommandNode::literal(literal_name).execute(AboutCmd(self.clone()))
    }

    /// Подкоманда `help`.
    #[must_use]
    pub fn help_node(&self, literal_name: &str, entries: Vec<HelpEntry>) -> CommandNode {
        CommandNode::literal(literal_name).execute(HelpCmd {
            kit: self.clone(),
            entries,
        })
    }

    /// Подкоманда `reload` с проверкой `<plugin>:<perm_short>`.
    #[must_use]
    pub fn reload_node(&self, literal_name: &str, perm_short: &str) -> CommandNode {
        CommandNode::literal(literal_name).execute(ReloadCmd {
            kit: self.clone(),
            perm_short: perm_short.to_owned(),
        })
    }

    /// Подкоманда `lang [auto | <code>]` с автодополнением языков.
    #[cfg(feature = "i18n")]
    #[must_use]
    pub fn lang_node(&self, literal_name: &str, perm_short: Option<&str>) -> CommandNode {
        let perm = perm_short.map(str::to_owned);
        CommandNode::literal(literal_name)
            .execute(LangCmd {
                kit: self.clone(),
                perm_short: perm.clone(),
                has_arg: false,
            })
            .then(
                CommandNode::argument("locale", &ArgumentType::String(StringType::SingleWord))
                    .suggest(LangSuggest(self.clone()))
                    .execute(LangCmd {
                        kit: self.clone(),
                        perm_short: perm,
                        has_arg: true,
                    }),
            )
    }

    /// Подкоманда `checkupdate` с проверкой `<plugin>:<perm_short>`.
    #[cfg(feature = "updater")]
    #[must_use]
    pub fn checkupdate_node(&self, literal_name: &str, perm_short: &str) -> CommandNode {
        CommandNode::literal(literal_name).execute(CheckUpdateCmd {
            kit: self.clone(),
            perm_short: perm_short.to_owned(),
        })
    }

    fn format_reply(&self, sender: &CommandSender, fallback_legacy: &str, i18n_key: &str, args: &[(&str, &str)]) -> TextComponent {
        #[cfg(feature = "i18n")]
        if let Some(ref i18n) = self.i18n {
            let translated = i18n.tr_sender(sender, self.player_langs.as_deref(), i18n_key, args);
            if translated != i18n_key {
                return self.prefix.legacy(&translated);
            }
        }
        #[cfg(not(feature = "i18n"))]
        let _ = sender;
        let _ = (i18n_key, args);
        self.prefix.legacy(fallback_legacy)
    }
}

struct AboutCmd(ExaCommandKit);

impl CommandHandler for AboutCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: pumpkin_plugin_api::Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let meta = self.0.meta;
        send_reply(
            &sender,
            self.0
                .prefix
                .legacy(&format!("&b{} &7v{}", meta.name, meta.version)),
        );
        if !self.0.description.is_empty() {
            send_reply(&sender, legacy(&format!("&7{}", self.0.description)));
        }
        if !self.0.authors.is_empty() {
            send_reply(&sender, legacy(&format!("&8Authors: &f{}", self.0.authors)));
        }
        Ok(1)
    }
}

struct HelpCmd {
    kit: ExaCommandKit,
    entries: Vec<HelpEntry>,
}

impl CommandHandler for HelpCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: pumpkin_plugin_api::Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        send_reply(
            &sender,
            self.kit.format_reply(
                &sender,
                &format!("&b{} &7v{} — Commands:", self.kit.meta.name, self.kit.meta.version),
                "cmd.help.header",
                &[
                    ("plugin", self.kit.meta.name),
                    ("version", self.kit.meta.version),
                ],
            ),
        );
        for entry in &self.entries {
            if let Some(ref perm) = entry.perm_short
                && !sender.has_permission(self.kit.perms.node(perm)).await
            {
                continue;
            }
            let desc = resolve_help_desc(&self.kit, &sender, entry);
            send_reply(&sender, legacy(&format!("&b{} &8- &7{desc}", entry.usage)));
        }
        Ok(1)
    }
}

fn resolve_help_desc(kit: &ExaCommandKit, sender: &CommandSender, entry: &HelpEntry) -> String {
    #[cfg(feature = "i18n")]
    if let (Some(i18n), Some(key)) = (&kit.i18n, &entry.description_key) {
        let translated = i18n.tr_sender(sender, kit.player_langs.as_deref(), key, &[]);
        if translated != *key {
            return translated;
        }
    }
    #[cfg(not(feature = "i18n"))]
    let _ = (kit, sender);
    entry.description.clone()
}

struct ReloadCmd {
    kit: ExaCommandKit,
    perm_short: String,
}

impl CommandHandler for ReloadCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: pumpkin_plugin_api::Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        require_perm(&sender, self.kit.perms, &self.perm_short).await?;

        #[cfg(feature = "i18n")]
        if let Some(ref i18n) = self.kit.i18n {
            i18n.reload();
        }

        if let Some(ref hook) = self.kit.reload_hook
            && let Err(err) = hook()
        {
            return Err(CommandError::CommandFailed(
                self.kit.prefix.legacy(&format!("&cReload failed: {err}")),
            ));
        }

        send_reply(
            &sender,
            self.kit
                .format_reply(&sender, "&aConfiguration reloaded.", "cmd.reload.ok", &[]),
        );
        Ok(1)
    }
}

#[cfg(feature = "i18n")]
struct LangCmd {
    kit: ExaCommandKit,
    perm_short: Option<String>,
    has_arg: bool,
}

#[cfg(feature = "i18n")]
impl CommandHandler for LangCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: pumpkin_plugin_api::Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        if let Some(ref perm) = self.perm_short {
            require_perm(&sender, self.kit.perms, perm).await?;
        }

        let (Some(i18n), Some(langs)) = (&self.kit.i18n, &self.kit.player_langs) else {
            return Err(CommandError::CommandFailed(
                self.kit
                    .prefix
                    .legacy("&cPer-player languages are not enabled."),
            ));
        };

        let player = require_player(&sender, "&cOnly players can change their language.", Some(&self.kit.prefix))?;
        let uuid = crate::uuid::ExaUuid::from_wit(player.get_id());

        if !self.has_arg {
            let current = langs
                .get_override(uuid)
                .unwrap_or_else(|| "auto".to_owned());
            let avail = i18n.available_locales().join("&7, &b");
            send_reply(
                &sender,
                self.kit.prefix.legacy(&format!(
                    "&7Current: &b{current}&7. Available: &bauto&7, &b{avail}"
                )),
            );
            return Ok(1);
        }

        let chosen = get_arg_str(&args, "locale").unwrap_or_default();
        let norm = crate::i18n::normalize_locale(&chosen);

        if norm == "auto" {
            langs.set_player_locale(uuid, None);
            send_reply(
                &sender,
                self.kit
                    .format_reply(&sender, "&aLanguage set to auto.", "cmd.lang.auto", &[]),
            );
            return Ok(1);
        }

        if !i18n.has_locale(&norm) {
            return Err(CommandError::CommandFailed(
                self.kit
                    .prefix
                    .legacy(&format!("&cUnknown locale '&e{chosen}&c'.")),
            ));
        }

        langs.set_player_locale(uuid, Some(&norm));
        send_reply(
            &sender,
            self.kit.format_reply(
                &sender,
                &format!("&aLanguage set to &b{norm}&a."),
                "cmd.lang.set",
                &[("locale", &norm)],
            ),
        );
        Ok(1)
    }
}

#[cfg(feature = "i18n")]
struct LangSuggest(ExaCommandKit);

#[cfg(feature = "i18n")]
impl CommandSuggestionHandler for LangSuggest {
    async fn suggest(
        &self,
        _sender: CommandSender,
        _server: pumpkin_plugin_api::Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let mut values = vec![CommandSuggestion {
            value: "auto".to_owned(),
            tooltip: None,
        }];
        if let Some(ref i18n) = self.0.i18n {
            for code in i18n.available_locales() {
                values.push(CommandSuggestion {
                    value: code,
                    tooltip: None,
                });
            }
        }
        CommandSuggestions {
            start: request.start,
            length: request.remaining.len() as u32,
            values,
        }
    }
}

#[cfg(feature = "updater")]
struct CheckUpdateCmd {
    kit: ExaCommandKit,
    perm_short: String,
}

#[cfg(feature = "updater")]
impl CommandHandler for CheckUpdateCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: pumpkin_plugin_api::Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        require_perm(&sender, self.kit.perms, &self.perm_short).await?;

        let Some(ref updater) = self.kit.updater else {
            return Err(CommandError::CommandFailed(
                self.kit.prefix.legacy("&cUpdater is not configured."),
            ));
        };

        match updater.check().await {
            UpdateCheckResult::UpToDate { current } => {
                send_reply(
                    &sender,
                    self.kit
                        .prefix
                        .legacy(&format!("&aYou are running the latest version (&b{current}&a).")),
                );
            }
            UpdateCheckResult::UpdateAvailable(info) => {
                send_reply(&sender, info.to_component(Some(&self.kit.prefix), None));
            }
            UpdateCheckResult::Unavailable { reason } => {
                send_reply(
                    &sender,
                    self.kit
                        .prefix
                        .legacy(&format!("&eCould not check for updates: &7{reason}")),
                );
            }
        }
        Ok(1)
    }
}

/// Готовый `CommandSuggestionHandler` для аргумента с ником игрока:
/// предлагает онлайн-игроков с сервера + оффлайн-игроков из `PlayerNameCache`.
#[cfg(feature = "storage")]
#[derive(Clone)]
pub struct ExaPlayerSuggest {
    cache: Option<Arc<PlayerNameCache>>,
    limit: usize,
}

#[cfg(feature = "storage")]
impl ExaPlayerSuggest {
    #[must_use]
    pub const fn new(cache: Option<Arc<PlayerNameCache>>) -> Self {
        Self { cache, limit: 25 }
    }

    #[must_use]
    pub const fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }
}

#[cfg(feature = "storage")]
impl CommandSuggestionHandler for ExaPlayerSuggest {
    async fn suggest(
        &self,
        _sender: CommandSender,
        server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let prefix = request.remaining.trim().to_ascii_lowercase();
        let mut names = std::collections::BTreeSet::new();

        for player in server.get_all_players() {
            let name = player.get_name();
            if name.to_ascii_lowercase().starts_with(&prefix) {
                names.insert(name);
            }
        }

        if let Some(ref cache) = self.cache {
            for name in cache.suggest_names(&prefix, self.limit) {
                names.insert(name);
            }
        }

        let values = names
            .into_iter()
            .take(self.limit)
            .map(|value| CommandSuggestion {
                value,
                tooltip: None,
            })
            .collect();

        CommandSuggestions {
            start: request.start,
            length: request.remaining.len() as u32,
            values,
        }
    }
}