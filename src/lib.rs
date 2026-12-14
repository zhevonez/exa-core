#![forbid(unsafe_code)]

pub mod cooldown;
pub mod error;
pub mod fs_safe;
pub mod perm;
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
pub mod storage;

#[cfg(feature = "i18n")]
pub mod i18n;

#[cfg(feature = "nbt")]
pub mod item_snapshot;

#[cfg(feature = "gui")]
pub mod gui;

#[cfg(feature = "commands")]
pub mod commands;

#[cfg(feature = "ipc")]
pub mod ipc_bus;

#[cfg(feature = "updater")]
pub mod updater;

#[cfg(feature = "app")]
pub mod app;

/// Единый идентификатор плагина для `PluginMetadata`, прав и путей.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExaMeta {
    pub name: &'static str,
    pub version: &'static str,
}

pub mod prelude {
    pub use crate::ExaMeta;
    pub use crate::cooldown::CooldownMap;
    pub use crate::error::{ExaError, Result as ExaResult};
    pub use crate::fs_safe::{PluginFs, SafeRead, SafeReadBytes, SafeWrite};
    pub use crate::perm::{PermBuilder, PermRegistry};
    pub use crate::time_fmt::{
        format_duration, format_duration_compact, format_ticks_mm_ss, format_time_ago,
        format_time_diff, parse_duration, unix_timestamp_secs,
    };
    pub use crate::uuid::ExaUuid;

    #[cfg(feature = "text")]
    pub use crate::text::{
        ExaPrefix, format_bytes, format_compact, legacy, msg, prefixed, progress_bar,
    };

    #[cfg(feature = "config")]
    pub use crate::config::JsonConfig;

    #[cfg(feature = "storage")]
    pub use crate::name_cache::PlayerNameCache;

    #[cfg(feature = "storage")]
    pub use crate::storage::{AutoSaveHandle, DirtyStore, JsonFormat, NdjsonLog, ShardedPlayerStore};

    #[cfg(feature = "i18n")]
    pub use crate::i18n::{I18n, PlayerLocaleStore, normalize_locale};

    #[cfg(feature = "nbt")]
    pub use crate::item_snapshot::{
        ItemSnapshot, SerializableNbtEntry, SerializableNbtTag, SerializableNbtTree,
        extract_container_slots, inject_container_slots, is_shulker_box_key,
    };

    #[cfg(feature = "gui")]
    pub use crate::gui::{
        AnyGuiScreen, ClickOutcome, ClickPolicy, ConfirmScreen, EditableCheck, EditableGuard,
        GuiClickContext, GuiCloseContext, GuiContext, GuiItemSpec, GuiManager, GuiScreen,
        GuiSlot, Pagination, screen_slot_count,
    };

    #[cfg(feature = "commands")]
    pub use crate::commands::{
        ExaCommandKit, HelpEntry, get_arg_block_pos, get_arg_bool, get_arg_f64, get_arg_i64,
        get_arg_players, get_arg_str, require_perm, require_player, send_reply,
    };

    #[cfg(all(feature = "commands", feature = "storage"))]
    pub use crate::commands::ExaPlayerSuggest;

    #[cfg(feature = "ipc")]
    pub use crate::ipc_bus::{ExaIpcEnvelope, ExaIpcRouter};

    #[cfg(feature = "updater")]
    pub use crate::updater::{GitHubUpdater, UpdateCheckResult, UpdateInfo};

    #[cfg(feature = "app")]
    pub use crate::app::{ExaApp, ExaAppBuilder};
}