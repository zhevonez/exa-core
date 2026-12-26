use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};

use pumpkin_plugin_api::LocalBoxFuture;
use pumpkin_plugin_api::host::ipc;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::ExaError;

/// Магический префикс + версия бинарного протокола `exa-core` IPC v2.
const IPC_V2_MAGIC: [u8; 2] = [0xE2, 0x02];
const RESP_TAG_OK: u8 = 0x00;
const RESP_TAG_ERR: u8 = 0x01;

/// Результат вызова IPC v2 с машинным кодом ошибки [`IpcError`].
pub type IpcResult<T> = core::result::Result<T, IpcError>;

/// Машиночитаемый код ошибки IPC v2 для надёжной обработки на стороне вызывающих плагинов
/// (например, GUI-магазины могут точно отличать `InsufficientFunds` от `TransportFailed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcErrorCode {
    /// Операция `op` не зарегистрирована на целевом плагине.
    UnknownOp,
    /// Невалидный фрейм или ошибка декодирования запроса.
    InvalidRequest,
    /// Ошибка кодирования/декодирования бинарного ответа (`postcard`).
    CodecError,
    /// Сбой транспорта Pumpkin IPC (плагин не загружен или отклонил вызов).
    TransportFailed,
    /// Недостаточно средств на счёте.
    InsufficientFunds,
    /// Некорректная сумма (отрицательная, ноль, переполнение).
    InvalidAmount,
    /// Игрок, аккаунт, банк или сущность не найдены.
    NotFound,
    /// Недостаточно прав доступа.
    PermissionDenied,
    /// Конфликт состояния (аккаунт заморожен, перевод самому себе, дубль tx).
    Conflict,
    /// Внутренняя ошибка удалённого плагина.
    Internal,
    /// Кастомный машинный код конкретного плагина (например, `"DAILY_LIMIT_EXCEEDED"`).
    Custom(String),
}

impl fmt::Display for IpcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOp => f.write_str("UNKNOWN_OP"),
            Self::InvalidRequest => f.write_str("INVALID_REQUEST"),
            Self::CodecError => f.write_str("CODEC_ERROR"),
            Self::TransportFailed => f.write_str("TRANSPORT_FAILED"),
            Self::InsufficientFunds => f.write_str("INSUFFICIENT_FUNDS"),
            Self::InvalidAmount => f.write_str("INVALID_AMOUNT"),
            Self::NotFound => f.write_str("NOT_FOUND"),
            Self::PermissionDenied => f.write_str("PERMISSION_DENIED"),
            Self::Conflict => f.write_str("CONFLICT"),
            Self::Internal => f.write_str("INTERNAL"),
            Self::Custom(code) => f.write_str(code),
        }
    }
}

/// Структурированная ошибка межплагинного вызова IPC v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: IpcErrorCode,
    pub message: String,
}

impl IpcError {
    #[must_use]
    pub fn new(code: IpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn unknown_op(op: &str) -> Self {
        Self::new(
            IpcErrorCode::UnknownOp,
            format!("unknown IPC operation '{op}'"),
        )
    }

    #[must_use]
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::InvalidRequest, message)
    }

    #[must_use]
    pub fn codec(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::CodecError, message)
    }

    #[must_use]
    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::TransportFailed, message)
    }

    #[must_use]
    pub fn insufficient_funds(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::InsufficientFunds, message)
    }

    #[must_use]
    pub fn invalid_amount(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::InvalidAmount, message)
    }

    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::NotFound, message)
    }

    #[must_use]
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::PermissionDenied, message)
    }

    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::Conflict, message)
    }

    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::Internal, message)
    }

    #[must_use]
    pub fn custom(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(IpcErrorCode::Custom(code.into()), message)
    }
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for IpcError {}

impl From<IpcError> for ExaError {
    fn from(err: IpcError) -> Self {
        Self::Host(err.to_string())
    }
}

/// Типизированный контракт операции IPC v2 (связывает имя `OP`, тип запроса и тип ответа).
///
/// Пример для `ExaEconomy`:
/// ```ignore
/// #[derive(Serialize, Deserialize)]
/// pub struct WithdrawReq { pub player: ExaUuid, pub amount: Money, pub reason: String }
/// impl IpcRequest for WithdrawReq {
///     const OP: &'static str = "eco.withdraw";
///     type Response = Money; // новый баланс
/// }
/// ```
pub trait IpcRequest: Serialize + DeserializeOwned {
    const OP: &'static str;
    type Response: Serialize + DeserializeOwned;
}

type ErasedIpcHandler = Arc<
    dyn Fn(String, Vec<u8>) -> LocalBoxFuture<'static, IpcResult<Vec<u8>>> + Send + Sync,
>;

/// Маршрутизатор входящих бинарных IPC v2 сообщений для `Plugin::handle_ipc_message`.
///
/// Работает напрямую поверх `postcard` без промежуточных `serde_json::Value`-аллокаций
/// и передаёт структурированные [`IpcError`] без потери машинных кодов.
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
        Fut: Future<Output = IpcResult<Resp>> + 'static,
    {
        let handler = Arc::new(handler);
        let erased: ErasedIpcHandler = Arc::new(move |sender, payload_bytes| {
            let h = Arc::clone(&handler);
            Box::pin(async move {
                let req: Req = postcard::from_bytes(&payload_bytes).map_err(|e| {
                    IpcError::invalid_request(format!("failed to decode IPC request payload: {e}"))
                })?;
                let resp = h(sender, req).await?;
                postcard::to_allocvec(&resp).map_err(|e| {
                    IpcError::codec(format!("failed to encode IPC response payload: {e}"))
                })
            })
        });

        let mut map = self.handlers.write().unwrap_or_else(PoisonError::into_inner);
        map.insert(op.into(), erased);
    }

    /// Регистрирует обработчик по контракту [`IpcRequest`] (автоматически использует `R::OP` и `R::Response`).
    pub fn register_typed<R, F, Fut>(&self, handler: F)
    where
        R: IpcRequest + 'static,
        R::Response: 'static,
        F: Fn(String, R) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = IpcResult<R::Response>> + 'static,
    {
        self.register::<R, R::Response, F, Fut>(R::OP, handler);
    }

    /// Диспетчеризует входящее бинарное IPC v2 сообщение от `sender` (вызывать из `Plugin::handle_ipc_message`).
    ///
    /// Структурированные ошибки возвращаются внутри бинарного фрейма `Ok([0x01 | postcard(IpcError)])`,
    /// чтобы вызывающий плагин получал точный [`IpcErrorCode`] без деградации до `String`.
    pub async fn dispatch(
        &self,
        sender: String,
        message: Vec<u8>,
    ) -> core::result::Result<Vec<u8>, String> {
        let (op, payload) = match decode_request_frame(&message) {
            Ok(decoded) => decoded,
            Err(err) => return Ok(encode_err_frame(&err)),
        };

        let handler = {
            let map = self.handlers.read().unwrap_or_else(PoisonError::into_inner);
            map.get(op).cloned()
        };

        let Some(handler) = handler else {
            return Ok(encode_err_frame(&IpcError::unknown_op(op)));
        };

        let payload_owned = payload.to_vec();
        match handler(sender, payload_owned).await {
            Ok(resp_payload) => Ok(encode_ok_frame(&resp_payload)),
            Err(err) => Ok(encode_err_frame(&err)),
        }
    }
}

/// Вызывает операцию `op` у целевого плагина через бинарный протокол Pumpkin IPC v2.
pub async fn call<Req, Resp>(target_plugin: &str, op: &str, request: &Req) -> IpcResult<Resp>
where
    Req: Serialize,
    Resp: DeserializeOwned,
{
    let frame = encode_request_frame(op, request)?;

    let inner_res = ipc::send_ipc_message(target_plugin.to_owned(), frame)
        .await
        .map_err(|()| {
            IpcError::transport(format!("IPC transport failed for '{target_plugin}'"))
        })?;

    let resp_bytes = inner_res.map_err(|msg| {
        IpcError::internal(format!("remote plugin '{target_plugin}' error: {msg}"))
    })?;

    decode_response_frame(&resp_bytes)
}

/// Вызывает строго типизированный контракт [`IpcRequest`] у целевого плагина.
pub async fn call_typed<R: IpcRequest>(
    target_plugin: &str,
    request: &R,
) -> IpcResult<R::Response> {
    call::<R, R::Response>(target_plugin, R::OP, request).await
}

/// Отправляет уведомление операции с пустым ответом `()`.
pub async fn notify<Req: Serialize>(target_plugin: &str, op: &str, request: &Req) -> IpcResult<()> {
    call::<Req, ()>(target_plugin, op, request).await
}

fn encode_request_frame<Req: Serialize>(op: &str, request: &Req) -> IpcResult<Vec<u8>> {
    let op_bytes = op.as_bytes();
    let op_len = u16::try_from(op_bytes.len())
        .map_err(|_| IpcError::invalid_request("IPC op name exceeds u16::MAX bytes"))?;
    let payload = postcard::to_allocvec(request)
        .map_err(|e| IpcError::codec(format!("failed to encode IPC request '{op}': {e}")))?;

    let mut frame = Vec::with_capacity(4 + op_bytes.len() + payload.len());
    frame.extend_from_slice(&IPC_V2_MAGIC);
    frame.extend_from_slice(&op_len.to_be_bytes());
    frame.extend_from_slice(op_bytes);
    frame.extend_from_slice(&payload);
    Ok(frame)
}

fn decode_request_frame(bytes: &[u8]) -> IpcResult<(&str, &[u8])> {
    if bytes.len() < 4 {
        return Err(IpcError::invalid_request("IPC frame too short"));
    }
    if bytes[0..2] != IPC_V2_MAGIC {
        return Err(IpcError::invalid_request(
            "invalid IPC v2 frame magic or unsupported protocol version",
        ));
    }
    let op_len = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
    let payload_start = 4 + op_len;
    if bytes.len() < payload_start {
        return Err(IpcError::invalid_request("truncated IPC v2 op header"));
    }
    let op = core::str::from_utf8(&bytes[4..payload_start])
        .map_err(|_| IpcError::invalid_request("IPC op name is not valid UTF-8"))?;
    Ok((op, &bytes[payload_start..]))
}

fn encode_ok_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(RESP_TAG_OK);
    out.extend_from_slice(payload);
    out
}

fn encode_err_frame(err: &IpcError) -> Vec<u8> {
    let encoded = postcard::to_allocvec(err).unwrap_or_default();
    let mut out = Vec::with_capacity(1 + encoded.len());
    out.push(RESP_TAG_ERR);
    out.extend_from_slice(&encoded);
    out
}

fn decode_response_frame<Resp: DeserializeOwned>(bytes: &[u8]) -> IpcResult<Resp> {
    let Some((&tag, body)) = bytes.split_first() else {
        return Err(IpcError::codec("empty IPC v2 response frame"));
    };
    match tag {
        RESP_TAG_OK => postcard::from_bytes(body)
            .map_err(|e| IpcError::codec(format!("failed to decode IPC response: {e}"))),
        RESP_TAG_ERR => {
            let err: IpcError = postcard::from_bytes(body)
                .map_err(|e| IpcError::codec(format!("failed to decode IPC error frame: {e}")))?;
            Err(err)
        }
        other => Err(IpcError::codec(format!(
            "unknown IPC v2 response tag: 0x{other:02x}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use crate::money::Money;
    use crate::uuid::ExaUuid;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    struct WithdrawReq {
        player: ExaUuid,
        amount: Money,
    }

    impl IpcRequest for WithdrawReq {
        const OP: &'static str = "eco.withdraw";
        type Response = Money;
    }

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut pinned = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }

    #[test]
    fn binary_v2_typed_dispatch_and_error_codes() {
        let router = ExaIpcRouter::new();
        router.register_typed::<WithdrawReq, _, _>(|_sender, req| async move {
            let balance = Money(500);
            if !req.amount.is_positive() {
                return Err(IpcError::invalid_amount("amount must be positive"));
            }
            match balance.checked_sub(req.amount) {
                Some(rem) if rem.is_non_negative() => Ok(rem),
                _ => Err(IpcError::insufficient_funds("not enough balance")),
            }
        });

        // 1. Успешный вызов
        let ok_req = WithdrawReq {
            player: ExaUuid(42),
            amount: Money(200),
        };
        let frame = encode_request_frame(WithdrawReq::OP, &ok_req).unwrap();
        let raw_resp = block_on_ready(router.dispatch("ExaShop".into(), frame)).unwrap();
        let new_bal: Money = decode_response_frame(&raw_resp).unwrap();
        assert_eq!(new_bal, Money(300));

        // 2. Структурированная ошибка InsufficientFunds
        let fail_req = WithdrawReq {
            player: ExaUuid(42),
            amount: Money(1_000),
        };
        let frame = encode_request_frame(WithdrawReq::OP, &fail_req).unwrap();
        let raw_resp = block_on_ready(router.dispatch("ExaShop".into(), frame)).unwrap();
        let err = decode_response_frame::<Money>(&raw_resp).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::InsufficientFunds);

        // 3. Неизвестная операция -> UnknownOp
        let unknown_frame = encode_request_frame("eco.missing", &()).unwrap();
        let raw_resp = block_on_ready(router.dispatch("ExaShop".into(), unknown_frame)).unwrap();
        let err = decode_response_frame::<()>(&raw_resp).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::UnknownOp);
    }
}