use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};

use pumpkin_plugin_api::LocalBoxFuture;
use pumpkin_plugin_api::host::ipc;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{ExaError, Result};

/// Единый конверт JSON-RPC для обмена сообщениями между плагинами экосистемы `Exa*`.
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct ExaIpcEnvelope {
    pub op: String,
    pub payload: Value,
}

type ErasedIpcHandler =
    Arc<dyn Fn(String, Value) -> LocalBoxFuture<'static, core::result::Result<Value, String>> + Send + Sync>;

/// Маршрутизатор входящих IPC-сообщений для `Plugin::handle_ipc_message`.
#[derive(Default)]
pub struct ExaIpcRouter {
    handlers: RwLock<HashMap<String, ErasedIpcHandler>>,
}

impl ExaIpcRouter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            handlers: RwLock::new(HashMap::new()),
        }
    }

    /// Регистрирует типизированный обработчик операции `op`.
    pub fn register<Req, Resp, F, Fut>(&self, op: impl Into<String>, handler: F)
    where
        Req: DeserializeOwned + 'static,
        Resp: Serialize + 'static,
        F: Fn(String, Req) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = core::result::Result<Resp, String>> + 'static,
    {
        let handler = Arc::new(handler);
        let erased: ErasedIpcHandler = Arc::new(move |sender, value| {
            let h = Arc::clone(&handler);
            Box::pin(async move {
                let req: Req = serde_json::from_value(value)
                    .map_err(|e| format!("invalid IPC request payload: {e}"))?;
                let resp = h(sender, req).await?;
                serde_json::to_value(resp)
                    .map_err(|e| format!("failed to serialize IPC response: {e}"))
            })
        });

        let mut map = self.handlers.write().unwrap_or_else(PoisonError::into_inner);
        map.insert(op.into(), erased);
    }

    /// Диспетчеризует входящее IPC-сообщение от `sender` (вызывать из `Plugin::handle_ipc_message`).
    pub async fn dispatch(
        &self,
        sender: String,
        message: Vec<u8>,
    ) -> core::result::Result<Vec<u8>, String> {
        let env: ExaIpcEnvelope = serde_json::from_slice(&message)
            .map_err(|e| format!("invalid ExaIpcEnvelope: {e}"))?;

        let handler = {
            let map = self.handlers.read().unwrap_or_else(PoisonError::into_inner);
            map.get(&env.op).cloned()
        };

        let Some(handler) = handler else {
            return Err(format!("unknown IPC operation '{}'", env.op));
        };

        let resp_val = handler(sender, env.payload).await?;
        let resp_bytes = serde_json::to_vec(&resp_val)
            .map_err(|e| format!("failed to encode IPC response bytes: {e}"))?;
        Ok(resp_bytes)
    }
}

/// Вызывает типизированную операцию `op` у целевого плагина через Pumpkin IPC.
pub async fn call<Req, Resp>(target_plugin: &str, op: &str, request: &Req) -> Result<Resp>
where
    Req: Serialize,
    Resp: DeserializeOwned,
{
    let payload = serde_json::to_value(request).map_err(|e| ExaError::Json {
        context: format!("ipc request {target_plugin}:{op}"),
        message: e.to_string(),
    })?;

    let envelope = ExaIpcEnvelope {
        op: op.to_owned(),
        payload,
    };
    let bytes = serde_json::to_vec(&envelope).map_err(|e| ExaError::Json {
        context: format!("ipc envelope {target_plugin}:{op}"),
        message: e.to_string(),
    })?;

    let inner_res = ipc::send_ipc_message(target_plugin.to_owned(), bytes)
        .await
        .map_err(|()| ExaError::Host(format!("IPC transport failed for '{target_plugin}'")))?;

    let resp_bytes = inner_res.map_err(ExaError::Host)?;
    serde_json::from_slice(&resp_bytes).map_err(|e| ExaError::Json {
        context: format!("ipc response {target_plugin}:{op}"),
        message: e.to_string(),
    })
}

/// Отправляет уведомление (без разбора ответа, ожидая успех на стороне получателя).
pub async fn notify<Req: Serialize>(target_plugin: &str, op: &str, request: &Req) -> Result<()> {
    let _: Value = call(target_plugin, op, request).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrip() {
        let env = ExaIpcEnvelope {
            op: "eco.balance".into(),
            payload: serde_json::json!({"uuid": "abc"}),
        };
        let bytes = serde_json::to_vec(&env).unwrap_or_default();
        let decoded: Option<ExaIpcEnvelope> = serde_json::from_slice(&bytes).ok();
        assert_eq!(decoded, Some(env));
    }
}