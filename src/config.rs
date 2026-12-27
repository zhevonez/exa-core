use std::sync::{Arc, PoisonError, RwLock};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{ExaError, Result};
use crate::fs_safe::{PluginFs, SafeRead, SafeWrite};
use crate::json_util::merge_missing_json;
pub use crate::json_util::{parse_jsonc, strip_jsonc};

/// Устойчивая обёртка для JSON/JSONC-конфигурации плагина (`plugins/data/<PluginName>/config.json`).
#[derive(Debug)]
pub struct JsonConfig<T> {
    fs: Arc<PluginFs>,
    file_name: String,
    state: RwLock<T>,
}

impl<T> JsonConfig<T>
where
    T: Default + Serialize + DeserializeOwned,
{
    #[must_use]
    pub fn load_default_file(fs: Arc<PluginFs>) -> Self {
        Self::load(fs, "config.json")
    }

    #[must_use]
    pub fn load(fs: Arc<PluginFs>, file_name: impl Into<String>) -> Self {
        let file_name = file_name.into();
        let loaded = match load_and_migrate::<T>(&fs, &file_name) {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::error!(
                    plugin = fs.plugin_name(),
                    file = %file_name,
                    error = %err,
                    "failed to load config; using in-memory defaults"
                );
                T::default()
            }
        };

        Self {
            fs,
            file_name,
            state: RwLock::new(loaded),
        }
    }

    pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        f(&guard)
    }

    #[must_use]
    pub fn snapshot(&self) -> T
    where
        T: Clone,
    {
        self.read(Clone::clone)
    }

    pub fn update_and_save<R>(&self, f: impl FnOnce(&mut T) -> R) -> Result<R> {
        let (result, serialized) = {
            let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
            let result = f(&mut guard);
            let json = serde_json::to_string_pretty(&*guard).map_err(|e| ExaError::Json {
                context: self.file_name.clone(),
                message: e.to_string(),
            })?;
            (result, json)
        };

        self.fs.write_string_atomic(&self.file_name, &serialized)?;
        Ok(result)
    }

    pub fn reload(&self) -> Result<()> {
        let fresh = load_and_migrate::<T>(&self.fs, &self.file_name)?;
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        *guard = fresh;
        Ok(())
    }
}

/// Успешно загруженный файл из директории конфигов (например, `menus/main.jsonc`).
#[derive(Debug, Clone)]
pub struct LoadedConfigFile<T> {
    /// Нормализованный идентификатор файла относительно корня папки без расширения
    /// (например, `"main"` или `"shops/armor"`).
    pub id: String,
    /// Относительный путь файла внутри `PluginFs` (с прямыми слэшами `/`).
    pub relative_path: String,
    /// Десериализованное значение конфигурации.
    pub value: T,
}

/// Ошибка загрузки конкретного файла при сканировании папки конфигов.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFileError {
    pub relative_path: String,
    pub message: String,
}

/// Итоговый отчёт загрузки директории JSON/JSONC-файлов.
///
/// Ошибка в одном файле не мешает загрузить все остальные корректные файлы.
#[derive(Debug, Clone)]
pub struct DirLoadReport<T> {
    pub loaded: Vec<LoadedConfigFile<T>>,
    pub errors: Vec<ConfigFileError>,
}

impl<T> Default for DirLoadReport<T> {
    fn default() -> Self {
        Self {
            loaded: Vec::new(),
            errors: Vec::new(),
        }
    }
}

impl<T> DirLoadReport<T> {
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }

    #[must_use]
    pub fn ok_count(&self) -> usize {
        self.loaded.len()
    }

    #[must_use]
    pub fn err_count(&self) -> usize {
        self.errors.len()
    }
}

/// Рекурсивно загружает все `.json` и `.jsonc` файлы из подкаталога `dir` внутри `PluginFs`.
///
/// Игнорирует служебные файлы (`*.tmp`, `*.broken`, скрытые файлы с префиксом `.`).
/// Каждый файл парсится изолированно через [`parse_jsonc`], чтобы синтаксическая ошибка
/// в одном файле не ломала загрузку остальных.
pub fn load_json_dir<T: DeserializeOwned>(fs: &PluginFs, dir: &str) -> Result<DirLoadReport<T>> {
    let files = fs.list_files_recursive(dir)?;
    let mut report = DirLoadReport::default();

    let dir_prefix = dir.trim_matches(['/', '\\']);

    for rel_path in files {
        let Some(file_name) = rel_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let ext_lower = rel_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if !matches!(ext_lower.as_deref(), Some("json" | "jsonc")) {
            continue;
        }

        let display_rel = normalize_rel_slashes(&rel_path);
        match fs.read_string(&rel_path) {
            Ok(SafeRead::Found(raw)) => match parse_jsonc::<T>(&raw) {
                Ok(value) => {
                    let id = derive_config_id(&display_rel, dir_prefix);
                    report.loaded.push(LoadedConfigFile {
                        id,
                        relative_path: display_rel,
                        value,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    tracing::warn!(
                        plugin = fs.plugin_name(),
                        file = %display_rel,
                        error = %msg,
                        "failed to parse JSON/JSONC file in config directory"
                    );
                    report.errors.push(ConfigFileError {
                        relative_path: display_rel,
                        message: msg,
                    });
                }
            },
            Ok(SafeRead::NotFound | SafeRead::PermissionDenied) => {}
            Err(err) => {
                report.errors.push(ConfigFileError {
                    relative_path: display_rel,
                    message: err.to_string(),
                });
            }
        }
    }

    Ok(report)
}

/// Записывает стартовый шаблон конфига `content` по пути `relative_path`, только если файл ещё не существует.
///
/// Возвращает `Ok(true)`, если файл был создан.
pub fn ensure_default_file(
    fs: &PluginFs,
    relative_path: &str,
    content: &str,
) -> Result<bool> {
    if fs.exists(relative_path) {
        return Ok(false);
    }
    Ok(matches!(
        fs.write_string_atomic(relative_path, content)?,
        SafeWrite::Written
    ))
}

fn normalize_rel_slashes(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn derive_config_id(rel_slashes: &str, dir_prefix: &str) -> String {
    let trimmed = if !dir_prefix.is_empty() {
        rel_slashes
            .strip_prefix(dir_prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(rel_slashes)
    } else {
        rel_slashes
    };
    let without_ext = trimmed
        .rsplit_once('.')
        .map_or(trimmed, |(stem, _)| stem);
    without_ext.to_ascii_lowercase()
}

fn load_and_migrate<T>(fs: &PluginFs, file_name: &str) -> Result<T>
where
    T: Default + Serialize + DeserializeOwned,
{
    let default_cfg = T::default();
    let default_value = serde_json::to_value(&default_cfg).map_err(|e| ExaError::Json {
        context: file_name.to_owned(),
        message: e.to_string(),
    })?;

    match fs.read_string(file_name)? {
        SafeRead::NotFound => {
            let pretty = serde_json::to_string_pretty(&default_value).map_err(|e| {
                ExaError::Json {
                    context: file_name.to_owned(),
                    message: e.to_string(),
                }
            })?;
            let _ = fs.write_string_atomic(file_name, &pretty);
            Ok(default_cfg)
        }
        SafeRead::PermissionDenied => Ok(default_cfg),
        SafeRead::Found(raw) => {
            let mut user_value: Value = match parse_jsonc(&raw) {
                Ok(v) => v,
                Err(e) => {
                    backup_broken_config(fs, file_name, &raw);
                    return Err(ExaError::Json {
                        context: file_name.to_owned(),
                        message: e.to_string(),
                    });
                }
            };

            let added_keys = merge_missing_json(&mut user_value, &default_value);
            let parsed: T = match serde_json::from_value(user_value.clone()) {
                Ok(v) => v,
                Err(e) => {
                    backup_broken_config(fs, file_name, &raw);
                    return Err(ExaError::Json {
                        context: file_name.to_owned(),
                        message: e.to_string(),
                    });
                }
            };

            if added_keys {
                let pretty =
                    serde_json::to_string_pretty(&user_value).map_err(|e| ExaError::Json {
                        context: file_name.to_owned(),
                        message: e.to_string(),
                    })?;
                let _ = fs.write_string_atomic(file_name, &pretty);
                tracing::info!(
                    plugin = fs.plugin_name(),
                    file = file_name,
                    "migrated config file with new default keys"
                );
            }

            Ok(parsed)
        }
    }
}

fn backup_broken_config(fs: &PluginFs, file_name: &str, raw: &str) {
    let backup_name = format!("{file_name}.broken");
    let _ = fs.write_string(&backup_name, raw);
    tracing::warn!(
        plugin = fs.plugin_name(),
        file = file_name,
        backup = %backup_name,
        "saved backup of invalid config file"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(default)]
    struct TestCfg {
        enabled: bool,
        nested: NestedCfg,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(default)]
    struct NestedCfg {
        limit: u32,
        tag: String,
    }

    impl Default for TestCfg {
        fn default() -> Self {
            Self {
                enabled: true,
                nested: NestedCfg::default(),
            }
        }
    }

    impl Default for NestedCfg {
        fn default() -> Self {
            Self {
                limit: 10,
                tag: "def".to_owned(),
            }
        }
    }

    #[test]
    fn migrates_missing_fields_and_preserves_custom_keys() {
        let dir = std::env::temp_dir().join(format!("exa_core_cfg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let _ = fs.write_string(
            "config.json",
            r#"{"enabled": false, "custom_admin_note": 42, "nested": {"limit": 99}}"#,
        );

        let cfg = JsonConfig::<TestCfg>::load_default_file(Arc::clone(&fs));
        assert!(!cfg.read(|c| c.enabled));
        assert_eq!(cfg.read(|c| c.nested.limit), 99);
        assert_eq!(cfg.read(|c| c.nested.tag.clone()), "def");

        if let Ok(SafeRead::Found(migrated)) = fs.read_string("config.json") {
            assert!(migrated.contains("custom_admin_note"));
            assert!(migrated.contains("\"tag\": \"def\""));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creates_broken_backup_on_malformed_json() {
        let dir = std::env::temp_dir().join(format!("exa_core_cfg_brk_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(PluginFs::new("Test", dir.clone()));

        let _ = fs.write_string("config.json", "{ broken json");
        let cfg = JsonConfig::<TestCfg>::load_default_file(Arc::clone(&fs));
        assert!(cfg.read(|c| c.enabled));
        assert!(fs.exists("config.json.broken"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_jsonc_directory_recursively_isolating_broken_files() {
        let dir = std::env::temp_dir().join(format!("exa_core_cfg_dir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = PluginFs::new("Test", dir.clone());

        assert_eq!(
            ensure_default_file(
                &fs,
                "menus/main.jsonc",
                "// Main menu\n{\"enabled\": true, \"nested\": {\"limit\": 5,},}",
            )
            .ok(),
            Some(true)
        );
        assert_eq!(
            ensure_default_file(&fs, "menus/main.jsonc", "{}").ok(),
            Some(false)
        );
        let _ = fs.write_string("menus/sub/shop.json", r#"{"enabled": false}"#);
        let _ = fs.write_string("menus/broken.jsonc", "{ invalid");
        let _ = fs.write_string("menus/ignored.txt", "hello");
        let _ = fs.write_string("menus/.hidden.json", "{}");

        let report = load_json_dir::<TestCfg>(&fs, "menus").expect("dir load");
        assert_eq!(report.ok_count(), 2);
        assert_eq!(report.err_count(), 1);
        assert!(!report.is_clean());

        let ids: Vec<&str> = report.loaded.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"main"));
        assert!(ids.contains(&"sub/shop"));
        assert_eq!(report.errors[0].relative_path, "menus/broken.jsonc");

        let _ = std::fs::remove_dir_all(&dir);
    }
}