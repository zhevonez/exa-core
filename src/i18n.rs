use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, PoisonError, RwLock};

use pumpkin_plugin_api::TextComponent;
use pumpkin_plugin_api::command::CommandSender;
use pumpkin_plugin_api::player::Player;
use serde_json::Value;

use crate::fs_safe::{PluginFs, SafeRead};
use crate::json_util::merge_missing_json;
use crate::storage::{DirtyStore, JsonFormat};
use crate::text::{ExaPrefix, legacy};
use crate::uuid::ExaUuid;

/// Нормализует код локали: `"ru-RU"` / `"EN_us"` -> `"ru_ru"` / `"en_us"`.
#[must_use]
pub fn normalize_locale(raw: &str) -> String {
    normalize_locale_cow(raw).into_owned()
}

/// Zero-allocation fast-path, если код локали уже в нижнем регистре и без `-`.
fn normalize_locale_cow(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    let needs_alloc = trimmed
        .bytes()
        .any(|b| b == b'-' || b.is_ascii_uppercase());
    if !needs_alloc {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(trimmed.replace('-', "_").to_ascii_lowercase())
    }
}

#[derive(Debug, Default)]
struct LocaleDict {
    strings: HashMap<String, String>,
    lists: HashMap<String, Vec<String>>,
}

/// Менеджер локализации плагина с поддержкой строк, списков строк (`lore`),
/// авто-миграции `lang/*.json` и цепочки фолбэков до `en_us`.
#[derive(Debug)]
pub struct I18n {
    fs: Arc<PluginFs>,
    embedded: Vec<(String, String)>,
    fallback_locale: String,
    default_locale: RwLock<String>,
    dictionaries: RwLock<HashMap<String, LocaleDict>>,
}

impl I18n {
    #[must_use]
    pub fn load(fs: Arc<PluginFs>, embedded: &[(&str, &str)], default_locale: &str) -> Arc<Self> {
        let embedded_owned: Vec<(String, String)> = embedded
            .iter()
            .map(|(code, raw)| (normalize_locale(code), (*raw).to_owned()))
            .collect();

        let fallback_locale = if embedded_owned.iter().any(|(c, _)| c == "en_us") {
            "en_us".to_owned()
        } else if let Some((first, _)) = embedded_owned.first() {
            first.clone()
        } else {
            "en_us".to_owned()
        };

        let instance = Arc::new(Self {
            fs,
            embedded: embedded_owned,
            fallback_locale,
            default_locale: RwLock::new(normalize_locale(default_locale)),
            dictionaries: RwLock::new(HashMap::new()),
        });

        instance.reload();
        instance
    }

    pub fn set_default_locale(&self, locale: &str) {
        let mut guard = self
            .default_locale
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = normalize_locale(locale);
    }

    #[must_use]
    pub fn default_locale(&self) -> String {
        self.default_locale
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn reload(&self) {
        let mut loaded: HashMap<String, LocaleDict> = HashMap::new();

        for (code, embedded_raw) in &self.embedded {
            match load_and_migrate_lang(&self.fs, code, embedded_raw) {
                Ok(dict) => {
                    loaded.insert(code.clone(), dict);
                }
                Err(err) => {
                    tracing::error!(
                        plugin = self.fs.plugin_name(),
                        locale = %code,
                        error = %err,
                        "failed to load locale file; using embedded fallback"
                    );
                    if let Ok(val) = serde_json::from_str::<Value>(embedded_raw) {
                        let mut dict = LocaleDict::default();
                        flatten_json("", &val, &mut dict);
                        loaded.insert(code.clone(), dict);
                    }
                }
            }
        }

        if let Ok(files) = self.fs.list_files_in("lang") {
            for path in files {
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let code = normalize_locale(stem);
                if loaded.contains_key(&code) {
                    continue;
                }
                let rel = format!("lang/{stem}.json");
                match self.fs.read_string(&rel) {
                    Ok(SafeRead::Found(raw)) => match serde_json::from_str::<Value>(&raw) {
                        Ok(val) => {
                            let mut dict = LocaleDict::default();
                            flatten_json("", &val, &mut dict);
                            loaded.insert(code, dict);
                        }
                        Err(err) => {
                            tracing::error!(
                                plugin = self.fs.plugin_name(),
                                file = %rel,
                                error = %err,
                                "failed to parse custom locale JSON"
                            );
                        }
                    },
                    Ok(SafeRead::NotFound | SafeRead::PermissionDenied) => {}
                    Err(err) => {
                        tracing::error!(
                            plugin = self.fs.plugin_name(),
                            file = %rel,
                            error = %err,
                            "failed to read custom locale file"
                        );
                    }
                }
            }
        }

        let mut guard = self
            .dictionaries
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = loaded;
    }

    #[must_use]
    pub fn available_locales(&self) -> Vec<String> {
        let guard = self
            .dictionaries
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let set: BTreeSet<&str> = guard.keys().map(String::as_str).collect();
        set.into_iter().map(str::to_owned).collect()
    }

    #[must_use]
    pub fn has_locale(&self, locale: &str) -> bool {
        let norm = normalize_locale_cow(locale);
        let guard = self
            .dictionaries
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        guard.contains_key(norm.as_ref())
    }

    /// Переводит строковый ключ (если в JSON массив — склеивает через `\n`).
    #[must_use]
    pub fn tr(&self, locale: &str, key: &str, args: &[(&str, &str)]) -> String {
        let norm = normalize_locale_cow(locale);
        let template = {
            let dicts = self
                .dictionaries
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let default_loc = self
                .default_locale
                .read()
                .unwrap_or_else(PoisonError::into_inner);

            dicts
                .get(norm.as_ref())
                .and_then(|d| d.get_joined(key))
                .or_else(|| dicts.get(default_loc.as_str()).and_then(|d| d.get_joined(key)))
                .or_else(|| dicts.get(&self.fallback_locale).and_then(|d| d.get_joined(key)))
        };

        let raw = template.unwrap_or_else(|| key.to_owned());
        format_placeholders(&raw, args)
    }

    /// Переводит массив строк (удобно для многострочного `lore` в GUI).
    /// Если в JSON лежит одиночная строка — разбивает её по `\n`.
    #[must_use]
    pub fn tr_list(&self, locale: &str, key: &str, args: &[(&str, &str)]) -> Vec<String> {
        let norm = normalize_locale_cow(locale);
        let lines = {
            let dicts = self
                .dictionaries
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let default_loc = self
                .default_locale
                .read()
                .unwrap_or_else(PoisonError::into_inner);

            dicts
                .get(norm.as_ref())
                .and_then(|d| d.get_lines(key))
                .or_else(|| dicts.get(default_loc.as_str()).and_then(|d| d.get_lines(key)))
                .or_else(|| dicts.get(&self.fallback_locale).and_then(|d| d.get_lines(key)))
        };

        match lines {
            Some(vec) => vec
                .into_iter()
                .map(|line| format_placeholders(&line, args))
                .collect(),
            None => vec![key.to_owned()],
        }
    }

    /// Переводит массив строк и сразу собирает `Vec<TextComponent>` с `&`-разметкой.
    #[must_use]
    pub fn tr_lore(&self, locale: &str, key: &str, args: &[(&str, &str)]) -> Vec<TextComponent> {
        self.tr_list(locale, key, args)
            .into_iter()
            .map(|line| legacy(&line))
            .collect()
    }

    #[must_use]
    pub fn tr_default(&self, key: &str, args: &[(&str, &str)]) -> String {
        let loc = self.default_locale();
        self.tr(&loc, key, args)
    }

    #[must_use]
    pub fn component(
        &self,
        locale: &str,
        key: &str,
        args: &[(&str, &str)],
        prefix: Option<&ExaPrefix>,
    ) -> TextComponent {
        let text = self.tr(locale, key, args);
        match prefix {
            Some(pfx) => pfx.legacy(&text),
            None => legacy(&text),
        }
    }

    /// Переводит сообщение для `CommandSender` (игрок с учётом `PlayerLocaleStore`, консоль — `default_locale`).
    #[must_use]
    pub fn tr_sender(
        &self,
        sender: &CommandSender,
        player_langs: Option<&PlayerLocaleStore>,
        key: &str,
        args: &[(&str, &str)],
    ) -> String {
        let locale = match (player_langs, sender.as_player()) {
            (Some(store), Some(player)) => store.resolve_for_player(&player),
            (None, Some(player)) => self.resolve_client_locale(&player),
            _ => self.default_locale(),
        };
        self.tr(&locale, key, args)
    }

    /// Собирает локализованный `TextComponent` для `CommandSender`.
    #[must_use]
    pub fn component_for_sender(
        &self,
        sender: &CommandSender,
        player_langs: Option<&PlayerLocaleStore>,
        key: &str,
        args: &[(&str, &str)],
        prefix: Option<&ExaPrefix>,
    ) -> TextComponent {
        let text = self.tr_sender(sender, player_langs, key, args);
        match prefix {
            Some(pfx) => pfx.legacy(&text),
            None => legacy(&text),
        }
    }

    /// Отправляет локализованное сообщение в `CommandSender`.
    pub fn send_sender(
        &self,
        sender: &CommandSender,
        player_langs: Option<&PlayerLocaleStore>,
        key: &str,
        args: &[(&str, &str)],
        prefix: Option<&ExaPrefix>,
    ) {
        let comp = self.component_for_sender(sender, player_langs, key, args, prefix);
        sender.send_message(comp);
    }

    #[must_use]
    pub fn resolve_client_locale(&self, player: &Player) -> String {
        let client_locale = normalize_locale(&player.get_locale());
        if self.has_locale(&client_locale) {
            return client_locale;
        }
        if let Some((lang_prefix, _)) = client_locale.split_once('_') {
            for avail in self.available_locales() {
                if avail == lang_prefix || avail.starts_with(&format!("{lang_prefix}_")) {
                    return avail;
                }
            }
        }
        self.default_locale()
    }
}

impl LocaleDict {
    fn get_joined(&self, key: &str) -> Option<String> {
        if let Some(s) = self.strings.get(key) {
            return Some(s.clone());
        }
        self.lists.get(key).map(|v| v.join("\n"))
    }

    fn get_lines(&self, key: &str) -> Option<Vec<String>> {
        if let Some(list) = self.lists.get(key) {
            return Some(list.clone());
        }
        self.strings
            .get(key)
            .map(|s| s.split('\n').map(str::to_owned).collect())
    }
}

/// Персональный выбор языка игроков (`"auto"` vs ручной выбор).
#[derive(Debug)]
pub struct PlayerLocaleStore {
    i18n: Arc<I18n>,
    store: Arc<DirtyStore<HashMap<ExaUuid, String>>>,
}

impl PlayerLocaleStore {
    #[must_use]
    pub fn load(fs: Arc<PluginFs>, i18n: Arc<I18n>) -> Arc<Self> {
        let store = DirtyStore::load(fs, "player_langs.json", JsonFormat::Pretty);
        Arc::new(Self { i18n, store })
    }

    #[must_use]
    pub fn store(&self) -> &Arc<DirtyStore<HashMap<ExaUuid, String>>> {
        &self.store
    }

    pub fn set_player_locale(&self, player_uuid: ExaUuid, locale: Option<&str>) {
        match locale.map(normalize_locale) {
            None => {
                self.store.mutate_if(|map| {
                    let removed = map.remove(&player_uuid).is_some();
                    ((), removed)
                });
            }
            Some(ref loc) if loc.is_empty() || loc == "auto" => {
                self.store.mutate_if(|map| {
                    let removed = map.remove(&player_uuid).is_some();
                    ((), removed)
                });
            }
            Some(loc) => {
                self.store.mutate_if(|map| {
                    let changed = map.get(&player_uuid).map(String::as_str) != Some(loc.as_str());
                    if changed {
                        map.insert(player_uuid, loc);
                    }
                    ((), changed)
                });
            }
        }
    }

    #[must_use]
    pub fn get_override(&self, player_uuid: ExaUuid) -> Option<String> {
        self.store.read(|map| map.get(&player_uuid).cloned())
    }

    #[must_use]
    pub fn resolve_for_player(&self, player: &Player) -> String {
        let uuid = ExaUuid::from_wit(player.get_id());
        if let Some(custom) = self.get_override(uuid) {
            return custom;
        }
        self.i18n.resolve_client_locale(player)
    }

    #[must_use]
    pub fn tr_player(&self, player: &Player, key: &str, args: &[(&str, &str)]) -> String {
        let locale = self.resolve_for_player(player);
        self.i18n.tr(&locale, key, args)
    }

    #[must_use]
    pub fn tr_player_list(&self, player: &Player, key: &str, args: &[(&str, &str)]) -> Vec<String> {
        let locale = self.resolve_for_player(player);
        self.i18n.tr_list(&locale, key, args)
    }

    #[must_use]
    pub fn component_for_player(
        &self,
        player: &Player,
        key: &str,
        args: &[(&str, &str)],
        prefix: Option<&ExaPrefix>,
    ) -> TextComponent {
        let locale = self.resolve_for_player(player);
        self.i18n.component(&locale, key, args, prefix)
    }

    pub fn send_player(
        &self,
        player: &Player,
        key: &str,
        args: &[(&str, &str)],
        prefix: Option<&ExaPrefix>,
    ) {
        let comp = self.component_for_player(player, key, args, prefix);
        player.send_system_message(comp, false);
    }

    pub fn flush_on_unload(&self) {
        self.store.flush_on_unload();
    }
}

fn load_and_migrate_lang(
    fs: &PluginFs,
    code: &str,
    embedded_raw: &str,
) -> crate::error::Result<LocaleDict> {
    let default_val: Value =
        serde_json::from_str(embedded_raw).map_err(|e| crate::error::ExaError::Json {
            context: format!("embedded lang/{code}.json"),
            message: e.to_string(),
        })?;

    let rel_path = format!("lang/{code}.json");
    let final_val = match fs.read_string(&rel_path)? {
        SafeRead::NotFound => {
            if let Ok(pretty) = serde_json::to_string_pretty(&default_val) {
                let _ = fs.write_string(&rel_path, &pretty);
            }
            default_val
        }
        SafeRead::PermissionDenied => default_val,
        SafeRead::Found(disk_raw) => {
            let mut disk_val: Value =
                serde_json::from_str(&disk_raw).map_err(|e| crate::error::ExaError::Json {
                    context: rel_path.clone(),
                    message: e.to_string(),
                })?;

            if merge_missing_json(&mut disk_val, &default_val) {
                if let Ok(pretty) = serde_json::to_string_pretty(&disk_val) {
                    let _ = fs.write_string(&rel_path, &pretty);
                }
                tracing::info!(
                    plugin = fs.plugin_name(),
                    file = %rel_path,
                    "migrated locale file with new keys"
                );
            }
            disk_val
        }
    };

    let mut dict = LocaleDict::default();
    flatten_json("", &final_val, &mut dict);
    Ok(dict)
}

fn flatten_json(prefix: &str, val: &Value, out: &mut LocaleDict) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let next_key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_json(&next_key, v, out);
            }
        }
        Value::String(s) => {
            if !prefix.is_empty() {
                out.strings.insert(prefix.to_owned(), s.clone());
            }
        }
        Value::Array(arr) => {
            if !prefix.is_empty() {
                let mut lines = Vec::with_capacity(arr.len());
                for item in arr {
                    match item {
                        Value::String(s) => lines.push(s.clone()),
                        Value::Number(n) => lines.push(n.to_string()),
                        Value::Bool(b) => lines.push(b.to_string()),
                        _ => {}
                    }
                }
                out.lists.insert(prefix.to_owned(), lines);
            }
        }
        Value::Number(n) => {
            if !prefix.is_empty() {
                out.strings.insert(prefix.to_owned(), n.to_string());
            }
        }
        Value::Bool(b) => {
            if !prefix.is_empty() {
                out.strings.insert(prefix.to_owned(), b.to_string());
            }
        }
        Value::Null => {}
    }
}

fn format_placeholders(template: &str, args: &[(&str, &str)]) -> String {
    if args.is_empty() || !template.contains('{') {
        return template.to_owned();
    }

    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;

    while let Some(open_idx) = rest.find('{') {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 1..];

        if let Some(close_idx) = after_open.find('}') {
            let key = &after_open[..close_idx];
            if let Some((_, val)) = args.iter().find(|(k, _)| *k == key) {
                out.push_str(val);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &after_open[close_idx + 1..];
        } else {
            out.push('{');
            rest = after_open;
            break;
        }
    }

    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_locales() {
        assert_eq!(normalize_locale(" ru-RU "), "ru_ru");
        assert_eq!(normalize_locale("EN_US"), "en_us");
    }

    #[test]
    fn placeholders_are_single_pass() {
        let res = format_placeholders("Hi {a}, {b}!", &[("a", "{b}"), ("b", "Bob")]);
        assert_eq!(res, "Hi {b}, Bob!");
    }

    #[test]
    fn i18n_supports_arrays_and_fallback() {
        let dir = std::env::temp_dir().join(format!("exa_core_i18n_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let en = r#"{"gui": {"lore": ["Line 1: {val}", "Line 2"]}, "only_en": "English"}"#;
        let ru = r#"{"gui": {"lore": ["Строка 1: {val}", "Строка 2"]}}"#;

        let i18n = I18n::load(fs, &[("en_us", en), ("ru_ru", ru)], "en_us");
        assert_eq!(
            i18n.tr_list("ru_ru", "gui.lore", &[("val", "42")]),
            vec!["Строка 1: 42", "Строка 2"]
        );
        assert_eq!(i18n.tr("ru_ru", "only_en", &[]), "English");

        let _ = std::fs::remove_dir_all(&dir);
    }
}