use std::fmt;
use std::io;

/// Общий тип ошибок `exa-core`.
#[derive(Debug)]
pub enum ExaError {
    /// Ошибка ввода-вывода при работе с файловой системой.
    Io {
        path: String,
        source: io::Error,
    },
    /// Ошибка сериализации или десериализации JSON.
    Json {
        context: String,
        message: String,
    },
    /// Отсутствуют права песочницы (capability) Pumpkin.
    MissingCapability {
        capability: &'static str,
        operation: &'static str,
    },
    /// Ошибка, возвращённая хостом Pumpkin.
    Host(String),
}

impl fmt::Display for ExaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "I/O error at '{path}': {source}"),
            Self::Json { context, message } => write!(f, "JSON error ({context}): {message}"),
            Self::MissingCapability {
                capability,
                operation,
            } => write!(
                f,
                "missing capability '{capability}' required for {operation}"
            ),
            Self::Host(msg) => write!(f, "host error: {msg}"),
        }
    }
}

impl std::error::Error for ExaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { .. } | Self::MissingCapability { .. } | Self::Host(_) => None,
        }
    }
}

pub type Result<T> = core::result::Result<T, ExaError>;