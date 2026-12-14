#![cfg(target_family = "wasm")]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use exa_core::prelude::*;
use pumpkin_plugin_api::command::{Command, CommandError, CommandNode, CommandSender, ConsumedArgs};
use pumpkin_plugin_api::commands::CommandHandler;
use pumpkin_plugin_api::ipc::{IpcMessage, PluginId};
use pumpkin_plugin_api::permission::PermissionLevel;
use pumpkin_plugin_api::permissions::{FS_READ_DATA, FS_WRITE_DATA, HTTP_OUTBOUND};
use pumpkin_plugin_api::{Context, Plugin, PluginMetadata, Screen, Server, TextComponent, register_plugin};
use serde::{Deserialize, Serialize};

const META: ExaMeta = ExaMeta {
    name: "ExaSmoke",
    version: env!("CARGO_PKG_VERSION"),
};

const EN_US: &str = r#"{
  "cmd": {
    "reload": { "ok": "&aExaSmoke config & locales reloaded!" },
    "lang": {
      "auto": "&aLanguage set to auto-detect.",
      "set": "&aLanguage switched to &b{locale}&a."
    }
  },
  "menu": {
    "title": "&8ExaSmoke Menu",
    "page_info": "&ePage &b{page}&7/&b5",
    "counter": "&eClicks: &b{count}",
    "counter_lore": [
      "&7Click to update &bin-place",
      "&7Cooldown: &e1s"
    ],
    "confirm_open": "&cReset Counter?",
    "next": "&aNext Page ->",
    "prev": "&c<- Prev Page"
  }
}"#;

const RU_RU: &str = r#"{
  "cmd": {
    "reload": { "ok": "&aКонфиг и переводы ExaSmoke перезагружены!" },
    "lang": {
      "auto": "&aВключено автоопределение языка.",
      "set": "&aЯзык изменён на &b{locale}&a."
    }
  },
  "menu": {
    "title": "&8Меню ExaSmoke",
    "page_info": "&eСтраница &b{page}&7/&b5",
    "counter": "&eКликов: &b{count}",
    "counter_lore": [
      "&7Нажмите для обновления &bin-place",
      "&7Кулдаун: &e1s"
    ],
    "confirm_open": "&cСбросить счётчик?",
    "next": "&aСледующая стр. ->",
    "prev": "&c<- Предыдущая стр."
  }
}"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct SmokeConfig {
    default_language: String,
    prefix: String,
    click_cooldown: String,
}

impl Default for SmokeConfig {
    fn default() -> Self {
        Self {
            default_language: "en_us".to_owned(),
            prefix: "&8[&bExaSmoke&8] &r".to_owned(),
            click_cooldown: "1s".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SmokePlayerStats {
    clicks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SmokeAuditLine {
    player: String,
    action: String,
}

struct SmokeState {
    app: Arc<ExaApp<SmokeConfig>>,
    player_stats: Arc<ShardedPlayerStore<SmokePlayerStats>>,
    _autosave_stats: AutoSaveHandle,
    audit: NdjsonLog<SmokeAuditLine>,
    cooldowns: CooldownMap<ExaUuid>,
    ipc_router: ExaIpcRouter,
    live_counter: AtomicU64,
}

struct SmokePlugin {
    state: OnceLock<Arc<SmokeState>>,
}

impl Plugin for SmokePlugin {
    fn new() -> Self {
        Self {
            state: OnceLock::new(),
        }
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: META.name.into(),
            version: META.version.into(),
            authors: vec!["Exa Ecosystem".into()],
            description: "exa-core v0.3.1 smoke test plugin".into(),
            dependencies: Vec::new(),
            permissions: vec![
                FS_READ_DATA.into(),
                FS_WRITE_DATA.into(),
                HTTP_OUTBOUND.into(),
            ],
        }
    }

    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        let perms = PermRegistry::new(META.name);
        let app = ExaAppBuilder::<SmokeConfig>::new(META, |c| c.default_language.clone())
            .info("exa-core v0.3.1 smoke-test plugin", "Exa")
            .locales(&[("en_us", EN_US), ("ru_ru", RU_RU)])
            .prefix_from_config(|c| c.prefix.clone())
            .permissions([
                perms
                    .builder("use")
                    .description("Base smoke test command")
                    .default_allow(),
                perms
                    .builder("admin")
                    .description("Admin smoke test subcommands")
                    .default_op(PermissionLevel::Two),
            ])
            .with_gui()
            .with_github_updater("Pumpkin-MC", "Pumpkin")
            .init(&context)
            .map_err(|e| e.to_string())?;

        let player_stats = ShardedPlayerStore::<SmokePlayerStats>::load(
            Arc::clone(&app.fs),
            "players",
            JsonFormat::Compact,
        );
        let autosave_stats = player_stats.start_autosave(20 * 15, 20 * 15);
        let audit = NdjsonLog::new(Arc::clone(&app.fs), "audit.ndjson");

        let ipc_router = ExaIpcRouter::new();
        ipc_router.register::<(), u64, _, _>("smoke.ping", |_sender, ()| async move { Ok(42) });

        let state = Arc::new(SmokeState {
            app: Arc::clone(&app),
            player_stats,
            _autosave_stats: autosave_stats,
            audit,
            cooldowns: CooldownMap::new(),
            ipc_router,
            live_counter: AtomicU64::new(0),
        });
        let _ = self.state.set(Arc::clone(&state));

        let root = Command::new(&["exasmoke".into()], "exa-core smoke test")
            .then(app.kit.about_node("about"))
            .then(app.kit.help_node(
                "help",
                vec![
                    HelpEntry::new("/exasmoke about", "Plugin info"),
                    HelpEntry::new("/exasmoke lang [auto|code]", "Switch language"),
                    HelpEntry::new("/exasmoke gui", "Open in-place paginated GUI"),
                    HelpEntry::new("/exasmoke editgui", "Open editable GUI with NBT snapshot"),
                    HelpEntry::new("/exasmoke fs", "Test ShardedStore & NdjsonLog"),
                    HelpEntry::new("/exasmoke checkupdate", "Test GitHubUpdater").perm("admin"),
                    HelpEntry::new("/exasmoke reload", "Reload config & i18n").perm("admin"),
                ],
            ))
            .then(app.kit.reload_node("reload", "admin"))
            .then(app.kit.lang_node("lang", None))
            .then(app.kit.checkupdate_node("checkupdate", "admin"))
            .then(CommandNode::literal("gui").execute(OpenMenuCmd(Arc::clone(&state))))
            .then(CommandNode::literal("editgui").execute(OpenEditCmd(Arc::clone(&state))))
            .then(CommandNode::literal("fs").execute(TestFsCmd(Arc::clone(&state))));

        app.register_command(&context, root, "use").await;
        tracing::info!("ExaSmoke v0.3.1 loaded");
        Ok(())
    }

    async fn on_unload(&self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        if let Some(st) = self.state.get() {
            st.player_stats.flush_on_unload();
            st.app.shutdown();
        }
        Ok(())
    }

    async fn handle_ipc_message(
        &self,
        sender: PluginId,
        message: IpcMessage,
    ) -> Result<IpcMessage, String> {
        let Some(st) = self.state.get() else {
            return Err("plugin not initialized".to_owned());
        };
        st.ipc_router.dispatch(sender, message).await
    }
}

struct OpenMenuCmd(Arc<SmokeState>);

impl CommandHandler for OpenMenuCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let player = require_player(&sender, "&cPlayers only.", None)?;
        let locale = self.0.app.player_langs.resolve_for_player(&player);
        if let Some(gui) = self.0.app.gui() {
            gui.open(
                &server,
                &player,
                SmokeMenuScreen {
                    state: Arc::clone(&self.0),
                    page: AtomicUsize::new(0),
                    locale,
                },
            )
            .await;
        }
        Ok(1)
    }
}

struct OpenEditCmd(Arc<SmokeState>);

impl CommandHandler for OpenEditCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let player = require_player(&sender, "&cPlayers only.", None)?;
        if let Some(gui) = self.0.app.gui() {
            gui.open(&server, &player, SmokeEditableScreen).await;
        }
        Ok(1)
    }
}

struct TestFsCmd(Arc<SmokeState>);

impl CommandHandler for TestFsCmd {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let player = require_player(&sender, "&cPlayers only.", None)?;
        let uuid = ExaUuid::from_wit(player.get_id());
        let clicks = self
            .0
            .player_stats
            .mutate(uuid, |s| {
                s.clicks += 1;
                s.clicks
            })
            .unwrap_or(0);
        let _ = self.0.audit.append(&SmokeAuditLine {
            player: player.get_name(),
            action: format!("fs_probe:{clicks}"),
        });
        send_reply(
            &sender,
            self.0
                .app
                .prefix
                .legacy(&format!("&aSharded clicks=&b{clicks}&a, NDJSON appended.")),
        );
        Ok(1)
    }
}

struct SmokeMenuScreen {
    state: Arc<SmokeState>,
    page: AtomicUsize,
    locale: String,
}

impl GuiScreen for SmokeMenuScreen {
    fn screen_type(&self) -> Screen {
        Screen::Generic9x3
    }

    fn title(&self, _ctx: &GuiContext<'_>) -> TextComponent {
        legacy(&self.state.app.i18n.tr(&self.locale, "menu.title", &[]))
    }

    async fn render(&self, _ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)> {
        let page = self.page.load(Ordering::Relaxed);
        let page_num = (page + 1).to_string();
        let count = self.state.live_counter.load(Ordering::Relaxed);
        let count_str = format_compact(count);

        let page_label = self
            .state
            .app
            .i18n
            .tr(&self.locale, "menu.page_info", &[("page", &page_num)]);
        let counter_label = self
            .state
            .app
            .i18n
            .tr(&self.locale, "menu.counter", &[("count", &count_str)]);
        let counter_lore = self
            .state
            .app
            .i18n
            .tr_list(&self.locale, "menu.counter_lore", &[]);
        let confirm_label = self
            .state
            .app
            .i18n
            .tr(&self.locale, "menu.confirm_open", &[]);
        let prev_label = self.state.app.i18n.tr(&self.locale, "menu.prev", &[]);
        let next_label = self.state.app.i18n.tr(&self.locale, "menu.next", &[]);

        vec![
            (
                4,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:paper", (page as u8 + 1).min(64))
                        .name(page_label)
                        .add_lore(format!("&8[{}]", progress_bar((page + 1) as f64, 5.0, 5, "&a|", "&7."))),
                ),
            ),
            (
                13,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:diamond", 1)
                        .name(counter_label)
                        .lore(counter_lore)
                        .glint(true),
                ),
            ),
            (
                15,
                GuiSlot::Spec(GuiItemSpec::new("minecraft:barrier", 1).name(confirm_label)),
            ),
            (
                18,
                GuiSlot::Spec(GuiItemSpec::new("minecraft:arrow", 1).name(prev_label)),
            ),
            (
                26,
                GuiSlot::Spec(GuiItemSpec::new("minecraft:arrow", 1).name(next_label)),
            ),
        ]
    }

    async fn on_click(&self, ctx: &GuiClickContext<'_>) -> ClickOutcome {
        if !ctx.is_top_inventory() {
            return ClickOutcome::Cancel;
        }
        match ctx.raw_slot {
            13 => {
                let cd = self
                    .state
                    .app
                    .config
                    .read(|c| parse_duration(&c.click_cooldown))
                    .unwrap_or_else(|| Duration::from_secs(1));
                if let Err(rem) = self.state.cooldowns.check_and_set(ctx.player_uuid, cd) {
                    let msg_txt = format!("&cWait {}", format_duration_compact(rem));
                    self.state.app.prefix.send(ctx.player, &msg_txt);
                    return ClickOutcome::Cancel;
                }
                self.state.live_counter.fetch_add(1, Ordering::Relaxed);
                ClickOutcome::CancelAndRefresh
            }
            15 => {
                let state = Arc::clone(&self.state);
                let confirm = ConfirmScreen::new(
                    "&cConfirm Counter Reset",
                    GuiItemSpec::new("minecraft:paper", 1).name("&eReset counter to 0?"),
                )
                .on_confirm(move |_cctx| {
                    let st = Arc::clone(&state);
                    Box::pin(async move {
                        st.live_counter.store(0, Ordering::Relaxed);
                        ClickOutcome::Close
                    })
                });
                ClickOutcome::reopen(confirm)
            }
            // In-place пагинация через AtomicUsize + CancelAndRefresh: курсор НЕ сбрасывается!
            18 => {
                let cur = self.page.load(Ordering::Relaxed);
                if cur > 0 {
                    self.page.store(cur - 1, Ordering::Relaxed);
                    ClickOutcome::CancelAndRefresh
                } else {
                    ClickOutcome::Cancel
                }
            }
            26 => {
                let cur = self.page.load(Ordering::Relaxed);
                if cur < 4 {
                    self.page.store(cur + 1, Ordering::Relaxed);
                    ClickOutcome::CancelAndRefresh
                } else {
                    ClickOutcome::Cancel
                }
            }
            _ => ClickOutcome::Cancel,
        }
    }
}

struct SmokeEditableScreen;

impl GuiScreen for SmokeEditableScreen {
    fn screen_type(&self) -> Screen {
        Screen::Generic9x3
    }

    fn policy(&self) -> ClickPolicy {
        ClickPolicy::Editable
    }

    fn allow_drag(&self) -> bool {
        false
    }

    fn title(&self, _ctx: &GuiContext<'_>) -> TextComponent {
        legacy("&2Editable Test Inventory")
    }

    async fn render(&self, _ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)> {
        vec![(
            0,
            GuiSlot::Spec(GuiItemSpec::new("minecraft:apple", 5).name("&aMovable Apple")),
        )]
    }

    async fn on_click(&self, _ctx: &GuiClickContext<'_>) -> ClickOutcome {
        ClickOutcome::Allow
    }

    async fn on_close(&self, ctx: &GuiCloseContext<'_>) {
        if let Ok(snaps) = ItemSnapshot::snapshot_inventory(&ctx.inventory).await {
            let non_empty = snaps.iter().flatten().count();
            tracing::info!(
                player = %ctx.player_name,
                items = non_empty,
                "Editable smoke GUI closed with NBT snapshots"
            );
        }
    }
}

register_plugin!(SmokePlugin);
