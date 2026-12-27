use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{LocalBoxFuture, Server};
use serde::{Deserialize, Serialize};

use crate::ipc_bus::{ExaIpcRouter, IpcErrorCode, IpcRequest, IpcResult, call_typed};
use crate::uuid::ExaUuid;

/// Стандартная IPC v2 операция батч-разрешения плейсхолдеров между плагинами `Exa*`.
pub const PLACEHOLDER_RESOLVE_OP: &str = "exa.placeholders.resolve";

/// Дефолтное время бэкоффа при недоступности удалённого плагина по IPC (чтобы не спамить пустыми вызовами).
const DEFAULT_UNAVAILABLE_BACKOFF: Duration = Duration::from_secs(30);

/// Батч-запрос плейсхолдеров по `exa-core` IPC v2 (`exa.placeholders.resolve`).
///
/// Вызывающий плагин (например, `ExaMenus`) собирает все уникальные `%key%`
/// для одного экрана/игрока и отправляет их за **один** IPC-вызов.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceholderBatchReq {
    pub player: Option<ExaUuid>,
    #[serde(default)]
    pub player_name: Option<String>,
    pub keys: Vec<String>,
}

/// Ответ на батч-запрос плейсхолдеров: словарь `key -> resolved_value` (только распознанные ключи).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceholderBatchResp {
    pub values: HashMap<String, String>,
}

impl IpcRequest for PlaceholderBatchReq {
    const OP: &'static str = PLACEHOLDER_RESOLVE_OP;
    type Response = PlaceholderBatchResp;
}

/// Регистрирует обработчик [`PLACEHOLDER_RESOLVE_OP`] в [`ExaIpcRouter`] плагина.
///
/// Пример на стороне `ExaEconomy`:
/// ```ignore
/// register_placeholder_endpoint(&router, |sender, req| async move {
///     let mut values = HashMap::new();
///     // ...
///     Ok(PlaceholderBatchResp { values })
/// });
/// ```
pub fn register_placeholder_endpoint<F, Fut>(router: &ExaIpcRouter, handler: F)
where
    F: Fn(String, PlaceholderBatchReq) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = IpcResult<PlaceholderBatchResp>> + 'static,
{
    router.register_typed::<PlaceholderBatchReq, F, Fut>(handler);
}

/// Контекст одного кадра разрешения плейсхолдеров.
pub struct PlaceholderContext<'a> {
    pub player_uuid: Option<ExaUuid>,
    pub player_name: Option<&'a str>,
    pub player: Option<&'a Player>,
    pub server: Option<&'a Server>,
    pub locals: &'a HashMap<String, String>,
}

impl<'a> PlaceholderContext<'a> {
    /// Создаёт контекст для конкретного онлайн-игрока.
    #[must_use]
    pub fn for_player(
        player: &'a Player,
        server: &'a Server,
        locals: &'a HashMap<String, String>,
    ) -> Self {
        Self {
            player_uuid: Some(ExaUuid::from_wit(player.get_id())),
            player_name: None,
            player: Some(player),
            server: Some(server),
            locals,
        }
    }

    /// Создаёт контекст только с серверным состоянием (без игрока).
    #[must_use]
    pub const fn server_only(
        server: &'a Server,
        locals: &'a HashMap<String, String>,
    ) -> Self {
        Self {
            player_uuid: None,
            player_name: None,
            player: None,
            server: Some(server),
            locals,
        }
    }

    /// Создаёт минимальный контекст без хост-объектов (удобно для тестов и оффлайн-рендера).
    #[must_use]
    pub const fn detached(
        player_uuid: Option<ExaUuid>,
        player_name: Option<&'a str>,
        locals: &'a HashMap<String, String>,
    ) -> Self {
        Self {
            player_uuid,
            player_name,
            player: None,
            server: None,
            locals,
        }
    }

    #[must_use]
    pub fn resolved_player_uuid(&self) -> Option<ExaUuid> {
        self.player_uuid
            .or_else(|| self.player.map(|p| ExaUuid::from_wit(p.get_id())))
    }

    #[must_use]
    pub fn resolved_player_name(&self) -> Option<String> {
        if let Some(name) = self.player_name {
            return Some(name.to_owned());
        }
        self.player.map(Player::get_name)
    }
}

/// Готовый консистентный снимок разрешённых значений для синхронного рендера
/// заголовка, кнопок, лора и условий одного GUI-экрана.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaceholderSnapshot {
    values: HashMap<String, String>,
}

impl PlaceholderSnapshot {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn from_map(values: HashMap<String, String>) -> Self {
        Self { values }
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    #[must_use]
    pub const fn values(&self) -> &HashMap<String, String> {
        &self.values
    }

    #[must_use]
    pub fn apply(&self, text: &str) -> String {
        apply_placeholders(text, &self.values)
    }

    #[must_use]
    pub fn apply_vec(&self, lines: &[String]) -> Vec<String> {
        lines.iter().map(|line| self.apply(line)).collect()
    }
}

/// Расширяемый провайдер плейсхолдеров.
///
/// Используется как для встроенного `Exa` IPC v2 протокола (`ExaIpcPlaceholderProvider`),
/// так и для подключения внешних хабов вроде `PumpkinPIE` и `dPlaceholder`
/// в качестве fallback-провайдеров без изменения кода движка.
pub trait PlaceholderProvider: Send + Sync + 'static {
    /// Человекочитаемое имя провайдера (для логов и диагностики).
    fn name(&self) -> &str;

    /// Быстрый синхронный фильтр: может ли этот провайдер обслужить ключ `key`.
    fn matches(&self, key: &str) -> bool {
        !key.is_empty()
    }

    /// Асинхронно разрешает батч ключей для одного контекста.
    fn resolve_batch<'a>(
        &'a self,
        ctx: &'a PlaceholderContext<'a>,
        keys: &'a [String],
    ) -> LocalBoxFuture<'a, HashMap<String, String>>;
}

/// Провайдер по умолчанию: запрашивает плейсхолдеры у целевого `Exa*` плагина
/// одним бинарным батч-вызовом `exa.placeholders.resolve` по IPC v2.
///
/// Содержит встроенный circuit-breaker: если целевой плагин не установлен или не поддерживает
/// операцию, провайдер кэширует статус на 30 секунд и не тратит время на повторные IPC-сбои.
pub struct ExaIpcPlaceholderProvider {
    target_plugin: String,
    prefixes: Vec<String>,
    backoff: Duration,
    unavailable_until: Mutex<Option<Instant>>,
}

impl ExaIpcPlaceholderProvider {
    /// Создаёт провайдер для целевого плагина `target_plugin` (например, `"ExaEconomy"`).
    ///
    /// Если `prefixes` не пуст (например, `vec!["eco_".into()]`), в IPC отправляются только
    /// ключи, начинающиеся с одного из указанных префиксов. Пустой список = catch-all.
    #[must_use]
    pub fn new(target_plugin: impl Into<String>, prefixes: Vec<String>) -> Self {
        Self {
            target_plugin: target_plugin.into(),
            prefixes: prefixes
                .into_iter()
                .map(|p| p.to_ascii_lowercase())
                .collect(),
            backoff: DEFAULT_UNAVAILABLE_BACKOFF,
            unavailable_until: Mutex::new(None),
        }
    }

    #[must_use]
    pub const fn with_backoff(mut self, backoff: Duration) -> Self {
        self.backoff = backoff;
        self
    }

    /// Сбрасывает кэш недоступности (например, при `/reload`).
    pub fn reset_availability(&self) {
        let mut guard = self
            .unavailable_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    fn is_in_backoff(&self) -> bool {
        let guard = self
            .unavailable_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.is_some_and(|until| Instant::now() < until)
    }

    fn mark_unavailable(&self) {
        let mut guard = self
            .unavailable_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(Instant::now() + self.backoff);
    }
}

impl PlaceholderProvider for ExaIpcPlaceholderProvider {
    fn name(&self) -> &str {
        &self.target_plugin
    }

    fn matches(&self, key: &str) -> bool {
        if self.is_in_backoff() {
            return false;
        }
        if self.prefixes.is_empty() {
            return true;
        }
        let lower = key.to_ascii_lowercase();
        self.prefixes.iter().any(|pfx| lower.starts_with(pfx))
    }

    fn resolve_batch<'a>(
        &'a self,
        ctx: &'a PlaceholderContext<'a>,
        keys: &'a [String],
    ) -> LocalBoxFuture<'a, HashMap<String, String>> {
        Box::pin(async move {
            if keys.is_empty() || self.is_in_backoff() {
                return HashMap::new();
            }

            let req = PlaceholderBatchReq {
                player: ctx.resolved_player_uuid(),
                player_name: ctx.resolved_player_name(),
                keys: keys.to_vec(),
            };

            match call_typed::<PlaceholderBatchReq>(&self.target_plugin, &req).await {
                Ok(resp) => resp.values,
                Err(err) => {
                    if matches!(
                        err.code,
                        IpcErrorCode::TransportFailed | IpcErrorCode::UnknownOp
                    ) {
                        self.mark_unavailable();
                    }
                    tracing::debug!(
                        target = %self.target_plugin,
                        code = %err.code,
                        error = %err.message,
                        "placeholder IPC batch call failed"
                    );
                    HashMap::new()
                }
            }
        })
    }
}

/// Центральный оркестратор плейсхолдеров с многоуровневым приоритетом:
///
/// 1. `ctx.locals` (аргументы меню `%arg_*%`, `%input%`, `%cooldown%` и т.д.);
/// 2. Встроенные переменные игрока и сервера (`%player_*%`, `%server_online%`) — 0 IPC;
/// 3. Основные провайдеры `Exa` IPC v2 (по умолчанию — один бинарный батч-вызов на плагин);
/// 4. Внешние fallback-провайдеры (адаптеры для `PumpkinPIE`, `dPlaceholder` и др.) —
///    вызываются только для ещё не разрешённых ключей.
#[derive(Default)]
pub struct PlaceholderEngine {
    exa_providers: RwLock<Vec<Arc<dyn PlaceholderProvider>>>,
    external_providers: RwLock<Vec<Arc<dyn PlaceholderProvider>>>,
}

impl PlaceholderEngine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Создаёт движок с преднастроенными `Exa*` IPC-провайдерами по умолчанию (`ExaEconomy` -> `eco_`).
    #[must_use]
    pub fn with_default_exa_plugins() -> Self {
        let engine = Self::new();
        engine.register_exa_ipc("ExaEconomy", vec!["eco_".to_owned()]);
        engine
    }

    /// Добавляет `Exa*` IPC v2 провайдер в основной (приоритетный) уровень.
    pub fn register_exa_ipc(&self, target_plugin: impl Into<String>, prefixes: Vec<String>) {
        self.register_provider(Arc::new(ExaIpcPlaceholderProvider::new(
            target_plugin,
            prefixes,
        )));
    }

    /// Добавляет пользовательский провайдер в основной уровень (до внешних хабов).
    pub fn register_provider(&self, provider: Arc<dyn PlaceholderProvider>) {
        let mut list = self
            .exa_providers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        list.push(provider);
    }

    /// Добавляет внешний fallback-провайдер (например, адаптер `PumpkinPIE` или `dPlaceholder`).
    ///
    /// Вызывается только для ключей, не закрытых локальными, встроенными и `Exa*` провайдерами.
    pub fn register_external_provider(&self, provider: Arc<dyn PlaceholderProvider>) {
        let mut list = self
            .external_providers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        list.push(provider);
    }

    /// Батч-разрешает заданный список ключей за минимальное число IPC-вызовов.
    pub async fn resolve_keys(
        &self,
        ctx: &PlaceholderContext<'_>,
        keys: &[String],
    ) -> PlaceholderSnapshot {
        let mut resolved: HashMap<String, String> = HashMap::with_capacity(keys.len());
        let mut unresolved: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::with_capacity(keys.len());

        // 1. Локальные переменные и встроенные переменные игрока/сервера (синхронно, 0 IPC).
        for key in keys {
            if !seen.insert(key.as_str()) {
                continue;
            }
            if let Some(val) = ctx.locals.get(key) {
                resolved.insert(key.clone(), val.clone());
                continue;
            }
            if let Some(val) = resolve_builtin_placeholder(key, ctx) {
                resolved.insert(key.clone(), val);
                continue;
            }
            unresolved.push(key.clone());
        }

        if unresolved.is_empty() {
            return PlaceholderSnapshot::from_map(resolved);
        }

        // 2. Основной уровень — Exa IPC v2 провайдеры.
        let primary: Vec<Arc<dyn PlaceholderProvider>> = self
            .exa_providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        run_provider_tier(&primary, ctx, &mut unresolved, &mut resolved).await;

        if unresolved.is_empty() {
            return PlaceholderSnapshot::from_map(resolved);
        }

        // 3. Внешний fallback-уровень (PumpkinPIE, dPlaceholder и т.д.).
        let external: Vec<Arc<dyn PlaceholderProvider>> = self
            .external_providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        run_provider_tier(&external, ctx, &mut unresolved, &mut resolved).await;

        PlaceholderSnapshot::from_map(resolved)
    }

    /// Извлекает все уникальные `%key%` из набора строк и разрешает их одним батч-проходом.
    pub async fn resolve_texts<'a>(
        &self,
        ctx: &PlaceholderContext<'_>,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> PlaceholderSnapshot {
        let keys = collect_unique_placeholders(texts);
        if keys.is_empty() {
            return PlaceholderSnapshot::new();
        }
        self.resolve_keys(ctx, &keys).await
    }

    /// Удобный хелпер для рендера одной строки с асинхронным разрешением плейсхолдеров.
    pub async fn render_text(&self, ctx: &PlaceholderContext<'_>, text: &str) -> String {
        if !text.contains('%') {
            return text.to_owned();
        }
        let snapshot = self.resolve_texts(ctx, core::iter::once(text)).await;
        snapshot.apply(text)
    }
}

async fn run_provider_tier(
    providers: &[Arc<dyn PlaceholderProvider>],
    ctx: &PlaceholderContext<'_>,
    unresolved: &mut Vec<String>,
    resolved: &mut HashMap<String, String>,
) {
    for provider in providers {
        if unresolved.is_empty() {
            break;
        }
        let batch: Vec<String> = unresolved
            .iter()
            .filter(|k| provider.matches(k))
            .cloned()
            .collect();
        if batch.is_empty() {
            continue;
        }
        let found = provider.resolve_batch(ctx, &batch).await;
        if found.is_empty() {
            continue;
        }
        for (k, v) in found {
            resolved.entry(k).or_insert(v);
        }
        unresolved.retain(|k| !resolved.contains_key(k));
    }
}

/// Разрешает встроенные плейсхолдеры игрока и сервера напрямую из `pumpkin-plugin-api` без IPC.
#[must_use]
pub fn resolve_builtin_placeholder(key: &str, ctx: &PlaceholderContext<'_>) -> Option<String> {
    match key {
        "player_name" => ctx.resolved_player_name(),
        "player_uuid" => ctx.resolved_player_uuid().map(|u| u.to_string()),
        "server_online" => ctx.server.map(|s| s.get_all_players().len().to_string()),
        _ => {
            let player = ctx.player?;
            match key {
                "player_ping" => Some(player.get_ping().to_string()),
                "player_world" => Some(player.get_world().get_name()),
                "player_locale" => Some(player.get_locale()),
                "player_gamemode" => Some(format!("{:?}", player.get_gamemode()).to_ascii_lowercase()),
                "player_x" => {
                    let (x, _, _) = player.get_position();
                    Some((x.floor() as i64).to_string())
                }
                "player_y" => {
                    let (_, y, _) = player.get_position();
                    Some((y.floor() as i64).to_string())
                }
                "player_z" => {
                    let (_, _, z) = player.get_position();
                    Some((z.floor() as i64).to_string())
                }
                "player_x_exact" => {
                    let (x, _, _) = player.get_position();
                    Some(format!("{x:.1}"))
                }
                "player_y_exact" => {
                    let (_, y, _) = player.get_position();
                    Some(format!("{y:.1}"))
                }
                "player_z_exact" => {
                    let (_, _, z) = player.get_position();
                    Some(format!("{z:.1}"))
                }
                "player_health" => Some(format!("{:.1}", player.get_health())),
                "player_max_health" => Some(format!("{:.1}", player.get_max_health())),
                "player_food" => Some(player.get_food_level().to_string()),
                "player_level" => Some(player.get_experience_level().to_string()),
                "player_exp" => Some(player.get_experience_points().to_string()),
                "player_is_flying" => Some(player.is_flying().to_string()),
                "player_is_sneaking" => Some(player.is_sneaking().to_string()),
                "player_is_sprinting" => Some(player.is_sprinting().to_string()),
                "player_is_bedrock" => Some(player.as_bedrock().is_some().to_string()),
                "player_platform" => Some(
                    if player.as_bedrock().is_some() {
                        "bedrock"
                    } else {
                        "java"
                    }
                    .to_owned(),
                ),
                _ => None,
            }
        }
    }
}

const fn is_valid_placeholder_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')
}

/// Извлекает уникальные валидные ключи `%key%` из строки (сохраняя порядок первого появления).
///
/// Экранированные `%%` пропускаются; проценты в тексте вроде `"50% off 20%"` игнорируются.
#[must_use]
pub fn extract_placeholders(text: &str) -> Vec<String> {
    collect_unique_placeholders(core::iter::once(text))
}

/// Собирает уникальные ключи `%key%` сразу из набора строк (например, всего меню целиком).
#[must_use]
pub fn collect_unique_placeholders<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for text in texts {
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'%' {
                i += 1;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && is_valid_placeholder_char(bytes[j]) {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b'%' {
                let key = &text[start..j];
                if seen.insert(key.to_owned()) {
                    keys.push(key.to_owned());
                }
                i = j + 1;
            } else {
                i += 1;
            }
        }
    }

    keys
}

/// Подставляет значения из `values` вместо `%key%` за один линейный проход.
///
/// `%%` преобразуется в одиночный `%`. Неизвестные `%key%` остаются нетронутыми.
#[must_use]
pub fn apply_placeholders(text: &str, values: &HashMap<String, String>) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last_copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        // Экранированный %% -> %
        if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
            out.push_str(&text[last_copied..i]);
            out.push('%');
            i += 2;
            last_copied = i;
            continue;
        }

        let start = i + 1;
        let mut j = start;
        while j < bytes.len() && is_valid_placeholder_char(bytes[j]) {
            j += 1;
        }
        if j > start && j < bytes.len() && bytes[j] == b'%' {
            let key = &text[start..j];
            if let Some(replacement) = values.get(key) {
                out.push_str(&text[last_copied..i]);
                out.push_str(replacement);
                i = j + 1;
                last_copied = i;
                continue;
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }

    out.push_str(&text[last_copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut pinned = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }

    struct StaticProvider {
        name: &'static str,
        prefix: &'static str,
        map: HashMap<String, String>,
    }

    impl PlaceholderProvider for StaticProvider {
        fn name(&self) -> &str {
            self.name
        }

        fn matches(&self, key: &str) -> bool {
            self.prefix.is_empty() || key.starts_with(self.prefix)
        }

        fn resolve_batch<'a>(
            &'a self,
            _ctx: &'a PlaceholderContext<'a>,
            keys: &'a [String],
        ) -> LocalBoxFuture<'a, HashMap<String, String>> {
            Box::pin(async move {
                let mut out = HashMap::new();
                for k in keys {
                    if let Some(v) = self.map.get(k) {
                        out.insert(k.clone(), v.clone());
                    }
                }
                out
            })
        }
    }

    #[test]
    fn extracts_and_applies_placeholders_with_escaping() {
        let input = "Discount 50%%! Hi %player_name%, balance: %eco_balance% (tax 15% + 5% = %eco_balance%) %unknown%";
        let keys = extract_placeholders(input);
        assert_eq!(keys, vec!["player_name", "eco_balance", "unknown"]);

        let mut vals = HashMap::new();
        vals.insert("player_name".to_owned(), "Steve".to_owned());
        vals.insert("eco_balance".to_owned(), "$1,250".to_owned());

        let rendered = apply_placeholders(input, &vals);
        assert_eq!(
            rendered,
            "Discount 50%! Hi Steve, balance: $1,250 (tax 15% + 5% = $1,250) %unknown%"
        );
    }

    #[test]
    fn engine_respects_priority_locals_builtin_exa_external() {
        let engine = PlaceholderEngine::new();

        let mut exa_map = HashMap::new();
        exa_map.insert("eco_balance".to_owned(), "500".to_owned());
        exa_map.insert("shared_key".to_owned(), "from_exa".to_owned());
        engine.register_provider(Arc::new(StaticProvider {
            name: "ExaMock",
            prefix: "",
            map: exa_map,
        }));

        let mut ext_map = HashMap::new();
        ext_map.insert("shared_key".to_owned(), "from_external".to_owned());
        ext_map.insert("pie_rank".to_owned(), "VIP".to_owned());
        engine.register_external_provider(Arc::new(StaticProvider {
            name: "PumpkinPIEMock",
            prefix: "",
            map: ext_map,
        }));

        let mut locals = HashMap::new();
        locals.insert("arg_target".to_owned(), "Alex".to_owned());

        let ctx = PlaceholderContext::detached(Some(ExaUuid(7)), Some("Steve"), &locals);
        let rendered = block_on_ready(engine.render_text(
            &ctx,
            "%player_name% -> %arg_target% | %eco_balance% | %shared_key% | %pie_rank%",
        ));
        assert_eq!(rendered, "Steve -> Alex | 500 | from_exa | VIP");
    }

    #[test]
    fn placeholder_ipc_endpoint_registration_works() {
        let router = ExaIpcRouter::new();
        register_placeholder_endpoint(&router, |_sender, req| async move {
            let mut values = HashMap::new();
            for key in req.keys {
                if key == "eco_balance" {
                    values.insert(key, "999.00".to_owned());
                }
            }
            Ok(PlaceholderBatchResp { values })
        });

        let req = PlaceholderBatchReq {
            player: Some(ExaUuid(42)),
            player_name: Some("Steve".to_owned()),
            keys: vec!["eco_balance".to_owned(), "unknown".to_owned()],
        };
        let payload = postcard::to_allocvec(&req).expect("encode req");
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0xE2, 0x02]);
        let op_bytes = PLACEHOLDER_RESOLVE_OP.as_bytes();
        frame.extend_from_slice(&(op_bytes.len() as u16).to_be_bytes());
        frame.extend_from_slice(op_bytes);
        frame.extend_from_slice(&payload);

        let raw = block_on_ready(router.dispatch("ExaMenus".to_owned(), frame)).expect("dispatch");
        assert_eq!(raw.first().copied(), Some(0x00));
        let resp: PlaceholderBatchResp = postcard::from_bytes(&raw[1..]).expect("decode resp");
        assert_eq!(resp.values.get("eco_balance").map(String::as_str), Some("999.00"));
        assert!(!resp.values.contains_key("unknown"));
    }
}
