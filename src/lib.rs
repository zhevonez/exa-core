#![forbid(unsafe_code)]

pub mod cooldown;
pub mod error;
pub mod fs_safe;
pub mod keyed_tasks;
pub mod money;
pub mod pending;
pub mod perm;
pub mod ranked_index;
pub mod time_fmt;
pub mod uuid;

#[cfg(any(feature = "config", feature = "i18n"))]
pub(crate) mod json_util;

#[cfg(feature = "text")]
pub mod text;

#[cfg(feature = "config")]
pub mod config;

#[cfg(feature = "storage")]
pub mod name_cache;

#[cfg(feature = "storage")]
pub mod log_store;

#[cfg(feature = "storage")]
pub mod storage;

#[cfg(feature = "storage")]
pub mod spatial_journal;

#[cfg(feature = "storage")]
pub mod transfer_wal;

#[cfg(feature = "spatial")]
pub mod spatial;

#[cfg(feature = "i18n")]
pub mod i18n;

#[cfg(feature = "nbt")]
pub mod item_snapshot;

#[cfg(feature = "gui")]
pub mod gui;

#[cfg(any(feature = "gui", feature = "commands"))]
pub mod prompts;

#[cfg(feature = "commands")]
pub mod commands;

#[cfg(feature = "ipc")]
pub mod ipc_bus;

#[cfg(feature = "placeholders")]
pub mod placeholders;

#[cfg(feature = "updater")]
pub mod updater;

#[cfg(feature = "scoreboard")]
pub mod scoreboard;

#[cfg(feature = "bossbar")]
pub mod bossbar;

#[cfg(feature = "forms")]
pub mod forms;

#[cfg(feature = "pdc")]
pub mod pdc;

#[cfg(feature = "app")]
pub mod app;

/// Единый идентификатор плагина для `PluginMetadata`, прав и путей.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExaMeta {
    pub name: &'static str,
    pub version: &'static str,
}

struct FnEventHandler<S, E, F> {
    state: S,
    f: F,
    _kind: core::marker::PhantomData<fn() -> E>,
}

impl<S, E, F> pumpkin_plugin_api::events::EventHandler<E> for FnEventHandler<S, E, F>
where
    S: Clone + Send + Sync + 'static,
    E: pumpkin_plugin_api::events::EventKind + 'static,
    F: for<'a> AsyncFn(
            S,
            pumpkin_plugin_api::Server,
            pumpkin_plugin_api::events::EventRef<'a, E>,
        ) + Send
        + Sync
        + 'static,
{
    async fn handle(
        &self,
        server: pumpkin_plugin_api::Server,
        event: pumpkin_plugin_api::events::EventRef<'_, E>,
    ) {
        (self.f)(self.state.clone(), server, event).await;
    }
}

/// Подписывает async-замыкание на событие Pumpkin без объявления отдельной структуры (`async |state, server, event| { ... }`).
pub fn on_event<E, S, F>(
    context: &pumpkin_plugin_api::Context,
    state: S,
    priority: pumpkin_plugin_api::EventPriority,
    blocking: bool,
    f: F,
) -> u32
where
    E: pumpkin_plugin_api::events::EventKind + 'static,
    S: Clone + Send + Sync + 'static,
    F: for<'a> AsyncFn(
            S,
            pumpkin_plugin_api::Server,
            pumpkin_plugin_api::events::EventRef<'a, E>,
        ) + Send
        + Sync
        + 'static,
{
    context.register_event_handler::<E, _>(
        FnEventHandler {
            state,
            f,
            _kind: core::marker::PhantomData,
        },
        priority,
        blocking,
    )
}

pub mod prelude {
    pub use crate::{ExaMeta, on_event};
    pub use crate::cooldown::CooldownMap;
    pub use crate::error::{ExaError, Result as ExaResult};
    pub use crate::keyed_tasks::KeyedTasks;
    pub use crate::money::Money;
    pub use crate::pending::PendingMap;
    pub use crate::fs_safe::{PluginFs, SafeRead, SafeReadBytes, SafeWrite};
    pub use crate::perm::{PermBuilder, PermRegistry};
    pub use crate::ranked_index::RankedIndex;
    pub use crate::time_fmt::{
        format_duration, format_duration_compact, format_ticks_mm_ss, format_time_ago,
        format_time_diff, format_utc_date, format_utc_datetime, parse_duration,
        unix_timestamp_secs, utc_date_ymd,
    };
    pub use crate::uuid::ExaUuid;

    #[cfg(feature = "text")]
    pub use crate::text::{
        ChatPaginator, ExaIcons, ExaPrefix, ExaTheme, PrefixStyle, ThemePreset, clickable_command,
        clickable_url, format_bytes, format_compact, gradient_rgb, legacy, legacy_no_italic, msg,
        prefixed, pumpkin_gradient, progress_bar,
    };

    #[cfg(feature = "config")]
    pub use crate::config::{
        ConfigFileError, DirLoadReport, JsonConfig, LoadedConfigFile, ensure_default_file,
        load_json_dir, parse_jsonc, strip_jsonc,
    };

    #[cfg(feature = "storage")]
    pub use crate::name_cache::PlayerNameCache;

    #[cfg(feature = "storage")]
    pub use crate::log_store::{BufferedNdjsonLog, LogRotation};

    #[cfg(feature = "storage")]
    pub use crate::storage::{
        AutoSaveHandle, DirtyStore, JsonFormat, NdjsonLog, ShardedPlayerStore, StorageFormat,
    };

    #[cfg(feature = "storage")]
    pub use crate::spatial_journal::{
        JOURNAL_RECORD_SIZE, JournalActor, JournalRecord, JournalStats, PruneStats,
        REGION_COORD_SHIFT, RadiusQuery, RadiusQueryReport, SpatialJournal, region_coords,
        sanitize_world_name,
    };

    #[cfg(feature = "storage")]
    pub use crate::transfer_wal::{AtomicTransferWal, PendingTransfer};

    #[cfg(feature = "spatial")]
    pub use crate::spatial::{BlockKey, ChunkKey, ChunkSpatialIndex, CuboidRegion, ExaPos};

    #[cfg(feature = "i18n")]
    pub use crate::i18n::{I18n, PlayerLocaleStore, normalize_locale};

    #[cfg(feature = "nbt")]
    pub use crate::item_snapshot::{
        ItemSnapshot, SerializableNbtEntry, SerializableNbtTag, SerializableNbtTree,
        can_fit_slots, count_empty_player_slots, count_empty_slots, count_vanilla_items,
        extract_container_slots, give_snapshot_or_overflow, inject_container_slots,
        is_shulker_box_key, normalize_item_key, short_item_key, take_vanilla_items,
    };

    #[cfg(feature = "gui")]
    pub use crate::gui::{
        AnyGuiScreen, ClickOutcome, ClickPolicy, ConfirmScreen, ConfirmationScreen, EditableCheck,
        EditableGuard, GuiCanvas, GuiClickContext, GuiCloseContext, GuiCloseReason, GuiContext,
        GuiItemSpec, GuiManager, GuiScreen, GuiSlot, PAGED_28_SLOTS, PagedListScreen, Pagination,
        parse_rgb_hex, screen_slot_count, translate_bottom_slot,
    };

    #[cfg(any(feature = "gui", feature = "commands"))]
    pub use crate::prompts::{
        ChatPromptManager, PromptCancelContext, PromptCancelReason, PromptContext, PromptRequest,
    };

    #[cfg(feature = "commands")]
    pub use crate::commands::{
        ExaCommandKit, HelpEntry, cmd_fn, get_arg_block_pos, get_arg_bool, get_arg_f64,
        get_arg_i64, get_arg_players, get_arg_str, player_cmd, require_perm, require_player,
        send_reply,
    };

    #[cfg(all(feature = "commands", feature = "storage"))]
    pub use crate::commands::ExaPlayerSuggest;

    #[cfg(feature = "ipc")]
    pub use crate::ipc_bus::{ExaIpcRouter, IpcError, IpcErrorCode, IpcRequest, IpcResult};

    #[cfg(feature = "placeholders")]
    pub use crate::placeholders::{
        ExaIpcPlaceholderProvider, PLACEHOLDER_RESOLVE_OP, PlaceholderBatchReq,
        PlaceholderBatchResp, PlaceholderContext, PlaceholderEngine, PlaceholderProvider,
        PlaceholderSnapshot, apply_placeholders, collect_unique_placeholders,
        extract_placeholders, register_placeholder_endpoint, resolve_builtin_placeholder,
    };

    #[cfg(feature = "updater")]
    pub use crate::updater::{GitHubUpdater, UpdateCheckResult, UpdateInfo};

    #[cfg(feature = "scoreboard")]
    pub use crate::scoreboard::{ScoreboardManager, ampersand_to_section};

    #[cfg(feature = "bossbar")]
    pub use crate::bossbar::BossBarManager;

    #[cfg(feature = "forms")]
    pub use crate::forms::{
        BedrockCustomForm, BedrockModalForm, BedrockSimpleForm, CustomFormValues, FormManager,
        FormReplyContext,
    };

    #[cfg(feature = "pdc")]
    pub use crate::pdc::{ExaPdc, PersistentDataHolder};

    #[cfg(feature = "app")]
    pub use crate::app::{ExaApp, ExaAppBuilder};
}