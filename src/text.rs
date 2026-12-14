use pumpkin_plugin_api::TextComponent;
use pumpkin_plugin_api::common::{NamedColor, RgbColor};
use pumpkin_plugin_api::player::Player;

/// Преобразует legacy-строку с `&`-кодами (например, `"&aГотово!"`) в `TextComponent`.
#[must_use]
pub fn legacy(input: &str) -> TextComponent {
    TextComponent::from_legacy_string_with_code(input, '&')
}

/// Создаёт чистый `TextComponent` без парсинга цветовых кодов.
#[must_use]
pub fn plain(input: &str) -> TextComponent {
    TextComponent::text(input)
}

/// Удобный префикс плагина для форматирования всех сообщений в одном стиле.
#[derive(Debug, Clone)]
pub struct ExaPrefix {
    raw_legacy: String,
}

impl ExaPrefix {
    /// Создаёт префикс из legacy-строки (с `&`-кодами), например:
    /// `ExaPrefix::from_legacy("&8[&bExaInv&8] &r")`
    #[must_use]
    pub fn from_legacy(raw_legacy: impl Into<String>) -> Self {
        Self {
            raw_legacy: raw_legacy.into(),
        }
    }

    /// Стандартный префикс в стиле Exa*: `&8[&b<Name>&8] &r`.
    #[must_use]
    pub fn standard(plugin_name: &str) -> Self {
        Self {
            raw_legacy: format!("&8[&b{plugin_name}&8] &r"),
        }
    }

    /// Собирает компонент: `<prefix><body (с '&'-кодами)>`.
    #[must_use]
    pub fn legacy(&self, body: &str) -> TextComponent {
        legacy(&self.raw_legacy).add_child(legacy(body))
    }

    /// Собирает компонент: `<prefix><готовый TextComponent>`.
    #[must_use]
    pub fn component(&self, body: TextComponent) -> TextComponent {
        legacy(&self.raw_legacy).add_child(body)
    }

    /// Собирает компонент с произвольным цветом из `NamedColor`.
    #[must_use]
    pub fn colored(&self, body: &str, color: NamedColor) -> TextComponent {
        self.component(TextComponent::text(body).color_named(color))
    }

    /// Собирает компонент с RGB-цветом.
    #[must_use]
    pub fn rgb(&self, body: &str, r: u8, g: u8, b: u8) -> TextComponent {
        self.component(TextComponent::text(body).color_rgb(RgbColor { r, g, b }))
    }

    /// Отправляет игроку сообщение в чат с префиксом.
    pub fn send(&self, player: &Player, body_legacy: &str) {
        player.send_system_message(self.legacy(body_legacy), false);
    }

    /// Отправляет игроку готовый `TextComponent` с префиксом.
    pub fn send_component(&self, player: &Player, body: TextComponent) {
        player.send_system_message(self.component(body), false);
    }
}

/// Быстрая сборка сообщения из пары `(prefix, legacy_body)`.
#[must_use]
pub fn prefixed(prefix: &ExaPrefix, body: &str) -> TextComponent {
    prefix.legacy(body)
}

/// Быстрая отправка legacy-сообщения игроку в чат (без actionbar overlay).
pub fn msg(player: &Player, body_legacy: &str) {
    player.send_system_message(legacy(body_legacy), false);
}

/// Создаёт кликабельную ссылку с hover-подсказкой.
#[must_use]
pub fn clickable_url(label_legacy: &str, url: &str, hover_legacy: Option<&str>) -> TextComponent {
    let mut comp = legacy(label_legacy).click_open_url(url);
    if let Some(hover) = hover_legacy {
        comp = comp.hover_show_text(legacy(hover));
    }
    comp
}

/// Создаёт кликабельную кнопку команды (выполнить сразу или подставить в чат).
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

/// Форматирует большие числа компактно: `999`, `1.5K`, `1.25M`, `2.50B`.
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
            let scaled = (value as f64) / (div as f64);
            let s = format!("{scaled:.2}");
            let trimmed = s.trim_end_matches('0').trim_end_matches('.');
            return format!("{trimmed}{suffix}");
        }
    }
    value.to_string()
}

/// Форматирует размер в байтах: `512 B`, `1.5 KB`, `1.47 MB`, `2.00 GB`.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.2} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

/// Строит текстовый прогресс-бар фиксированной ширины (удобно для HUD и `lore`).
#[must_use]
pub fn progress_bar(
    current: f64,
    max: f64,
    width: usize,
    filled_seg: &str,
    empty_seg: &str,
) -> String {
    if width == 0 {
        return String::new();
    }
    let ratio = if max <= 0.0 || current.is_nan() || max.is_nan() {
        0.0
    } else {
        (current / max).clamp(0.0, 1.0)
    };
    let filled_count = ((ratio * (width as f64)).round() as usize).min(width);
    let empty_count = width - filled_count;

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

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}