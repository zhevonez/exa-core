use pumpkin_plugin_api::Context;
use pumpkin_plugin_api::permission::{
    Permission, PermissionChild, PermissionDefault, PermissionLevel,
};
use pumpkin_plugin_api::player::Player;

use crate::error::{ExaError, Result};

/// Формирует строго типизированный и корректный permission node `<plugin_name>:<node>`.
///
/// Пример: `node_for("ExaInv", "admin")` -> `"ExaInv:admin"`.
/// Если `node` уже начинается с `"<plugin_name>:"`, дублирования префикса не происходит.
#[must_use]
pub fn node_for(plugin_name: &str, node: &str) -> String {
    let trimmed = node.trim();
    if let Some(rest) = trimmed.strip_prefix(plugin_name)
        && rest.starts_with(':')
    {
        return trimmed.to_owned();
    }
    format!("{plugin_name}:{trimmed}")
}

/// Удобный строитель ноды права с привязкой к имени плагина.
#[derive(Debug, Clone)]
pub struct PermBuilder {
    full_node: String,
    description: String,
    default: PermissionDefault,
    children: Vec<PermissionChild>,
}

impl PermBuilder {
    #[must_use]
    pub fn new(plugin_name: &str, node: &str) -> Self {
        Self {
            full_node: node_for(plugin_name, node),
            description: String::new(),
            default: PermissionDefault::Deny,
            children: Vec::new(),
        }
    }

    #[must_use]
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = desc.into();
        self
    }

    #[must_use]
    pub const fn default_allow(mut self) -> Self {
        self.default = PermissionDefault::Allow;
        self
    }

    #[must_use]
    pub const fn default_deny(mut self) -> Self {
        self.default = PermissionDefault::Deny;
        self
    }

    #[must_use]
    pub const fn default_op(mut self, level: PermissionLevel) -> Self {
        self.default = PermissionDefault::Op(level);
        self
    }

    /// Добавляет дочернее право (если оно без префикса плагина — префикс добавляется автоматически).
    #[must_use]
    pub fn child(mut self, plugin_name: &str, child_node: &str, value: bool) -> Self {
        self.children.push(PermissionChild {
            node: node_for(plugin_name, child_node),
            value,
        });
        self
    }

    /// Добавляет произвольное дочернее право как есть (например, из другого пространства имён).
    #[must_use]
    pub fn raw_child(mut self, full_node: impl Into<String>, value: bool) -> Self {
        self.children.push(PermissionChild {
            node: full_node.into(),
            value,
        });
        self
    }

    #[must_use]
    pub fn node(&self) -> &str {
        &self.full_node
    }

    #[must_use]
    pub fn build(self) -> Permission {
        Permission {
            node: self.full_node,
            description: self.description,
            default: self.default,
            children: self.children,
        }
    }
}

/// Реестр прав конкретного плагина (`<PluginMetadata.name>:<node>`).
#[derive(Debug, Clone, Copy)]
pub struct PermRegistry {
    plugin_name: &'static str,
}

impl PermRegistry {
    #[must_use]
    pub const fn new(plugin_name: &'static str) -> Self {
        Self { plugin_name }
    }

    #[must_use]
    pub const fn plugin_name(self) -> &'static str {
        self.plugin_name
    }

    /// Возвращает полную строку ноды `<plugin_name>:<node>`.
    #[must_use]
    pub fn node(self, short_node: &str) -> String {
        node_for(self.plugin_name, short_node)
    }

    /// Создаёт билдер ноды, привязанный к `self.plugin_name`.
    #[must_use]
    pub fn builder(self, short_node: &str) -> PermBuilder {
        PermBuilder::new(self.plugin_name, short_node)
    }

    /// Регистрирует одно право в `Context`.
    pub fn register(self, context: &Context, builder: PermBuilder) -> Result<String> {
        let perm = builder.build();
        let node = perm.node.clone();
        context.register_permission(&perm).map_err(ExaError::Host)?;
        Ok(node)
    }

    /// Регистрирует набор прав в `Context`.
    pub fn register_all(
        self,
        context: &Context,
        builders: impl IntoIterator<Item = PermBuilder>,
    ) -> Result<()> {
        for builder in builders {
            let _ = self.register(context, builder)?;
        }
        Ok(())
    }

    /// Асинхронная проверка права `<plugin_name>:<short_node>` у игрока.
    pub async fn has(self, player: &Player, short_node: &str) -> bool {
        player.has_permission(self.node(short_node)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_plugin_prefix_with_case() {
        assert_eq!(node_for("ExaInv", "admin"), "ExaInv:admin");
        assert_eq!(node_for("ExaInv", "ExaInv:admin"), "ExaInv:admin");
        assert_eq!(node_for("ExaInv", "exainv:admin"), "ExaInv:exainv:admin");
    }
}