use std::sync::{Arc, PoisonError, RwLock};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{ExaError, Result};
use crate::fs_safe::{PluginFs, SafeRead};
use crate::json_util::merge_missing_json;

/// Устойчивая обёртка для JSON-конфигурации плагина (`plugins/data/<PluginName>/config.json`).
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
            let mut user_value: Value = match serde_json::from_str(&raw) {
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
}