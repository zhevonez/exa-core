use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use pumpkin_plugin_api::Context;
use pumpkin_plugin_api::permissions::{FS_READ_DATA, FS_WRITE_DATA};

use crate::error::{ExaError, Result};

/// Результат чтения UTF-8 файла с учётом песочницы capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeRead {
    Found(String),
    NotFound,
    PermissionDenied,
}

/// Результат бинарного чтения файла с учётом песочницы capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeReadBytes {
    Found(Vec<u8>),
    NotFound,
    PermissionDenied,
}

/// Результат записи/удаления файла с учётом песочницы capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeWrite {
    Written,
    PermissionDenied,
}

/// Безопасная обёртка над `plugins/data/<PluginName>` с graceful fallback.
#[derive(Debug)]
pub struct PluginFs {
    plugin_name: &'static str,
    data_dir: PathBuf,
    warned_read: AtomicBool,
    warned_write: AtomicBool,
}

impl PluginFs {
    #[must_use]
    pub fn from_context(plugin_name: &'static str, context: &Context) -> Self {
        Self::new(plugin_name, PathBuf::from(context.get_data_folder()))
    }

    #[must_use]
    pub fn new(plugin_name: &'static str, data_dir: PathBuf) -> Self {
        Self {
            plugin_name,
            data_dir,
            warned_read: AtomicBool::new(false),
            warned_write: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub const fn plugin_name(&self) -> &'static str {
        self.plugin_name
    }

    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    #[must_use]
    pub fn resolve(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.data_dir.join(relative)
    }

    /// Проверяет наличие файла/каталога (при ошибке прав возвращает `false`).
    #[must_use]
    pub fn exists(&self, relative: impl AsRef<Path>) -> bool {
        let path = self.resolve(relative);
        match path.try_exists() {
            Ok(yes) => yes,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&path);
                false
            }
            Err(_) => false,
        }
    }

    /// Читает UTF-8 файл относительно папки данных плагина.
    pub fn read_string(&self, relative: impl AsRef<Path>) -> Result<SafeRead> {
        let path = self.resolve(relative);
        match fs::read_to_string(&path) {
            Ok(content) => Ok(SafeRead::Found(content)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SafeRead::NotFound),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&path);
                Ok(SafeRead::PermissionDenied)
            }
            Err(source) => Err(ExaError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Читает бинарный файл относительно папки данных плагина.
    pub fn read_bytes(&self, relative: impl AsRef<Path>) -> Result<SafeReadBytes> {
        let path = self.resolve(relative);
        match fs::read(&path) {
            Ok(bytes) => Ok(SafeReadBytes::Found(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SafeReadBytes::NotFound),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&path);
                Ok(SafeReadBytes::PermissionDenied)
            }
            Err(source) => Err(ExaError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Открывает файл на потоковое чтение (для `BufReader`).
    /// При отсутствии файла или прав `fs.read.data` возвращает `Ok(None)`.
    pub fn open_read(&self, relative: impl AsRef<Path>) -> Result<Option<File>> {
        let path = self.resolve(relative);
        match File::open(&path) {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&path);
                Ok(None)
            }
            Err(source) => Err(ExaError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Записывает UTF-8 файл относительно папки данных плагина.
    pub fn write_string(&self, relative: impl AsRef<Path>, content: &str) -> Result<SafeWrite> {
        self.write_bytes(relative, content.as_bytes())
    }

    /// Записывает бинарный файл относительно папки данных плагина.
    pub fn write_bytes(&self, relative: impl AsRef<Path>, data: &[u8]) -> Result<SafeWrite> {
        let path = self.resolve(relative);
        if let Some(denied) = self.ensure_parent_dir(&path)? {
            return Ok(denied);
        }

        match fs::write(&path, data) {
            Ok(()) => Ok(SafeWrite::Written),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_write(&path);
                Ok(SafeWrite::PermissionDenied)
            }
            Err(source) => Err(ExaError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Атомарно записывает UTF-8 файл (через временный `*.tmp` + `rename`,
    /// с автоматическим fallback на прямую запись, если WASI не поддерживает `rename`).
    pub fn write_string_atomic(
        &self,
        relative: impl AsRef<Path>,
        content: &str,
    ) -> Result<SafeWrite> {
        self.write_bytes_atomic(relative, content.as_bytes())
    }

    /// Атомарно записывает бинарный файл через `*.tmp` + `rename`.
    pub fn write_bytes_atomic(
        &self,
        relative: impl AsRef<Path>,
        data: &[u8],
    ) -> Result<SafeWrite> {
        let rel = relative.as_ref();
        let path = self.resolve(rel);
        if let Some(denied) = self.ensure_parent_dir(&path)? {
            return Ok(denied);
        }

        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);

        match fs::write(&tmp_path, data) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_write(&path);
                return Ok(SafeWrite::PermissionDenied);
            }
            Err(source) => {
                return Err(ExaError::Io {
                    path: tmp_path.display().to_string(),
                    source,
                });
            }
        }

        match fs::rename(&tmp_path, &path) {
            Ok(()) => Ok(SafeWrite::Written),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                let _ = fs::remove_file(&tmp_path);
                self.warn_once_write(&path);
                Ok(SafeWrite::PermissionDenied)
            }
            Err(_) => {
                // Fallback на случай, если конкретная реализация WASI не даёт rename поверх существующего файла
                let _ = fs::remove_file(&tmp_path);
                self.write_bytes(rel, data)
            }
        }
    }

    /// Дописывает сырые байты в конец файла (удобно для бинарного WAL и журналов).
    pub fn append_bytes(&self, relative: impl AsRef<Path>, data: &[u8]) -> Result<SafeWrite> {
        let path = self.resolve(relative);
        if let Some(denied) = self.ensure_parent_dir(&path)? {
            return Ok(denied);
        }

        let mut file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_write(&path);
                return Ok(SafeWrite::PermissionDenied);
            }
            Err(source) => {
                return Err(ExaError::Io {
                    path: path.display().to_string(),
                    source,
                });
            }
        };

        if let Err(err) = file.write_all(data) {
            if err.kind() == io::ErrorKind::PermissionDenied {
                self.warn_once_write(&path);
                return Ok(SafeWrite::PermissionDenied);
            }
            return Err(ExaError::Io {
                path: path.display().to_string(),
                source: err,
            });
        }

        Ok(SafeWrite::Written)
    }

    /// Дописывает строку в конец файла (без автоматического перевода строки).
    pub fn append_str(&self, relative: impl AsRef<Path>, content: &str) -> Result<SafeWrite> {
        self.append_bytes(relative, content.as_bytes())
    }

    /// Дописывает строку в конец файла с переводом строки `\n` (удобно для NDJSON-логов).
    pub fn append_line(&self, relative: impl AsRef<Path>, line: &str) -> Result<SafeWrite> {
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        self.append_str(relative, &buf)
    }

    /// Возвращает размер файла в байтах (или `Ok(None)`, если файла нет / нет прав `fs.read.data`).
    pub fn file_size(&self, relative: impl AsRef<Path>) -> Result<Option<u64>> {
        let path = self.resolve(relative);
        match fs::metadata(&path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&path);
                Ok(None)
            }
            Err(source) => Err(ExaError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Переименовывает/перемещает файл внутри песочницы.
    /// Возвращает `Ok(false)`, если исходный файл отсутствует или отказано в правах.
    pub fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<bool> {
        let src = self.resolve(from);
        let dst = self.resolve(to);
        if let Some(SafeWrite::PermissionDenied) = self.ensure_parent_dir(&dst)? {
            return Ok(false);
        }
        match fs::rename(&src, &dst) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_write(&dst);
                Ok(false)
            }
            Err(source) => Err(ExaError::Io {
                path: src.display().to_string(),
                source,
            }),
        }
    }

    /// Удаляет файл. Возвращает `Ok(true)`, если файл существовал и удалён.
    pub fn remove_file(&self, relative: impl AsRef<Path>) -> Result<bool> {
        let path = self.resolve(relative);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_write(&path);
                Ok(false)
            }
            Err(source) => Err(ExaError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Возвращает список файлов внутри подкаталога `relative`.
    pub fn list_files_in(&self, relative: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
        let dir = self.resolve(relative);
        let entries = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&dir);
                return Ok(Vec::new());
            }
            Err(source) => {
                return Err(ExaError::Io {
                    path: dir.display().to_string(),
                    source,
                });
            }
        };

        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| ExaError::Io {
                path: dir.display().to_string(),
                source,
            })?;
            let path = entry.path();
            if path.is_file() {
                files.push(path);
            }
        }
        Ok(files)
    }

    /// Возвращает список подкаталогов внутри каталога `relative`.
    pub fn list_dirs_in(&self, relative: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
        let dir = self.resolve(relative);
        let entries = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(&dir);
                return Ok(Vec::new());
            }
            Err(source) => {
                return Err(ExaError::Io {
                    path: dir.display().to_string(),
                    source,
                });
            }
        };

        let mut dirs = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| ExaError::Io {
                path: dir.display().to_string(),
                source,
            })?;
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            }
        }
        Ok(dirs)
    }

    /// Рекурсивно возвращает отсортированный список относительных путей файлов
    /// внутри подкаталога `relative` (относительно `data_dir`).
    ///
    /// Глубина рекурсии ограничена (до 32 уровней) для защиты от циклических симлинков.
    /// При отсутствии каталога или отказе прав `fs.read.data` возвращает пустой список.
    pub fn list_files_recursive(&self, relative: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
        let rel_root = relative.as_ref();
        let abs_root = self.resolve(rel_root);
        let mut out = Vec::new();
        self.walk_files_recursive(&abs_root, rel_root, 0, &mut out)?;
        out.sort();
        Ok(out)
    }

    fn walk_files_recursive(
        &self,
        abs_dir: &Path,
        rel_dir: &Path,
        depth: usize,
        out: &mut Vec<PathBuf>,
    ) -> Result<()> {
        const MAX_DEPTH: usize = 32;
        if depth > MAX_DEPTH {
            return Ok(());
        }
        let entries = match fs::read_dir(abs_dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                self.warn_once_read(abs_dir);
                return Ok(());
            }
            Err(source) => {
                return Err(ExaError::Io {
                    path: abs_dir.display().to_string(),
                    source,
                });
            }
        };

        for entry in entries {
            let entry = entry.map_err(|source| ExaError::Io {
                path: abs_dir.display().to_string(),
                source,
            })?;
            let path = entry.path();
            let file_name = entry.file_name();
            let next_rel = rel_dir.join(file_name);
            if path.is_dir() {
                self.walk_files_recursive(&path, &next_rel, depth + 1, out)?;
            } else if path.is_file() {
                out.push(next_rel);
            }
        }
        Ok(())
    }

    fn ensure_parent_dir(&self, path: &Path) -> Result<Option<SafeWrite>> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            if err.kind() == io::ErrorKind::PermissionDenied {
                self.warn_once_write(path);
                return Ok(Some(SafeWrite::PermissionDenied));
            }
            return Err(ExaError::Io {
                path: parent.display().to_string(),
                source: err,
            });
        }
        Ok(None)
    }

    fn warn_once_read(&self, path: &Path) {
        if !self.warned_read.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                plugin = self.plugin_name,
                capability = FS_READ_DATA,
                path = %path.display(),
                "filesystem read denied by sandbox; falling back to in-memory defaults"
            );
        }
    }

    fn warn_once_write(&self, path: &Path) {
        if !self.warned_write.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                plugin = self.plugin_name,
                capability = FS_WRITE_DATA,
                path = %path.display(),
                "filesystem write denied by sandbox; changes will stay in memory only"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_fs(tag: &str) -> PluginFs {
        let dir = std::env::temp_dir().join(format!("exa_core_fs_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        PluginFs::new("Test", dir)
    }

    #[test]
    fn read_write_append_remove_roundtrip() {
        let fs = temp_fs("roundtrip");
        assert!(!fs.exists("sub/test.txt"));

        assert_eq!(fs.write_string("sub/test.txt", "a\n").ok(), Some(SafeWrite::Written));
        assert_eq!(fs.append_line("sub/test.txt", "b").ok(), Some(SafeWrite::Written));
        assert!(fs.exists("sub/test.txt"));

        assert_eq!(
            fs.read_string("sub/test.txt").ok(),
            Some(SafeRead::Found("a\nb\n".to_owned()))
        );

        assert_eq!(fs.write_bytes("bin.dat", &[1, 2, 3]).ok(), Some(SafeWrite::Written));
        assert_eq!(
            fs.read_bytes("bin.dat").ok(),
            Some(SafeReadBytes::Found(vec![1, 2, 3]))
        );

        assert_eq!(
            fs.write_string_atomic("sub/atomic.json", "{\"v\":1}").ok(),
            Some(SafeWrite::Written)
        );
        assert_eq!(
            fs.write_string_atomic("sub/atomic.json", "{\"v\":2}").ok(),
            Some(SafeWrite::Written)
        );
        assert_eq!(
            fs.read_string("sub/atomic.json").ok(),
            Some(SafeRead::Found("{\"v\":2}".to_owned()))
        );
        assert!(!fs.exists("sub/atomic.json.tmp"));

        assert_eq!(fs.remove_file("sub/test.txt").ok(), Some(true));
        assert!(!fs.exists("sub/test.txt"));
        let _ = fs::remove_dir_all(fs.data_dir());
    }
}