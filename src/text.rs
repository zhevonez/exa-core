use pumpkin_plugin_api::TextComponent;
use pumpkin_plugin_api::command::CommandSender;
use pumpkin_plugin_api::common::{NamedColor, RgbColor};
use pumpkin_plugin_api::player::Player;

/// Набор стандартных символов экосистемы `Exa*` (поддерживаются базовым шрифтом Minecraft).
pub struct ExaIcons;

impl ExaIcons {
    pub const ARROW_RIGHT: &'static str = "»";
    pub const CHECK: &'static str = "✔";
    pub const CROSS: &'static str = "✘";
    pub const DOT: &'static str = "•";
    pub const WARN: &'static str = "⚡";
    pub const STAR: &'static str = "★";
    pub const PREV: &'static str = "◀";
    pub const NEXT: &'static str = "▶";
    pub const PIPE: &'static str = "│";
}

/// Стиль оформления префикса плагина в чате.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(
    any(
        feature = "config",
        feature = "storage",
        feature = "spatial",
        feature = "i18n",
        feature = "nbt",
        feature = "ipc",
        feature = "updater",
        feature = "app",
        feature = "pdc"
    ),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(
        feature = "config",
        feature = "storage",
        feature = "spatial",
        feature = "i18n",
        feature = "nbt",
        feature = "ipc",
        feature = "updater",
        feature = "app",
        feature = "pdc"
    ),
    serde(rename_all = "snake_case")
)]
pub enum PrefixStyle {
    /// Классические скобки: `&8[&6&lExaInv&8] &r` (по умолчанию).
    #[default]
    Brackets,
    /// Современная стрелка: `&6&lExaInv &8» &r`.
    Arrow,
    /// Минималистичная точка: `&6&lExaInv &8• &r`.
    Dot,
}

impl PrefixStyle {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "brackets" | "[]" | "bracket" => Some(Self::Brackets),
            "arrow" | "»" => Some(Self::Arrow),
            "dot" | "•" => Some(Self::Dot),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Brackets => "brackets",
            Self::Arrow => "arrow",
            Self::Dot => "dot",
        }
    }

    #[must_use]
    pub fn format_legacy(self, plugin_name: &str, theme: &ExaTheme) -> String {
        match self {
            Self::Brackets => {
                format!(
                    "{}[{}{}{}] &r",
                    theme.muted, theme.primary_bold, plugin_name, theme.muted
                )
            }
            Self::Arrow => format!(
                "{}{} {}{} &r",
                theme.primary_bold, plugin_name, theme.muted, ExaIcons::ARROW_RIGHT
            ),
            Self::Dot => format!(
                "{}{} {}{} &r",
                theme.primary_bold, plugin_name, theme.muted, ExaIcons::DOT
            ),
        }
    }
}

/// Встроенные цветовые пресеты `Exa*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(
    any(
        feature = "config",
        feature = "storage",
        feature = "spatial",
        feature = "i18n",
        feature = "nbt",
        feature = "ipc",
        feature = "updater",
        feature = "app",
        feature = "pdc"
    ),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(
        feature = "config",
        feature = "storage",
        feature = "spatial",
        feature = "i18n",
        feature = "nbt",
        feature = "ipc",
        feature = "updater",
        feature = "app",
        feature = "pdc"
    ),
    serde(rename_all = "snake_case")
)]
pub enum ThemePreset {
    /// Фирменная тыквенно-золотая тема (по умолчанию).
    #[default]
    Pumpkin,
    /// Изумрудная тема.
    Emerald,
    /// Аметистовая тема.
    Amethyst,
    /// Океанская тема.
    Ocean,
}

impl ThemePreset {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pumpkin" | "gold" | "orange" => Some(Self::Pumpkin),
            "emerald" | "green" => Some(Self::Emerald),
            "amethyst" | "purple" => Some(Self::Amethyst),
            "ocean" | "blue" | "aqua" => Some(Self::Ocean),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pumpkin => "pumpkin",
            Self::Emerald => "emerald",
            Self::Amethyst => "amethyst",
            Self::Ocean => "ocean",
        }
    }
}

/// Единая цветовая тема оформления сообщений, команд и GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExaTheme {
    pub preset: ThemePreset,
    pub primary: String,
    pub primary_bold: String,
    pub secondary: String,
    pub text: String,
    pub bright: String,
    pub muted: String,
    pub success: String,
    pub error: String,
    pub warn: String,
    pub grad_start: (u8, u8, u8),
    pub grad_end: (u8, u8, u8),
    pub gui_border_primary: String,
    pub gui_border_secondary: String,
    pub show_gui_borders: bool,
}

impl Default for ExaTheme {
    fn default() -> Self {
        Self::pumpkin()
    }
}

impl ExaTheme {
    #[must_use]
    pub fn from_preset(preset: ThemePreset) -> Self {
        match preset {
            ThemePreset::Pumpkin => Self::pumpkin(),
            ThemePreset::Emerald => Self::emerald(),
            ThemePreset::Amethyst => Self::amethyst(),
            ThemePreset::Ocean => Self::ocean(),
        }
    }

    #[must_use]
    pub fn pumpkin() -> Self {
        Self {
            preset: ThemePreset::Pumpkin,
            primary: "&6".into(),
            primary_bold: "&6&l".into(),
            secondary: "&e".into(),
            text: "&7".into(),
            bright: "&f".into(),
            muted: "&8".into(),
            success: "&a".into(),
            error: "&c".into(),
            warn: "&e".into(),
            grad_start: (255, 122, 0),
            grad_end: (255, 208, 0),
            gui_border_primary: "minecraft:orange_stained_glass_pane".into(),
            gui_border_secondary: "minecraft:gray_stained_glass_pane".into(),
            show_gui_borders: false,
        }
    }

    #[must_use]
    pub fn emerald() -> Self {
        Self {
            preset: ThemePreset::Emerald,
            primary: "&a".into(),
            primary_bold: "&a&l".into(),
            secondary: "&2".into(),
            text: "&7".into(),
            bright: "&f".into(),
            muted: "&8".into(),
            success: "&a".into(),
            error: "&c".into(),
            warn: "&e".into(),
            grad_start: (46, 204, 113),
            grad_end: (163, 255, 130),
            gui_border_primary: "minecraft:lime_stained_glass_pane".into(),
            gui_border_secondary: "minecraft:green_stained_glass_pane".into(),
            show_gui_borders: false,
        }
    }

    #[must_use]
    pub fn amethyst() -> Self {
        Self {
            preset: ThemePreset::Amethyst,
            primary: "&d".into(),
            primary_bold: "&5&l".into(),
            secondary: "&5".into(),
            text: "&7".into(),
            bright: "&f".into(),
            muted: "&8".into(),
            success: "&a".into(),
            error: "&c".into(),
            warn: "&e".into(),
            grad_start: (170, 75, 255),
            grad_end: (255, 130, 220),
            gui_border_primary: "minecraft:purple_stained_glass_pane".into(),
            gui_border_secondary: "minecraft:magenta_stained_glass_pane".into(),
            show_gui_borders: false,
        }
    }

    #[must_use]
    pub fn ocean() -> Self {
        Self {
            preset: ThemePreset::Ocean,
            primary: "&b".into(),
            primary_bold: "&b&l".into(),
            secondary: "&3".into(),
            text: "&7".into(),
            bright: "&f".into(),
            muted: "&8".into(),
            success: "&a".into(),
            error: "&c".into(),
            warn: "&e".into(),
            grad_start: (0, 180, 255),
            grad_end: (110, 240, 255),
            gui_border_primary: "minecraft:light_blue_stained_glass_pane".into(),
            gui_border_secondary: "minecraft:cyan_stained_glass_pane".into(),
            show_gui_borders: false,
        }
    }

    #[must_use]
    pub fn prefix(&self, plugin_name: &str, style: PrefixStyle) -> ExaPrefix {
        ExaPrefix::from_legacy(style.format_legacy(plugin_name, self))
    }

    #[must_use]
    pub fn brand_gradient(&self, text: &str, bold: bool) -> TextComponent {
        let (r1, g1, b1) = self.grad_start;
        let (r2, g2, b2) = self.grad_end;
        gradient_rgb(
            text,
            &[
                RgbColor {
                    r: r1,
                    g: g1,
                    b: b1,
                },
                RgbColor {
                    r: r2,
                    g: g2,
                    b: b2,
                },
            ],
            bold,
        )
    }

    #[must_use]
    pub const fn with_gui_borders(mut self, show: bool) -> Self {
        self.show_gui_borders = show;
        self
    }

    /// Разделительная полоса шириной 40 символов в стиле темы.
    #[must_use]
    pub fn divider(&self) -> TextComponent {
        legacy(&format!("{}&m                                        ", self.muted))
    }
}

/// Преобразует legacy-строку с `&`-кодами в `TextComponent`.
#[must_use]
pub fn legacy(input: &str) -> TextComponent {
    TextComponent::from_legacy_string_with_code(input, '&')
}

/// Преобразует legacy-строку в `TextComponent` с явно отключённым `italic` (для имён/lore предметов).
#[must_use]
pub fn legacy_no_italic(input: &str) -> TextComponent {
    legacy(input).italic(false)
}

/// Создаёт чистый `TextComponent` без парсинга цветовых кодов.
#[must_use]
pub fn plain(input: &str) -> TextComponent {
    TextComponent::text(input)
}

/// Создаёт `TextComponent` с плавным RGB-градиентом.
#[must_use]
pub fn gradient_rgb(text: &str, colors: &[RgbColor], bold: bool) -> TextComponent {
    let comp = TextComponent::text(text).gradient(colors);
    if bold { comp.bold(true) } else { comp }
}

/// Фирменный тыквенно-золотой градиент (`#FF7A00` -> `#FFD000`).
#[must_use]
pub fn pumpkin_gradient(text: &str, bold: bool) -> TextComponent {
    ExaTheme::pumpkin().brand_gradient(text, bold)
}

/// Удобный префикс плагина для форматирования всех сообщений в одном стиле.
#[derive(Debug, Clone)]
pub struct ExaPrefix {
    raw_legacy: String,
}

impl ExaPrefix {
    #[must_use]
    pub fn from_legacy(raw_legacy: impl Into<String>) -> Self {
        Self {
            raw_legacy: raw_legacy.into(),
        }
    }

    /// Стандартный префикс по умолчанию: `&8[&6&l<Name>&8] &r`.
    #[must_use]
    pub fn standard(plugin_name: &str) -> Self {
        ExaTheme::pumpkin().prefix(plugin_name, PrefixStyle::Brackets)
    }

    #[must_use]
    pub fn themed(plugin_name: &str, theme: &ExaTheme, style: PrefixStyle) -> Self {
        theme.prefix(plugin_name, style)
    }

    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw_legacy
    }

    #[must_use]
    pub fn legacy(&self, body: &str) -> TextComponent {
        legacy(&self.raw_legacy).add_child(legacy(body))
    }

    #[must_use]
    pub fn component(&self, body: TextComponent) -> TextComponent {
        legacy(&self.raw_legacy).add_child(body)
    }

    #[must_use]
    pub fn colored(&self, body: &str, color: NamedColor) -> TextComponent {
        self.component(TextComponent::text(body).color_named(color))
    }

    #[must_use]
    pub fn rgb(&self, body: &str, r: u8, g: u8, b: u8) -> TextComponent {
        self.component(TextComponent::text(body).color_rgb(RgbColor { r, g, b }))
    }

    pub fn send(&self, player: &Player, body_legacy: &str) {
        player.send_system_message(self.legacy(body_legacy), false);
    }

    pub fn send_component(&self, player: &Player, body: TextComponent) {
        player.send_system_message(self.component(body), false);
    }
}

#[must_use]
pub fn prefixed(prefix: &ExaPrefix, body: &str) -> TextComponent {
    prefix.legacy(body)
}

pub fn msg(player: &Player, body_legacy: &str) {
    player.send_system_message(legacy(body_legacy), false);
}

#[must_use]
pub fn clickable_url(label_legacy: &str, url: &str, hover_legacy: Option<&str>) -> TextComponent {
    let mut comp = legacy(label_legacy).click_open_url(url);
    if let Some(hover) = hover_legacy {
        comp = comp.hover_show_text(legacy(hover));
    }
    comp
}

#[must_use]
pub fn clickable_command(
    label_legacy: &str,
    command: &str,
    suggest_only: bool,
    hover_legacy: Option<&str>,
) -> TextComponent {
    let mut comp = if suggest_only {
        legacy(label_legacy).click_suggest_command(command)
    } else {
        legacy(label_legacy).click_run_command(command)
    };
    if let Some(hover) = hover_legacy {
        comp = comp.hover_show_text(legacy(hover));
    }
    comp
}

/// Форматирует большие числа компактно без float-арифметики: `999`, `1.5K`, `1.25M`, `2.5B`.
#[must_use]
pub fn format_compact(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    const SUFFIXES: [(u64, &str); 4] = [
        (1_000_000_000_000, "T"),
        (1_000_000_000, "B"),
        (1_000_000, "M"),
        (1_000, "K"),
    ];
    for (div, suffix) in SUFFIXES {
        if value >= div {
            let scaled = ((u128::from(value) * 100) + u128::from(div / 2)) / u128::from(div);
            let whole = scaled / 100;
            let frac = (scaled % 100) as u64;
            if frac == 0 {
                return format!("{whole}{suffix}");
            }
            if frac.is_multiple_of(10) {
                return format!("{whole}.{}{suffix}", frac / 10);
            }
            return format!("{whole}.{frac:02}{suffix}");
        }
    }
    value.to_string()
}

/// Форматирует размер в байтах без float-арифметики: `512 B`, `1.5 KB`, `1.47 MB`, `2.00 GB`.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        let scaled = (u128::from(bytes) * 10 + u128::from(KB / 2)) / u128::from(KB);
        format!("{}.{} KB", scaled / 10, scaled % 10)
    } else if bytes < GB {
        let scaled = (u128::from(bytes) * 100 + u128::from(MB / 2)) / u128::from(MB);
        format!("{}.{:02} MB", scaled / 100, scaled % 100)
    } else {
        let scaled = (u128::from(bytes) * 100 + u128::from(GB / 2)) / u128::from(GB);
        format!("{}.{:02} GB", scaled / 100, scaled % 100)
    }
}

/// Строит текстовый прогресс-бар фиксированной ширины.
#[must_use]
pub fn progress_bar(
    current: f64,
    max: f64,
    width: usize,
    filled_seg: &str,
    empty_seg: &str,
) -> String {
    let safe_width = width.min(256);
    if safe_width == 0 {
        return String::new();
    }
    let ratio = if max <= 0.0 || current.is_nan() || max.is_nan() {
        0.0
    } else {
        (current / max).clamp(0.0, 1.0)
    };
    let filled_count = ((ratio * (safe_width as f64)).round() as usize).min(safe_width);
    let empty_count = safe_width - filled_count;

    let mut out =
        String::with_capacity(filled_count * filled_seg.len() + empty_count * empty_seg.len());
    for _ in 0..filled_count {
        out.push_str(filled_seg);
    }
    for _ in 0..empty_count {
        out.push_str(empty_seg);
    }
    out
}

/// Постраничный вывод длинных списков в чат с кликабельными кнопками.
#[derive(Debug, Clone)]
pub struct ChatPaginator {
    pub per_page: usize,
    pub command_template: String,
    pub prev_label: String,
    pub next_label: String,
    pub page_label: String,
    pub prev_hover: Option<String>,
    pub next_hover: Option<String>,
}

impl ChatPaginator {
    #[must_use]
    pub fn new(per_page: usize, command_template: impl Into<String>) -> Self {
        Self::with_theme(per_page, command_template, &ExaTheme::pumpkin())
    }

    #[must_use]
    pub fn with_theme(
        per_page: usize,
        command_template: impl Into<String>,
        theme: &ExaTheme,
    ) -> Self {
        Self {
            per_page: per_page.max(1),
            command_template: command_template.into(),
            prev_label: format!("{}[{} Prev]", theme.primary, ExaIcons::PREV),
            next_label: format!("{}[Next {}]", theme.primary, ExaIcons::NEXT),
            page_label: format!(
                " {}{} {}Page {}{{page}}{}/{{total}} {}{} ",
                theme.muted,
                ExaIcons::PIPE,
                theme.text,
                theme.secondary,
                theme.text,
                theme.muted,
                ExaIcons::PIPE
            ),
            prev_hover: Some(format!("{}Click for previous page", theme.text)),
            next_hover: Some(format!("{}Click for next page", theme.text)),
        }
    }

    #[must_use]
    pub fn labels(
        mut self,
        prev_label: impl Into<String>,
        page_label: impl Into<String>,
        next_label: impl Into<String>,
    ) -> Self {
        self.prev_label = prev_label.into();
        self.page_label = page_label.into();
        self.next_label = next_label.into();
        self
    }

    #[must_use]
    pub fn hover_hints(
        mut self,
        prev_hover: Option<String>,
        next_hover: Option<String>,
    ) -> Self {
        self.prev_hover = prev_hover;
        self.next_hover = next_hover;
        self
    }

    #[must_use]
    pub fn page_bounds(
        &self,
        total_items: usize,
        page_1_based: usize,
    ) -> (core::ops::Range<usize>, usize, usize) {
        let total_pages = if total_items == 0 {
            1
        } else {
            total_items.div_ceil(self.per_page)
        };
        let clamped = page_1_based.clamp(1, total_pages);
        let start = (clamped - 1) * self.per_page;
        let end = (start + self.per_page).min(total_items);
        (start..end, clamped, total_pages)
    }

    #[must_use]
    pub fn render_components(
        &self,
        header_legacy: Option<&str>,
        items_legacy: &[String],
        page_1_based: usize,
    ) -> Vec<TextComponent> {
        let (range, page, total_pages) = self.page_bounds(items_legacy.len(), page_1_based);
        let mut out = Vec::with_capacity(range.len() + 2);

        if let Some(hdr) = header_legacy {
            out.push(legacy(hdr));
        }

        for line in &items_legacy[range] {
            out.push(legacy(line));
        }

        let footer = self.build_footer(page, total_pages);
        out.push(footer);
        out
    }

    /// Рендерит страницу произвольных элементов через ленивый билдер `TextComponent`
    /// (вызывается только для строк текущей страницы, не требует `TextComponent: Clone`).
    #[must_use]
    pub fn render_mapped<T>(
        &self,
        header_legacy: Option<&str>,
        items: &[T],
        page_1_based: usize,
        mut render_item: impl FnMut(&T) -> TextComponent,
    ) -> Vec<TextComponent> {
        let (range, page, total_pages) = self.page_bounds(items.len(), page_1_based);
        let mut out = Vec::with_capacity(range.len() + 2);

        if let Some(hdr) = header_legacy {
            out.push(legacy(hdr));
        }

        for item in &items[range] {
            out.push(render_item(item));
        }

        out.push(self.build_footer(page, total_pages));
        out
    }

    fn build_footer(&self, page: usize, total_pages: usize) -> TextComponent {
        let prev_comp = if page > 1 {
            let cmd = self
                .command_template
                .replace("{page}", &(page - 1).to_string());
            clickable_command(&self.prev_label, &cmd, false, self.prev_hover.as_deref())
        } else {
            legacy(&format!("&8{}", ExaIcons::PREV))
        };

        let mid_txt = self
            .page_label
            .replace("{page}", &page.to_string())
            .replace("{total}", &total_pages.to_string());
        let mid_comp = legacy(&mid_txt);

        let next_comp = if page < total_pages {
            let cmd = self
                .command_template
                .replace("{page}", &(page + 1).to_string());
            clickable_command(&self.next_label, &cmd, false, self.next_hover.as_deref())
        } else {
            legacy(&format!("&8{}", ExaIcons::NEXT))
        };

        prev_comp.add_child(mid_comp).add_child(next_comp)
    }

    pub fn send_player(
        &self,
        player: &Player,
        header_legacy: Option<&str>,
        items_legacy: &[String],
        page_1_based: usize,
    ) {
        for comp in self.render_components(header_legacy, items_legacy, page_1_based) {
            player.send_system_message(comp, false);
        }
    }

    pub fn send_player_mapped<T>(
        &self,
        player: &Player,
        header_legacy: Option<&str>,
        items: &[T],
        page_1_based: usize,
        render_item: impl FnMut(&T) -> TextComponent,
    ) {
        for comp in self.render_mapped(header_legacy, items, page_1_based, render_item) {
            player.send_system_message(comp, false);
        }
    }

    pub fn send_sender(
        &self,
        sender: &CommandSender,
        header_legacy: Option<&str>,
        items_legacy: &[String],
        page_1_based: usize,
    ) {
        for comp in self.render_components(header_legacy, items_legacy, page_1_based) {
            sender.send_message(comp);
        }
    }

    pub fn send_sender_mapped<T>(
        &self,
        sender: &CommandSender,
        header_legacy: Option<&str>,
        items: &[T],
        page_1_based: usize,
        render_item: impl FnMut(&T) -> TextComponent,
    ) {
        for comp in self.render_mapped(header_legacy, items, page_1_based, render_item) {
            sender.send_message(comp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_defaults_to_brackets_and_pumpkin_gold() {
        let pfx = ExaPrefix::standard("ExaInv");
        assert_eq!(pfx.raw(), "&8[&6&lExaInv&8] &r");

        let arrow = ExaTheme::pumpkin().prefix("ExaInv", PrefixStyle::Arrow);
        assert_eq!(arrow.raw(), "&6&lExaInv &8» &r");

        let dot = ExaTheme::pumpkin().prefix("ExaInv", PrefixStyle::Dot);
        assert_eq!(dot.raw(), "&6&lExaInv &8• &r");
    }

    #[test]
    fn parses_presets_and_styles() {
        assert_eq!(PrefixStyle::parse("brackets"), Some(PrefixStyle::Brackets));
        assert_eq!(PrefixStyle::parse("arrow"), Some(PrefixStyle::Arrow));
        assert_eq!(ThemePreset::parse("gold"), Some(ThemePreset::Pumpkin));
        assert_eq!(ThemePreset::parse("emerald"), Some(ThemePreset::Emerald));
    }

    #[test]
    fn chat_paginator_computes_bounds() {
        let p = ChatPaginator::new(5, "/log page {page}");
        assert_eq!(p.page_bounds(0, 3), (0..0, 1, 1));
        assert_eq!(p.page_bounds(12, 2), (5..10, 2, 3));
        assert_eq!(p.page_bounds(12, 99), (10..12, 3, 3));
    }

    #[test]
    fn formats_numbers_bytes_and_bars() {
        assert_eq!(format_compact(950), "950");
        assert_eq!(format_compact(1_500), "1.5K");
        assert_eq!(format_compact(1_250_000), "1.25M");

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");

        assert_eq!(progress_bar(5.0, 10.0, 4, "#", "-"), "##--");
        assert_eq!(progress_bar(-1.0, 10.0, 3, "#", "-"), "---");
        assert_eq!(progress_bar(99.0, 10.0, 3, "#", "-"), "###");
        assert_eq!(progress_bar(1.0, 1.0, 1_000_000, "#", "-").len(), 256);
    }
}