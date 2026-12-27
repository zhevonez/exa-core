use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::common::{ClickType, NbtEntry, NbtTag, NbtTree};
use pumpkin_plugin_api::events::{
    EventHandler, EventPriority, EventRef, InventoryClickEvent, InventoryCloseEvent,
    InventoryDragEvent, PlayerLeaveEvent,
};
use pumpkin_plugin_api::gui::Gui;
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{
    Context, Inventory, ItemStack, ItemStackExt, LocalBoxFuture, Screen, Server, TextComponent,
    scheduler,
};

pub mod canvas;
pub mod paged;
pub use canvas::GuiCanvas;
pub use paged::{PAGED_28_SLOTS, PagedListScreen};

use crate::prompts::ChatPromptManager;
use crate::uuid::ExaUuid;

#[cfg(feature = "text")]
use crate::text::legacy;

const REOPEN_CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Возвращает количество слотов контейнера для стандартных `Screen`.
#[must_use]
pub const fn screen_slot_count(screen: Screen) -> u32 {
    match screen {
        Screen::Generic9x1 | Screen::Generic3x3 | Screen::Crafter3x3 => 9,
        Screen::Generic9x2 => 18,
        Screen::Generic9x3 | Screen::ShulkerBox => 27,
        Screen::Generic9x4 => 36,
        Screen::Generic9x5 => 45,
        Screen::Generic9x6 => 54,
        Screen::Hopper | Screen::BrewingStand => 5,
        Screen::Anvil | Screen::Grindstone | Screen::CartographyTable | Screen::Merchant => 3,
        Screen::Furnace | Screen::BlastFurnace | Screen::Smoker | Screen::Enchantment => 2,
        Screen::Beacon | Screen::Jukebox | Screen::Lectern => 1,
        Screen::Crafting => 10,
        Screen::Loom | Screen::Smithing => 4,
        Screen::Stonecutter => 2,
    }
}

/// Политика обработки кликов в GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClickPolicy {
    #[default]
    ReadOnly,
    Managed,
    Editable,
}

/// Декларативное описание предмета в слоте GUI.
///
/// Базовые поля (`item_key`, `count`, `name`, `lore`, `glint`, `italic`) применяются
/// через нативные методы `ItemStackExt`. Расширенные 1.20.5+/1.21+ Data Components
/// (`custom_model_data`, `item_model`, головы `skull_texture`/`skull_owner`,
/// `dyed_color`, `hide_tooltip`, `hide_additional_tooltip`, `unbreakable`, `enchantments`)
/// собираются через `ItemStack::from_nbt(&NbtTree)` с безопасным fallback на `ItemStack::of`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GuiItemSpec {
    pub item_key: String,
    pub count: u8,
    pub name: Option<String>,
    pub lore: Vec<String>,
    pub glint: bool,
    pub italic: Option<bool>,
    pub custom_model_data: Option<i32>,
    pub item_model: Option<String>,
    pub skull_texture: Option<String>,
    pub skull_owner: Option<String>,
    pub dyed_color: Option<u32>,
    pub hide_tooltip: bool,
    pub hide_additional_tooltip: bool,
    pub unbreakable: bool,
    pub enchantments: Vec<(String, i32)>,
}

impl GuiItemSpec {
    #[must_use]
    pub fn new(item_key: impl Into<String>, count: u8) -> Self {
        Self {
            item_key: item_key.into(),
            count,
            name: None,
            lore: Vec::new(),
            glint: false,
            italic: Some(false),
            custom_model_data: None,
            item_model: None,
            skull_texture: None,
            skull_owner: None,
            dyed_color: None,
            hide_tooltip: false,
            hide_additional_tooltip: false,
            unbreakable: false,
            enchantments: Vec::new(),
        }
    }

    /// Создаёт голову игрока (`minecraft:player_head`) с кастомной Base64-текстурой скина.
    #[must_use]
    pub fn player_head_texture(base64_texture: impl Into<String>) -> Self {
        Self::new("minecraft:player_head", 1).skull_texture(base64_texture)
    }

    /// Создаёт голову игрока (`minecraft:player_head`) по нику владельца.
    #[must_use]
    pub fn player_head_owner(owner_name: impl Into<String>) -> Self {
        Self::new("minecraft:player_head", 1).skull_owner(owner_name)
    }

    #[must_use]
    pub const fn count(mut self, count: u8) -> Self {
        self.count = count;
        self
    }

    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    #[must_use]
    pub fn lore<I, S>(mut self, lines: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.lore = lines.into_iter().map(Into::into).collect();
        self
    }

    /// Добавляет одну строку в конец `lore` (удобно при пошаговой сборке кнопки).
    #[must_use]
    pub fn add_lore(mut self, line: impl Into<String>) -> Self {
        self.lore.push(line.into());
        self
    }

    #[must_use]
    pub const fn glint(mut self, enabled: bool) -> Self {
        self.glint = enabled;
        self
    }

    /// Явно задаёт наклон текста (`false` стоит по умолчанию, чтобы убрать наклон Minecraft).
    #[must_use]
    pub const fn italic(mut self, enabled: bool) -> Self {
        self.italic = Some(enabled);
        self
    }

    /// Задаёт числовой `minecraft:custom_model_data` для ресурспаков.
    #[must_use]
    pub const fn custom_model_data(mut self, cmd: i32) -> Self {
        self.custom_model_data = Some(cmd);
        self
    }

    /// Задаёт 1.21.4+ `minecraft:item_model` (например, `"myserver:menu/shop_icon"`).
    #[must_use]
    pub fn item_model(mut self, model: impl Into<String>) -> Self {
        self.item_model = Some(model.into());
        self
    }

    /// Задаёт Base64-текстуру головы (`minecraft:profile` -> `properties[textures]`).
    #[must_use]
    pub fn skull_texture(mut self, base64: impl Into<String>) -> Self {
        self.skull_texture = Some(base64.into());
        self
    }

    /// Задаёт ник владельца головы (`minecraft:profile` -> `name`).
    #[must_use]
    pub fn skull_owner(mut self, owner: impl Into<String>) -> Self {
        self.skull_owner = Some(owner.into());
        self
    }

    /// Задаёт RGB-цвет окрашиваемых предметов (`minecraft:dyed_color`, `0xRRGGBB`).
    #[must_use]
    pub const fn dyed_color(mut self, rgb: u32) -> Self {
        self.dyed_color = Some(rgb & 0x00FF_FFFF);
        self
    }

    /// Задаёт RGB-цвет окрашиваемых предметов из HEX-строки (`"#FF5500"` или `"FF5500"`).
    #[must_use]
    pub fn dyed_color_hex(mut self, hex: &str) -> Self {
        if let Some(rgb) = parse_rgb_hex(hex) {
            self.dyed_color = Some(rgb);
        }
        self
    }

    /// Полностью скрывает всплывающую подсказку предмета (`minecraft:hide_tooltip` / `tooltip_display`).
    #[must_use]
    pub const fn hide_tooltip(mut self, enabled: bool) -> Self {
        self.hide_tooltip = enabled;
        self
    }

    /// Скрывает дополнительные строки подсказки (атрибуты меча/брони, эффекты зелий и т.д.).
    #[must_use]
    pub const fn hide_additional_tooltip(mut self, enabled: bool) -> Self {
        self.hide_additional_tooltip = enabled;
        self
    }

    /// Удобный псевдоним для [`Self::hide_additional_tooltip`].
    #[must_use]
    pub const fn hide_attributes(self, enabled: bool) -> Self {
        self.hide_additional_tooltip(enabled)
    }

    /// Помечает предмет неразрушимым (`minecraft:unbreakable`).
    #[must_use]
    pub const fn unbreakable(mut self, enabled: bool) -> Self {
        self.unbreakable = enabled;
        self
    }

    /// Добавляет зачарование (например, `("minecraft:sharpness", 5)` или `("unbreaking", 3)`).
    #[must_use]
    pub fn enchantment(mut self, id: impl Into<String>, level: i32) -> Self {
        self.enchantments.push((id.into(), level));
        self
    }

    /// Возвращает `true`, если заданы расширенные Data Components, требующие сборки через `NbtTree`.
    #[must_use]
    pub fn has_rich_components(&self) -> bool {
        self.custom_model_data.is_some()
            || self.item_model.is_some()
            || self.skull_texture.is_some()
            || self.skull_owner.is_some()
            || self.dyed_color.is_some()
            || self.hide_tooltip
            || self.hide_additional_tooltip
            || self.unbreakable
            || !self.enchantments.is_empty()
    }

    /// Собирает `NbtTree` формата 1.20.5+/1.21+ (`id`, `count`, `components`) для `ItemStack::from_nbt`.
    #[must_use]
    pub fn build_components_nbt(&self) -> NbtTree {
        // Резервируем слот 0 под корневой Compound.
        let mut tags: Vec<NbtTag> = vec![NbtTag::Compound(Vec::new())];

        let push_tag = |tags: &mut Vec<NbtTag>, tag: NbtTag| -> u32 {
            let idx = tags.len() as u32;
            tags.push(tag);
            idx
        };

        let norm_id = normalize_resource_id(&self.item_key);
        let id_idx = push_tag(&mut tags, NbtTag::StringTag(norm_id));
        let count_idx = push_tag(&mut tags, NbtTag::Int(i32::from(self.count.max(1))));

        let mut root_entries = vec![
            NbtEntry {
                key: "id".to_owned(),
                value: id_idx,
            },
            NbtEntry {
                key: "count".to_owned(),
                value: count_idx,
            },
        ];

        let mut comp_entries: Vec<NbtEntry> = Vec::new();

        if let Some(cmd) = self.custom_model_data {
            let v = push_tag(&mut tags, NbtTag::Int(cmd));
            comp_entries.push(NbtEntry {
                key: "minecraft:custom_model_data".to_owned(),
                value: v,
            });
        }

        if let Some(ref model) = self.item_model {
            let v = push_tag(&mut tags, NbtTag::StringTag(normalize_resource_id(model)));
            comp_entries.push(NbtEntry {
                key: "minecraft:item_model".to_owned(),
                value: v,
            });
        }

        if self.skull_owner.is_some() || self.skull_texture.is_some() {
            let mut profile_entries: Vec<NbtEntry> = Vec::new();
            if let Some(ref owner) = self.skull_owner {
                let v = push_tag(&mut tags, NbtTag::StringTag(owner.clone()));
                profile_entries.push(NbtEntry {
                    key: "name".to_owned(),
                    value: v,
                });
            }
            if let Some(ref b64) = self.skull_texture {
                let prop_name = push_tag(&mut tags, NbtTag::StringTag("textures".to_owned()));
                let prop_val = push_tag(&mut tags, NbtTag::StringTag(b64.clone()));
                let prop_compound = push_tag(
                    &mut tags,
                    NbtTag::Compound(vec![
                        NbtEntry {
                            key: "name".to_owned(),
                            value: prop_name,
                        },
                        NbtEntry {
                            key: "value".to_owned(),
                            value: prop_val,
                        },
                    ]),
                );
                let props_list = push_tag(&mut tags, NbtTag::ListTag(vec![prop_compound]));
                profile_entries.push(NbtEntry {
                    key: "properties".to_owned(),
                    value: props_list,
                });
            }
            let profile_idx = push_tag(&mut tags, NbtTag::Compound(profile_entries));
            comp_entries.push(NbtEntry {
                key: "minecraft:profile".to_owned(),
                value: profile_idx,
            });
        }

        if let Some(rgb) = self.dyed_color {
            let v = push_tag(&mut tags, NbtTag::Int((rgb & 0x00FF_FFFF) as i32));
            comp_entries.push(NbtEntry {
                key: "minecraft:dyed_color".to_owned(),
                value: v,
            });
        }

        if self.hide_tooltip {
            let empty = push_tag(&mut tags, NbtTag::Compound(Vec::new()));
            comp_entries.push(NbtEntry {
                key: "minecraft:hide_tooltip".to_owned(),
                value: empty,
            });
            let hide_flag = push_tag(&mut tags, NbtTag::Byte(1));
            let display = push_tag(
                &mut tags,
                NbtTag::Compound(vec![NbtEntry {
                    key: "hide_tooltip".to_owned(),
                    value: hide_flag,
                }]),
            );
            comp_entries.push(NbtEntry {
                key: "minecraft:tooltip_display".to_owned(),
                value: display,
            });
        }

        if self.hide_additional_tooltip {
            let empty = push_tag(&mut tags, NbtTag::Compound(Vec::new()));
            comp_entries.push(NbtEntry {
                key: "minecraft:hide_additional_tooltip".to_owned(),
                value: empty,
            });
        }

        if self.unbreakable {
            let empty = push_tag(&mut tags, NbtTag::Compound(Vec::new()));
            comp_entries.push(NbtEntry {
                key: "minecraft:unbreakable".to_owned(),
                value: empty,
            });
        }

        if !self.enchantments.is_empty() {
            let mut ench_entries = Vec::with_capacity(self.enchantments.len());
            for (ench_id, level) in &self.enchantments {
                let lvl_idx = push_tag(&mut tags, NbtTag::Int(*level));
                ench_entries.push(NbtEntry {
                    key: normalize_resource_id(ench_id),
                    value: lvl_idx,
                });
            }
            let ench_idx = push_tag(&mut tags, NbtTag::Compound(ench_entries));
            comp_entries.push(NbtEntry {
                key: "minecraft:enchantments".to_owned(),
                value: ench_idx,
            });
        }

        if !comp_entries.is_empty() {
            let comp_idx = push_tag(&mut tags, NbtTag::Compound(comp_entries));
            root_entries.push(NbtEntry {
                key: "components".to_owned(),
                value: comp_idx,
            });
        }

        tags[0] = NbtTag::Compound(root_entries);
        NbtTree { root: 0, tags }
    }

    pub async fn build_stack(&self) -> ItemStack {
        let item = if self.has_rich_components() {
            let tree = self.build_components_nbt();
            ItemStack::from_nbt(&tree).unwrap_or_else(|| ItemStack::of(&self.item_key, self.count))
        } else {
            ItemStack::of(&self.item_key, self.count)
        };
        if let Some(ref name) = self.name {
            let mut comp = make_component(name);
            if let Some(it) = self.italic {
                comp = comp.italic(it);
            }
            item.set_custom_name(Some(comp)).await;
        }
        if !self.lore.is_empty() {
            let lore_components: Vec<TextComponent> = self
                .lore
                .iter()
                .map(|line| {
                    let mut comp = make_component(line);
                    if let Some(it) = self.italic {
                        comp = comp.italic(it);
                    }
                    comp
                })
                .collect();
            item.set_lore(lore_components).await;
        }
        if self.glint {
            item.set_enchantment_glint_override(Some(true)).await;
        }
        item
    }
}

fn normalize_resource_id(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.contains(':') {
        trimmed
    } else {
        format!("minecraft:{trimmed}")
    }
}

/// Парсит HEX-цвет `"#RRGGBB"` или `"RRGGBB"` в `0x00RRGGBB`.
#[must_use]
pub fn parse_rgb_hex(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let clean = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if clean.len() != 6 {
        return None;
    }
    u32::from_str_radix(clean, 16).ok()
}

/// Содержимое одного слота GUI.
pub enum GuiSlot {
    Empty,
    Spec(GuiItemSpec),
    Raw(ItemStack),
}

/// Контекст рендера/тика экрана.
pub struct GuiContext<'a> {
    pub player_uuid: ExaUuid,
    pub player_name: String,
    pub server: &'a Server,
    pub session_id: u64,
    pub inventory: Option<&'a Arc<Inventory>>,
}

/// Контекст клика по слоту GUI.
pub struct GuiClickContext<'a> {
    pub player: &'a Player,
    pub player_uuid: ExaUuid,
    pub player_name: String,
    pub server: &'a Server,
    pub session_id: u64,
    pub inventory: &'a Arc<Inventory>,
    pub container_size: u32,
    pub click_type: ClickType,
    pub slot: i16,
    pub raw_slot: i16,
    pub hotbar_button: i32,
    pub clicked_item: Option<&'a ItemStack>,
    pub cursor: Option<&'a ItemStack>,
}

impl GuiClickContext<'_> {
    #[must_use]
    pub const fn is_top_inventory(&self) -> bool {
        self.raw_slot >= 0 && (self.raw_slot as u32) < self.container_size
    }

    #[must_use]
    pub const fn is_player_inventory(&self) -> bool {
        self.raw_slot >= 0 && (self.raw_slot as u32) >= self.container_size
    }

    #[must_use]
    pub const fn is_outside(&self) -> bool {
        self.raw_slot < 0
    }

    #[must_use]
    pub const fn is_shift(&self) -> bool {
        matches!(self.click_type, ClickType::ShiftLeft | ClickType::ShiftRight)
    }

    #[must_use]
    pub const fn is_double_click(&self) -> bool {
        matches!(self.click_type, ClickType::DoubleClick)
    }

    #[must_use]
    pub const fn is_number_key(&self) -> bool {
        matches!(self.click_type, ClickType::NumberKey)
    }

    /// Переводит `raw_slot` клика по нижней части экрана в индекс `0..36` для `PlayerInventory::as_inventory()`.
    ///
    /// Стандартный порядок контейнера: основная сетка `[container_size .. +27)` -> `9..36`,
    /// хотбар `[container_size + 27 .. +36)` -> `0..9`.
    #[must_use]
    pub const fn player_inventory_slot(&self) -> Option<u32> {
        translate_bottom_slot(self.container_size, self.raw_slot)
    }
}

/// Транслирует `raw_slot` клика в нижней части GUI в индекс `0..36` `PlayerInventory`.
#[must_use]
pub const fn translate_bottom_slot(container_size: u32, raw_slot: i16) -> Option<u32> {
    if raw_slot < 0 {
        return None;
    }
    let raw = raw_slot as u32;
    if raw < container_size {
        return None;
    }
    let rel = raw - container_size;
    if rel < 27 {
        Some(rel + 9)
    } else if rel < 36 {
        Some(rel - 27)
    } else {
        None
    }
}

/// Результат проверки клика через [`EditableGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditableCheck {
    AllowEditableSlot(u32),
    AllowPlayerInv,
    ProtectedTopSlot(u32),
    BlockedCrossMove,
    Outside,
}

/// Быстрая bitmask-защита служебных слотов в `ClickPolicy::Editable` экранах (до 64 слотов).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditableGuard {
    editable_mask: u64,
    pub block_shift_from_player_inv: bool,
    pub block_double_click: bool,
}

impl EditableGuard {
    #[must_use]
    pub const fn none() -> Self {
        Self {
            editable_mask: 0,
            block_shift_from_player_inv: true,
            block_double_click: true,
        }
    }

    #[must_use]
    pub const fn all() -> Self {
        Self {
            editable_mask: u64::MAX,
            block_shift_from_player_inv: false,
            block_double_click: false,
        }
    }

    #[must_use]
    pub fn range(slots: core::ops::Range<u32>) -> Self {
        Self::none().allow_range(slots)
    }

    #[must_use]
    pub const fn allow(mut self, slot: u32) -> Self {
        if slot < 64 {
            self.editable_mask |= 1u64 << slot;
        }
        self
    }

    #[must_use]
    pub fn allow_range(mut self, slots: core::ops::Range<u32>) -> Self {
        for s in slots {
            if s < 64 {
                self.editable_mask |= 1u64 << s;
            }
        }
        self
    }

    #[must_use]
    pub const fn protect(mut self, slot: u32) -> Self {
        if slot < 64 {
            self.editable_mask &= !(1u64 << slot);
        }
        self
    }

    #[must_use]
    pub fn protect_range(mut self, slots: core::ops::Range<u32>) -> Self {
        for s in slots {
            if s < 64 {
                self.editable_mask &= !(1u64 << s);
            }
        }
        self
    }

    #[must_use]
    pub const fn allow_shift_from_player_inv(mut self, allow: bool) -> Self {
        self.block_shift_from_player_inv = !allow;
        self
    }

    #[must_use]
    pub const fn allow_double_click(mut self, allow: bool) -> Self {
        self.block_double_click = !allow;
        self
    }

    #[must_use]
    pub const fn is_top_slot_editable(&self, slot: u32) -> bool {
        slot < 64 && (self.editable_mask & (1u64 << slot)) != 0
    }

    #[must_use]
    pub const fn check(&self, ctx: &GuiClickContext<'_>) -> EditableCheck {
        if ctx.is_outside() {
            return EditableCheck::Outside;
        }
        if self.block_double_click && ctx.is_double_click() {
            return EditableCheck::BlockedCrossMove;
        }
        if ctx.is_top_inventory() {
            let slot = ctx.raw_slot as u32;
            if self.is_top_slot_editable(slot) {
                return EditableCheck::AllowEditableSlot(slot);
            }
            return EditableCheck::ProtectedTopSlot(slot);
        }
        if self.block_shift_from_player_inv && ctx.is_shift() {
            return EditableCheck::BlockedCrossMove;
        }
        EditableCheck::AllowPlayerInv
    }
}

/// Причина закрытия GUI-сессии.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiCloseReason {
    /// Игрок сам закрыл окно (`Esc` / кнопка закрытия).
    PlayerClosed,
    /// Окно закрыто программно (`ClickOutcome::Close` / `GuiManager::close_player`).
    Programmatic,
    /// Игрок вышел с сервера (`PlayerLeaveEvent`).
    PlayerDisconnected,
}

/// Контекст закрытия GUI.
pub struct GuiCloseContext<'a> {
    pub player_uuid: ExaUuid,
    pub player_name: String,
    pub server: &'a Server,
    pub session_id: u64,
    pub inventory: Arc<Inventory>,
    pub reason: GuiCloseReason,
}

/// Обёртка с type-erasure для любого экрана `GuiScreen`.
#[derive(Clone)]
pub struct AnyGuiScreen(Arc<dyn ErasedGuiScreen>);

impl AnyGuiScreen {
    #[must_use]
    pub fn new<S: GuiScreen>(screen: S) -> Self {
        Self(Arc::new(screen))
    }
}

impl<S: GuiScreen> From<S> for AnyGuiScreen {
    fn from(screen: S) -> Self {
        Self::new(screen)
    }
}

/// Действие после клика в GUI.
pub enum ClickOutcome {
    Cancel,
    Allow,
    CancelAndRefresh,
    /// Разрешает клик на хосте и планирует `refresh()` на следующий тик (`delay = 1`),
    /// чтобы хост успел применить мутацию инвентаря до перерисовки.
    AllowAndRefresh,
    CancelAndPatch(Vec<(u32, GuiSlot)>),
    Reopen(AnyGuiScreen),
    Close,
}

impl ClickOutcome {
    #[must_use]
    pub fn reopen<S: GuiScreen>(screen: S) -> Self {
        Self::Reopen(AnyGuiScreen::new(screen))
    }
}

/// Универсальный трейт экрана GUI.
#[allow(async_fn_in_trait, reason = "guest futures are intentionally not Send")]
pub trait GuiScreen: Send + Sync + 'static {
    fn screen_type(&self) -> Screen;
    fn title(&self, ctx: &GuiContext<'_>) -> TextComponent;

    fn policy(&self) -> ClickPolicy {
        ClickPolicy::ReadOnly
    }

    fn allow_drag(&self) -> bool {
        self.policy() == ClickPolicy::Editable
    }

    fn tick_interval(&self) -> Option<u64> {
        None
    }

    /// Встроенный троттлинг кликов для защиты от автокликеров/спама.
    fn click_cooldown(&self) -> Option<Duration> {
        None
    }

    async fn render(&self, ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)>;
    async fn on_click(&self, ctx: &GuiClickContext<'_>) -> ClickOutcome;

    async fn on_tick(&self, _ctx: &GuiContext<'_>) -> Option<Vec<(u32, GuiSlot)>> {
        None
    }

    async fn on_close(&self, _ctx: &GuiCloseContext<'_>) {}
}

trait ErasedGuiScreen: Send + Sync {
    fn screen_type(&self) -> Screen;
    fn title(&self, ctx: &GuiContext<'_>) -> TextComponent;
    fn policy(&self) -> ClickPolicy;
    fn allow_drag(&self) -> bool;
    fn tick_interval(&self) -> Option<u64>;
    fn click_cooldown(&self) -> Option<Duration>;
    fn render_erased<'a>(&'a self, ctx: &'a GuiContext<'a>) -> LocalBoxFuture<'a, Vec<(u32, GuiSlot)>>;
    fn on_click_erased<'a>(
        &'a self,
        ctx: &'a GuiClickContext<'a>,
    ) -> LocalBoxFuture<'a, ClickOutcome>;
    fn on_tick_erased<'a>(
        &'a self,
        ctx: &'a GuiContext<'a>,
    ) -> LocalBoxFuture<'a, Option<Vec<(u32, GuiSlot)>>>;
    fn on_close_erased<'a>(&'a self, ctx: &'a GuiCloseContext<'a>) -> LocalBoxFuture<'a, ()>;
}

impl<S: GuiScreen> ErasedGuiScreen for S {
    fn screen_type(&self) -> Screen {
        GuiScreen::screen_type(self)
    }

    fn title(&self, ctx: &GuiContext<'_>) -> TextComponent {
        GuiScreen::title(self, ctx)
    }

    fn policy(&self) -> ClickPolicy {
        GuiScreen::policy(self)
    }

    fn allow_drag(&self) -> bool {
        GuiScreen::allow_drag(self)
    }

    fn tick_interval(&self) -> Option<u64> {
        GuiScreen::tick_interval(self)
    }

    fn click_cooldown(&self) -> Option<Duration> {
        GuiScreen::click_cooldown(self)
    }

    fn render_erased<'a>(&'a self, ctx: &'a GuiContext<'a>) -> LocalBoxFuture<'a, Vec<(u32, GuiSlot)>> {
        Box::pin(GuiScreen::render(self, ctx))
    }

    fn on_click_erased<'a>(
        &'a self,
        ctx: &'a GuiClickContext<'a>,
    ) -> LocalBoxFuture<'a, ClickOutcome> {
        Box::pin(GuiScreen::on_click(self, ctx))
    }

    fn on_tick_erased<'a>(
        &'a self,
        ctx: &'a GuiContext<'a>,
    ) -> LocalBoxFuture<'a, Option<Vec<(u32, GuiSlot)>>> {
        Box::pin(GuiScreen::on_tick(self, ctx))
    }

    fn on_close_erased<'a>(&'a self, ctx: &'a GuiCloseContext<'a>) -> LocalBoxFuture<'a, ()> {
        Box::pin(GuiScreen::on_close(self, ctx))
    }
}

#[derive(Default)]
struct SlotCache {
    specs: HashMap<u32, GuiItemSpec>,
    raw_slots: HashSet<u32>,
}

struct ResetAtomicBoolOnDrop<'a>(&'a AtomicBool);

impl Drop for ResetAtomicBoolOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ActiveSession {
    session_id: u64,
    player_name: String,
    screen: Arc<dyn ErasedGuiScreen>,
    inventory: Arc<Inventory>,
    slot_cache: Arc<Mutex<SlotCache>>,
    last_click_at: Arc<Mutex<Option<Instant>>>,
    busy: Arc<AtomicBool>,
    is_transitioning: bool,
    ignore_closes: u32,
    reopen_ignore_deadline: Option<Instant>,
    next_tick_at: Option<Instant>,
}

struct TickerState {
    task_id: Option<u32>,
    period_ticks: u64,
}

/// Центральный менеджер GUI-сессий и связанных с ним чат-промптов плагина.
pub struct GuiManager {
    active_count: AtomicUsize,
    next_session_id: AtomicU64,
    sessions: RwLock<HashMap<ExaUuid, ActiveSession>>,
    pending_opens: Mutex<HashMap<ExaUuid, u64>>,
    ticker: Mutex<TickerState>,
    tick_in_flight: AtomicBool,
    prompts: Arc<ChatPromptManager>,
}

impl GuiManager {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            active_count: AtomicUsize::new(0),
            next_session_id: AtomicU64::new(1),
            sessions: RwLock::new(HashMap::new()),
            pending_opens: Mutex::new(HashMap::new()),
            ticker: Mutex::new(TickerState {
                task_id: None,
                period_ticks: 0,
            }),
            tick_in_flight: AtomicBool::new(false),
            prompts: ChatPromptManager::new(),
        })
    }

    /// Менеджер ожидания ввода текста в чат (автоматически регистрируется в `register_events`).
    #[must_use]
    pub fn prompts(&self) -> &Arc<ChatPromptManager> {
        &self.prompts
    }

    #[must_use]
    pub fn active_sessions(&self) -> usize {
        self.active_count.load(Ordering::Relaxed)
    }

    /// Возвращает `true`, если у игрока сейчас открыто окно этого `GuiManager`.
    #[must_use]
    pub fn has_session(&self, player_uuid: ExaUuid) -> bool {
        if self.active_sessions() == 0 {
            return false;
        }
        let map = self.sessions.read().unwrap_or_else(PoisonError::into_inner);
        map.contains_key(&player_uuid)
    }

    /// Возвращает живой `Inventory` текущей открытой сессии игрока.
    #[must_use]
    pub fn session_inventory(&self, player_uuid: ExaUuid) -> Option<Arc<Inventory>> {
        let map = self.sessions.read().unwrap_or_else(PoisonError::into_inner);
        map.get(&player_uuid).map(|s| Arc::clone(&s.inventory))
    }

    /// Программно закрывает открытое окно указанного игрока (например, партнёра по трейду),
    /// вызывает `on_close` и очищает сессию. Возвращает `true`, если сессия была открыта.
    pub async fn close_player(&self, server: &Server, player_uuid: ExaUuid) -> bool {
        {
            let mut pending = self
                .pending_opens
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.remove(&player_uuid);
        }
        if !self.has_session(player_uuid) {
            return false;
        }
        if let Some(player) = server.get_player_by_uuid(player_uuid.to_wit()) {
            player.close_inventory().await;
        }
        self.handle_session_close(server, player_uuid, GuiCloseReason::Programmatic)
            .await;
        true
    }

    pub fn register_events(self: &Arc<Self>, context: &Context) {
        context.register_event_handler::<InventoryClickEvent, _>(
            ClickHandler(Arc::clone(self)),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<InventoryDragEvent, _>(
            DragHandler(Arc::clone(self)),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<InventoryCloseEvent, _>(
            CloseHandler(Arc::clone(self)),
            EventPriority::Normal,
            false,
        );
        context.register_event_handler::<PlayerLeaveEvent, _>(
            LeaveHandler(Arc::clone(self)),
            EventPriority::Normal,
            false,
        );
        self.prompts.register_events(context);
    }

    pub async fn open<S: GuiScreen>(self: &Arc<Self>, server: &Server, player: &Player, screen: S) {
        let erased: Arc<dyn ErasedGuiScreen> = Arc::new(screen);
        self.open_erased(server, player, erased).await;
    }

    pub async fn open_any(
        self: &Arc<Self>,
        server: &Server,
        player: &Player,
        screen: AnyGuiScreen,
    ) {
        self.open_erased(server, player, screen.0).await;
    }

    async fn open_erased(
        self: &Arc<Self>,
        server: &Server,
        player: &Player,
        screen: Arc<dyn ErasedGuiScreen>,
    ) {
        let player_uuid = ExaUuid::from_wit(player.get_id());
        if server.get_player_by_uuid(player_uuid.to_wit()).is_none() {
            return;
        }
        let player_name = player.get_name();
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);

        {
            let mut map = self.sessions.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(prev) = map.get_mut(&player_uuid) {
                prev.is_transitioning = true;
            }
        }
        {
            let mut pending = self
                .pending_opens
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.insert(player_uuid, session_id);
        }

        let title_ctx = GuiContext {
            player_uuid,
            player_name: player_name.clone(),
            server,
            session_id,
            inventory: None,
        };

        let title = screen.title(&title_ctx);
        let gui = Gui::new(screen.screen_type(), title);

        let policy = screen.policy();
        let allow_edit = policy == ClickPolicy::Editable;
        gui.set_allow_grab_items(allow_edit).await;
        gui.set_allow_put_items(allow_edit).await;

        let inventory = Arc::new(gui.get_inventory().await);
        let render_ctx = GuiContext {
            player_uuid,
            player_name: player_name.clone(),
            server,
            session_id,
            inventory: Some(&inventory),
        };
        let rendered = screen.render_erased(&render_ctx).await;

        let slot_cache = Arc::new(Mutex::new(SlotCache::default()));
        apply_initial_slots_batched(&inventory, rendered, &slot_cache).await;

        let still_valid = {
            let mut pending = self
                .pending_opens
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if pending.get(&player_uuid) == Some(&session_id) {
                pending.remove(&player_uuid);
                true
            } else {
                false
            }
        };

        if !still_valid || server.get_player_by_uuid(player_uuid.to_wit()).is_none() {
            return;
        }

        let tick_interval = screen.tick_interval();
        let next_tick_at = tick_interval.map(|t| Instant::now() + ticks_to_duration(t));

        {
            let mut map = self.sessions.write().unwrap_or_else(PoisonError::into_inner);
            let ignore_closes = if let Some(prev) = map.remove(&player_uuid) {
                prev.ignore_closes.saturating_add(1)
            } else {
                self.active_count.fetch_add(1, Ordering::Relaxed);
                0
            };
            let reopen_ignore_deadline = if ignore_closes > 0 {
                Some(Instant::now() + REOPEN_CLOSE_GRACE)
            } else {
                None
            };

            map.insert(
                player_uuid,
                ActiveSession {
                    session_id,
                    player_name,
                    screen,
                    inventory,
                    slot_cache,
                    last_click_at: Arc::new(Mutex::new(None)),
                    busy: Arc::new(AtomicBool::new(false)),
                    is_transitioning: false,
                    ignore_closes,
                    reopen_ignore_deadline,
                    next_tick_at,
                },
            );
        }

        if let Some(period) = tick_interval {
            self.ensure_ticker_running(period);
        }

        player.open_gui(gui).await;
    }

    pub async fn refresh(&self, server: &Server, player_uuid: ExaUuid) -> bool {
        self.refresh_inner(server, player_uuid, None).await
    }

    /// Обновляет GUI только если текущая сессия игрока всё ещё имеет `expected_session_id`
    /// и не находится в состоянии перехода (используется отложенным `AllowAndRefresh`).
    pub async fn refresh_if_session(
        &self,
        server: &Server,
        player_uuid: ExaUuid,
        expected_session_id: u64,
    ) -> bool {
        self.refresh_inner(server, player_uuid, Some(expected_session_id))
            .await
    }

    async fn refresh_inner(
        &self,
        server: &Server,
        player_uuid: ExaUuid,
        expected_session_id: Option<u64>,
    ) -> bool {
        let snapshot = {
            let map = self.sessions.read().unwrap_or_else(PoisonError::into_inner);
            map.get(&player_uuid).and_then(|s| {
                if let Some(expected) = expected_session_id
                    && (s.session_id != expected || s.is_transitioning)
                {
                    return None;
                }
                Some((
                    s.session_id,
                    s.player_name.clone(),
                    Arc::clone(&s.screen),
                    Arc::clone(&s.inventory),
                    Arc::clone(&s.slot_cache),
                ))
            })
        };

        let Some((session_id, player_name, screen, inventory, slot_cache)) = snapshot else {
            return false;
        };

        let ctx = GuiContext {
            player_uuid,
            player_name,
            server,
            session_id,
            inventory: Some(&inventory),
        };

        let rendered = screen.render_erased(&ctx).await;
        apply_slots_to_inventory(&inventory, rendered, &slot_cache, true).await;
        true
    }

    pub async fn refresh_player(&self, server: &Server, player: &Player) -> bool {
        self.refresh(server, ExaUuid::from_wit(player.get_id())).await
    }

    pub async fn patch(&self, player_uuid: ExaUuid, patches: Vec<(u32, GuiSlot)>) -> bool {
        let snapshot = {
            let map = self.sessions.read().unwrap_or_else(PoisonError::into_inner);
            map.get(&player_uuid)
                .map(|s| (Arc::clone(&s.inventory), Arc::clone(&s.slot_cache)))
        };

        let Some((inventory, slot_cache)) = snapshot else {
            return false;
        };

        apply_slots_to_inventory(&inventory, patches, &slot_cache, false).await;
        true
    }

    pub fn shutdown(&self) {
        let task_id = {
            let mut guard = self.ticker.lock().unwrap_or_else(PoisonError::into_inner);
            guard.period_ticks = 0;
            guard.task_id.take()
        };
        if let Some(id) = task_id {
            scheduler::cancel_task(id);
        }
        self.prompts.shutdown();
        self.pending_opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let mut map = self.sessions.write().unwrap_or_else(PoisonError::into_inner);
        map.clear();
        self.active_count.store(0, Ordering::Relaxed);
    }

    fn ensure_ticker_running(self: &Arc<Self>, requested_period: u64) {
        let desired = requested_period.max(1);
        let mut guard = self.ticker.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(old_id) = guard.task_id {
            if desired >= guard.period_ticks {
                return;
            }
            scheduler::cancel_task(old_id);
        }

        let weak: Weak<Self> = Arc::downgrade(self);
        let id = scheduler::schedule_repeating_task(desired, desired, move |server| {
            let weak = weak.clone();
            async move {
                let Some(mgr) = weak.upgrade() else {
                    return;
                };
                if mgr.active_sessions() == 0 {
                    mgr.stop_ticker_if_empty();
                    return;
                }
                mgr.run_tick_pass(&server).await;
            }
        });
        guard.task_id = Some(id);
        guard.period_ticks = desired;
    }

    fn stop_ticker_if_empty(&self) {
        if self.active_sessions() != 0 {
            return;
        }
        let task_id = {
            let mut guard = self.ticker.lock().unwrap_or_else(PoisonError::into_inner);
            guard.period_ticks = 0;
            guard.task_id.take()
        };
        if let Some(id) = task_id {
            scheduler::cancel_task(id);
        }
    }

    async fn run_tick_pass(&self, server: &Server) {
        if self.tick_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let _tick_guard = ResetAtomicBoolOnDrop(&self.tick_in_flight);

        let now = Instant::now();
        let entries: Vec<_> = {
            let mut map = self.sessions.write().unwrap_or_else(PoisonError::into_inner);
            let mut due = Vec::new();
            for (&uuid, s) in map.iter_mut() {
                if s.is_transitioning {
                    continue;
                }
                let Some(period) = s.screen.tick_interval() else {
                    continue;
                };
                let is_due = s.next_tick_at.is_some_and(|next| now >= next);
                if is_due {
                    if s.busy
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        continue;
                    }
                    s.next_tick_at = Some(now + ticks_to_duration(period));
                    due.push((
                        uuid,
                        s.session_id,
                        s.player_name.clone(),
                        Arc::clone(&s.screen),
                        Arc::clone(&s.inventory),
                        Arc::clone(&s.slot_cache),
                        Arc::clone(&s.busy),
                    ));
                }
            }
            due
        };

        for (uuid, session_id, player_name, screen, inventory, slot_cache, busy) in entries {
            let _session_guard = ResetAtomicBoolOnDrop(&busy);
            let ctx = GuiContext {
                player_uuid: uuid,
                player_name,
                server,
                session_id,
                inventory: Some(&inventory),
            };
            if let Some(patches) = screen.on_tick_erased(&ctx).await {
                apply_slots_to_inventory(&inventory, patches, &slot_cache, false).await;
            }
        }
    }

    async fn handle_session_close(
        &self,
        server: &Server,
        player_uuid: ExaUuid,
        reason: GuiCloseReason,
    ) {
        let force = reason != GuiCloseReason::PlayerClosed;
        let removed = {
            let mut map = self.sessions.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = map.get_mut(&player_uuid) {
                if !force && entry.ignore_closes > 0 {
                    let within_grace = entry
                        .reopen_ignore_deadline
                        .is_some_and(|deadline| Instant::now() <= deadline);
                    if within_grace {
                        entry.ignore_closes -= 1;
                        if entry.ignore_closes == 0 {
                            entry.reopen_ignore_deadline = None;
                        }
                        return;
                    }
                    entry.ignore_closes = 0;
                    entry.reopen_ignore_deadline = None;
                }
                let old = map.remove(&player_uuid);
                if old.is_some() {
                    self.active_count.fetch_sub(1, Ordering::Relaxed);
                }
                old
            } else {
                None
            }
        };

        if let Some(session) = removed {
            let ctx = GuiCloseContext {
                player_uuid,
                player_name: session.player_name,
                server,
                session_id: session.session_id,
                inventory: session.inventory,
                reason,
            };
            session.screen.on_close_erased(&ctx).await;
            self.stop_ticker_if_empty();
        }
    }
}

const fn ticks_to_duration(ticks: u64) -> Duration {
    Duration::from_millis(ticks.saturating_mul(50))
}

/// Первичная батч-заливка всех слотов через единый вызов `inventory.set_all_items()`
/// и дедупликацией повторяющихся шаблонов `GuiItemSpec` (например, рамки) через `clone().await`.
async fn apply_initial_slots_batched(
    inventory: &Inventory,
    slots: Vec<(u32, GuiSlot)>,
    cache_lock: &Mutex<SlotCache>,
) {
    let inv_size = inventory.get_size() as usize;
    if inv_size == 0 {
        apply_slots_to_inventory(inventory, slots, cache_lock, true).await;
        return;
    }

    let mut to_build: Vec<(u32, GuiItemSpec)> = Vec::new();
    let mut raw_slots: Vec<(u32, ItemStack)> = Vec::new();
    let mut spec_counts: HashMap<GuiItemSpec, usize> = HashMap::new();

    {
        let mut cache = cache_lock.lock().unwrap_or_else(PoisonError::into_inner);
        for (slot_idx, content) in slots {
            if (slot_idx as usize) >= inv_size {
                continue;
            }
            match content {
                GuiSlot::Empty => {
                    cache.specs.remove(&slot_idx);
                    cache.raw_slots.remove(&slot_idx);
                }
                GuiSlot::Spec(spec) => {
                    *spec_counts.entry(spec.clone()).or_insert(0) += 1;
                    cache.raw_slots.remove(&slot_idx);
                    cache.specs.insert(slot_idx, spec.clone());
                    to_build.push((slot_idx, spec));
                }
                GuiSlot::Raw(stack) => {
                    cache.specs.remove(&slot_idx);
                    cache.raw_slots.insert(slot_idx);
                    raw_slots.push((slot_idx, stack));
                }
            }
        }
    }

    let mut full_items: Vec<Option<ItemStack>> =
        std::iter::repeat_with(|| None).take(inv_size).collect();
    let mut templates: HashMap<GuiItemSpec, ItemStack> = HashMap::new();

    for (slot_idx, spec) in to_build {
        let stack = if let Some(tmpl) = templates.get(&spec) {
            tmpl.clone().await
        } else {
            let built = spec.build_stack().await;
            if spec_counts.get(&spec).copied().unwrap_or(0) > 1 {
                templates.insert(spec, built.clone().await);
            }
            built
        };
        full_items[slot_idx as usize] = Some(stack);
    }

    for (slot_idx, stack) in raw_slots {
        full_items[slot_idx as usize] = Some(stack);
    }

    inventory.set_all_items(full_items).await;
}

/// Вычисляет diff под коротким синхронным lock (без клонирования всей таблицы кэша)
/// и применяет изменения к живому `Inventory` уже вне блокировки.
async fn apply_slots_to_inventory(
    inventory: &Inventory,
    slots: Vec<(u32, GuiSlot)>,
    cache_lock: &Mutex<SlotCache>,
    full_render: bool,
) {
    let mut to_clear: Vec<u32> = Vec::new();
    let mut to_build: Vec<(u32, GuiItemSpec)> = Vec::new();
    let mut raw_slots: Vec<(u32, ItemStack)> = Vec::new();
    let mut spec_counts: HashMap<GuiItemSpec, usize> = HashMap::new();

    {
        let mut cache = cache_lock.lock().unwrap_or_else(PoisonError::into_inner);

        if full_render {
            let mut seen_mask: u64 = 0;
            let mut seen_extra: Vec<u32> = Vec::new();
            for (idx, _) in &slots {
                if *idx < 64 {
                    seen_mask |= 1u64 << *idx;
                } else {
                    seen_extra.push(*idx);
                }
            }

            let is_kept = |idx: u32| -> bool {
                if idx < 64 {
                    (seen_mask & (1u64 << idx)) != 0
                } else {
                    seen_extra.contains(&idx)
                }
            };

            cache.specs.retain(|&idx, _| {
                let kept = is_kept(idx);
                if !kept {
                    to_clear.push(idx);
                }
                kept
            });
            cache.raw_slots.retain(|&idx| {
                let kept = is_kept(idx);
                if !kept {
                    to_clear.push(idx);
                }
                kept
            });
        }

        for (slot_idx, content) in slots {
            match content {
                GuiSlot::Empty => {
                    let had_spec = cache.specs.remove(&slot_idx).is_some();
                    let had_raw = cache.raw_slots.remove(&slot_idx);
                    if had_spec || had_raw || !full_render {
                        to_clear.push(slot_idx);
                    }
                }
                GuiSlot::Spec(spec) => {
                    cache.raw_slots.remove(&slot_idx);
                    if cache.specs.get(&slot_idx) == Some(&spec) {
                        continue;
                    }
                    *spec_counts.entry(spec.clone()).or_insert(0) += 1;
                    to_build.push((slot_idx, spec.clone()));
                    cache.specs.insert(slot_idx, spec);
                }
                GuiSlot::Raw(stack) => {
                    cache.specs.remove(&slot_idx);
                    cache.raw_slots.insert(slot_idx);
                    raw_slots.push((slot_idx, stack));
                }
            }
        }
    }

    for slot_idx in to_clear {
        inventory.set_item(slot_idx, None).await;
    }

    let mut templates: HashMap<GuiItemSpec, ItemStack> = HashMap::new();
    for (slot_idx, spec) in to_build {
        let stack = if let Some(tmpl) = templates.get(&spec) {
            tmpl.clone().await
        } else {
            let built = spec.build_stack().await;
            if spec_counts.get(&spec).copied().unwrap_or(0) > 1 {
                templates.insert(spec, built.clone().await);
            }
            built
        };
        inventory.set_item(slot_idx, Some(stack)).await;
    }

    for (slot_idx, stack) in raw_slots {
        inventory.set_item(slot_idx, Some(stack)).await;
    }
}

fn make_component(raw: &str) -> TextComponent {
    #[cfg(feature = "text")]
    {
        legacy(raw)
    }
    #[cfg(not(feature = "text"))]
    {
        TextComponent::text(raw)
    }
}

// --- Обработчики событий ---

struct ClickHandler(Arc<GuiManager>);

impl EventHandler<InventoryClickEvent> for ClickHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, InventoryClickEvent>) {
        if self.0.active_sessions() == 0 {
            return;
        }

        let Ok(mut ev) = event.get() else {
            return;
        };

        let player_uuid = ExaUuid::from_wit(ev.player.get_id());
        let session_meta = {
            let map = self
                .0
                .sessions
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            map.get(&player_uuid).map(|s| {
                (
                    s.is_transitioning,
                    s.session_id,
                    s.player_name.clone(),
                    Arc::clone(&s.screen),
                    Arc::clone(&s.inventory),
                    Arc::clone(&s.slot_cache),
                    Arc::clone(&s.last_click_at),
                    Arc::clone(&s.busy),
                )
            })
        };

        let Some((
            is_transitioning,
            session_id,
            player_name,
            screen,
            inventory,
            slot_cache,
            last_click_at,
            busy,
        )) = session_meta
        else {
            return;
        };

        if is_transitioning
            || busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            ev.cancelled = true;
            let _ = event.set(ev);
            return;
        }
        let busy_guard = ResetAtomicBoolOnDrop(&busy);

        if let Some(cd) = screen.click_cooldown() {
            let now = Instant::now();
            let mut guard = last_click_at.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(prev) = *guard
                && now.saturating_duration_since(prev) < cd
            {
                ev.cancelled = true;
                let _ = event.set(ev);
                return;
            }
            *guard = Some(now);
        }

        let container_size = inventory.get_size();
        let ctx = GuiClickContext {
            player: &ev.player,
            player_uuid,
            player_name: player_name.clone(),
            server: &server,
            session_id,
            inventory: &inventory,
            container_size,
            click_type: ev.click_type,
            slot: ev.slot,
            raw_slot: ev.raw_slot,
            hotbar_button: ev.hotbar_button,
            clicked_item: ev.clicked_item.as_ref(),
            cursor: ev.cursor.as_ref(),
        };

        let outcome = screen.on_click_erased(&ctx).await;

        if matches!(outcome, ClickOutcome::Reopen(_) | ClickOutcome::Close) {
            let mut map = self
                .0
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(s) = map.get_mut(&player_uuid)
                && s.session_id == session_id
            {
                s.is_transitioning = true;
            }
        }

        let should_cancel = match &outcome {
            ClickOutcome::Allow | ClickOutcome::AllowAndRefresh => false,
            ClickOutcome::Cancel
            | ClickOutcome::CancelAndRefresh
            | ClickOutcome::CancelAndPatch(_)
            | ClickOutcome::Reopen(_)
            | ClickOutcome::Close => true,
        };
        ev.cancelled = should_cancel;
        let _ = event.set(ev);

        match outcome {
            ClickOutcome::Cancel | ClickOutcome::Allow => {}
            ClickOutcome::CancelAndRefresh => {
                let _ = self.0.refresh(&server, player_uuid).await;
            }
            ClickOutcome::AllowAndRefresh => {
                let weak = Arc::downgrade(&self.0);
                let _ = scheduler::schedule_delayed_task(1, move |srv| async move {
                    if let Some(mgr) = weak.upgrade() {
                        let _ = mgr.refresh_if_session(&srv, player_uuid, session_id).await;
                    }
                });
            }
            ClickOutcome::CancelAndPatch(patches) => {
                apply_slots_to_inventory(&inventory, patches, &slot_cache, false).await;
            }
            ClickOutcome::Reopen(next_screen) => {
                drop(busy_guard);
                if let Some(player) = server.get_player_by_uuid(player_uuid.to_wit()) {
                    self.0.open_erased(&server, &player, next_screen.0).await;
                }
            }
            ClickOutcome::Close => {
                drop(busy_guard);
                let _ = self.0.close_player(&server, player_uuid).await;
            }
        }
    }
}

struct DragHandler(Arc<GuiManager>);

impl EventHandler<InventoryDragEvent> for DragHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, InventoryDragEvent>) {
        if self.0.active_sessions() == 0 {
            return;
        }
        let Ok(mut ev) = event.get() else {
            return;
        };
        let uuid = ExaUuid::from_wit(ev.player.get_id());
        let should_cancel = {
            let map = self
                .0
                .sessions
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            map.get(&uuid)
                .is_some_and(|s| s.is_transitioning || !s.screen.allow_drag())
        };
        if should_cancel {
            ev.cancelled = true;
            let _ = event.set(ev);
        }
    }
}

struct CloseHandler(Arc<GuiManager>);

impl EventHandler<InventoryCloseEvent> for CloseHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, InventoryCloseEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        let uuid = ExaUuid::from_wit(ev.player.get_id());
        let is_pending_only = {
            let map = self
                .0
                .sessions
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            !map.get(&uuid).is_some_and(|s| s.ignore_closes > 0)
        };
        if is_pending_only {
            self.0
                .pending_opens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&uuid);
        }
        if self.0.active_sessions() == 0 {
            return;
        }
        self.0
            .handle_session_close(&server, uuid, GuiCloseReason::PlayerClosed)
            .await;
    }
}

struct LeaveHandler(Arc<GuiManager>);

impl EventHandler<PlayerLeaveEvent> for LeaveHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        let uuid = ExaUuid::from_wit(ev.player.get_id());
        self.0
            .pending_opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&uuid);
        if self.0.active_sessions() == 0 {
            return;
        }
        self.0
            .handle_session_close(&server, uuid, GuiCloseReason::PlayerDisconnected)
            .await;
    }
}

type ConfirmCallback =
    Arc<dyn for<'a> Fn(&'a GuiClickContext<'a>) -> LocalBoxFuture<'a, ClickOutcome> + Send + Sync>;

/// Псевдоним для [`ConfirmScreen`].
pub type ConfirmationScreen = ConfirmScreen;

/// Готовое диалоговое окно подтверждения (Подтвердить / Отмена) размером 9x3.
pub struct ConfirmScreen {
    title: String,
    prompt_item: GuiItemSpec,
    confirm_item: GuiItemSpec,
    cancel_item: GuiItemSpec,
    on_confirm: Option<ConfirmCallback>,
    on_cancel: Option<ConfirmCallback>,
    acted: AtomicBool,
}

impl ConfirmScreen {
    #[must_use]
    pub fn new(title: impl Into<String>, prompt_item: GuiItemSpec) -> Self {
        Self {
            title: title.into(),
            prompt_item,
            confirm_item: GuiItemSpec::new("minecraft:lime_concrete", 1)
                .name("&a&l✔ Confirm")
                .add_lore("&7Click to confirm this action"),
            cancel_item: GuiItemSpec::new("minecraft:red_concrete", 1)
                .name("&c&l✘ Cancel")
                .add_lore("&7Click to cancel and return"),
            on_confirm: None,
            on_cancel: None,
            acted: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn confirm_item(mut self, item: GuiItemSpec) -> Self {
        self.confirm_item = item;
        self
    }

    #[must_use]
    pub fn cancel_item(mut self, item: GuiItemSpec) -> Self {
        self.cancel_item = item;
        self
    }

    #[must_use]
    pub fn on_confirm<F>(mut self, f: F) -> Self
    where
        F: for<'a> Fn(&'a GuiClickContext<'a>) -> LocalBoxFuture<'a, ClickOutcome>
            + Send
            + Sync
            + 'static,
    {
        self.on_confirm = Some(Arc::new(f));
        self
    }

    #[must_use]
    pub fn on_cancel<F>(mut self, f: F) -> Self
    where
        F: for<'a> Fn(&'a GuiClickContext<'a>) -> LocalBoxFuture<'a, ClickOutcome>
            + Send
            + Sync
            + 'static,
    {
        self.on_cancel = Some(Arc::new(f));
        self
    }
}

impl GuiScreen for ConfirmScreen {
    fn screen_type(&self) -> Screen {
        Screen::Generic9x3
    }

    fn click_cooldown(&self) -> Option<Duration> {
        Some(Duration::from_millis(250))
    }

    fn title(&self, _ctx: &GuiContext<'_>) -> TextComponent {
        make_component(&self.title)
    }

    async fn render(&self, _ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)> {
        vec![
            (11, GuiSlot::Spec(self.confirm_item.clone())),
            (13, GuiSlot::Spec(self.prompt_item.clone())),
            (15, GuiSlot::Spec(self.cancel_item.clone())),
        ]
    }

    async fn on_click(&self, ctx: &GuiClickContext<'_>) -> ClickOutcome {
        if !ctx.is_top_inventory() {
            return ClickOutcome::Cancel;
        }
        match ctx.raw_slot {
            11 => {
                if self.acted.swap(true, Ordering::AcqRel) {
                    return ClickOutcome::Cancel;
                }
                match &self.on_confirm {
                    Some(cb) => cb(ctx).await,
                    None => ClickOutcome::Close,
                }
            }
            15 => {
                if self.acted.swap(true, Ordering::AcqRel) {
                    return ClickOutcome::Cancel;
                }
                match &self.on_cancel {
                    Some(cb) => cb(ctx).await,
                    None => ClickOutcome::Close,
                }
            }
            _ => ClickOutcome::Cancel,
        }
    }
}

/// Вспомогательная математика для меню со страницами.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pagination {
    pub page: usize,
    pub per_page: usize,
    pub total_items: usize,
}

impl Pagination {
    #[must_use]
    pub const fn new(page: usize, per_page: usize, total_items: usize) -> Self {
        Self {
            page,
            per_page: if per_page == 0 { 1 } else { per_page },
            total_items,
        }
    }

    #[must_use]
    pub const fn total_pages(&self) -> usize {
        if self.total_items == 0 {
            1
        } else {
            self.total_items.div_ceil(self.per_page)
        }
    }

    #[must_use]
    pub fn clamped_page(&self) -> usize {
        self.page.min(self.total_pages().saturating_sub(1))
    }

    #[must_use]
    pub fn has_prev(&self) -> bool {
        self.clamped_page() > 0
    }

    #[must_use]
    pub fn has_next(&self) -> bool {
        self.clamped_page() + 1 < self.total_pages()
    }

    #[must_use]
    pub fn range(&self) -> core::ops::Range<usize> {
        let p = self.clamped_page();
        let start = p * self.per_page;
        let end = (start + self.per_page).min(self.total_items);
        start..end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_handles_empty_and_bounds() {
        let empty = Pagination::new(5, 10, 0);
        assert_eq!(empty.total_pages(), 1);
        assert_eq!(empty.clamped_page(), 0);
        assert!(!empty.has_prev());
        assert!(!empty.has_next());
        assert_eq!(empty.range(), 0..0);

        let paged = Pagination::new(1, 10, 25);
        assert_eq!(paged.total_pages(), 3);
        assert!(paged.has_prev());
        assert!(paged.has_next());
        assert_eq!(paged.range(), 10..20);
    }

    #[test]
    fn editable_guard_protects_button_slots() {
        let guard = EditableGuard::range(0..41).protect(4);
        assert!(guard.is_top_slot_editable(0));
        assert!(!guard.is_top_slot_editable(4));
        assert!(guard.is_top_slot_editable(40));
        assert!(!guard.is_top_slot_editable(45));
    }

    #[test]
    fn translates_bottom_inventory_slots() {
        assert_eq!(translate_bottom_slot(54, 10), None);
        assert_eq!(translate_bottom_slot(54, 54), Some(9));
        assert_eq!(translate_bottom_slot(54, 80), Some(35));
        assert_eq!(translate_bottom_slot(54, 81), Some(0));
        assert_eq!(translate_bottom_slot(54, 89), Some(8));
        assert_eq!(translate_bottom_slot(54, -1), None);
    }

    #[test]
    fn gui_item_spec_rich_components_and_hex() {
        assert_eq!(parse_rgb_hex("#FF5500"), Some(0xFF5500));
        assert_eq!(parse_rgb_hex("00aaff"), Some(0x00AAFF));
        assert_eq!(parse_rgb_hex("#FFF"), None);

        let plain = GuiItemSpec::new("minecraft:diamond", 1);
        assert!(!plain.has_rich_components());

        let rich = GuiItemSpec::player_head_texture("eyJ0ZXh0dXJlcyI6e319")
            .custom_model_data(1001)
            .item_model("exa:menu/crown")
            .dyed_color_hex("#123456")
            .hide_tooltip(true)
            .hide_attributes(true)
            .unbreakable(true)
            .enchantment("unbreaking", 3);
        assert!(rich.has_rich_components());

        let tree = rich.build_components_nbt();
        assert_eq!(tree.root, 0);
        let NbtTag::Compound(ref root_entries) = tree.tags[0] else {
            panic!("expected root compound");
        };
        let comp_entry = root_entries
            .iter()
            .find(|e| e.key == "components")
            .expect("components entry missing");
        let NbtTag::Compound(ref comps) = tree.tags[comp_entry.value as usize] else {
            panic!("expected components compound");
        };
        let keys: Vec<&str> = comps.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"minecraft:custom_model_data"));
        assert!(keys.contains(&"minecraft:item_model"));
        assert!(keys.contains(&"minecraft:profile"));
        assert!(keys.contains(&"minecraft:dyed_color"));
        assert!(keys.contains(&"minecraft:hide_tooltip"));
        assert!(keys.contains(&"minecraft:tooltip_display"));
        assert!(keys.contains(&"minecraft:hide_additional_tooltip"));
        assert!(keys.contains(&"minecraft:unbreakable"));
        assert!(keys.contains(&"minecraft:enchantments"));
    }
}