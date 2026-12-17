//! 管理面错误类型：领域错误 -> HTTP 状态码的唯一映射点。

use super::*;

use crate::allocator::PortUnavailable;

/// 统一错误体 `{code, message}`
#[derive(Debug)]
pub(super) enum ApiError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    Unprocessable(String),
    TooManyAttempts(String),
    Internal(String),
}

impl ApiError {
    fn from_anyhow(err: anyhow::Error) -> Self {
        // 领域错误在 store 侧定义，这里只做「类型 → 状态码」的登记，新增一种只需加一行
        if let Some(conflict) = err.downcast_ref::<TunnelConflict>() {
            return Self::Conflict(conflict.0.clone());
        }
        if let Some(port) = err.downcast_ref::<PortUnavailable>() {
            return Self::Conflict(port.0.clone());
        }
        if let Some(conflict) = err.downcast_ref::<ColumnConflict>() {
            return Self::Conflict(conflict.0.clone());
        }
        // 参数非法：与冲突区分开，客户端据此知道「改参数」而不是「换个名字/端口」
        if let Some(invalid) = err.downcast_ref::<TunnelInvalid>() {
            return Self::Unprocessable(invalid.0.clone());
        }
        Self::Internal(err.to_string())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self::from_anyhow(err)
    }
}

/// 写操作请求体必须是 JSON 对象；不是就返回 400（各 handler 共用同一份错误文案）
pub(super) fn json_object(
    body: &Value,
) -> std::result::Result<&serde_json::Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::BadRequest("请求体必须是 JSON 对象".to_string()))
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Self::Unauthorized(message) => (StatusCode::UNAUTHORIZED, "unauthorized", message),
            Self::Forbidden(message) => (StatusCode::FORBIDDEN, "forbidden", message),
            Self::NotFound(message) => (StatusCode::NOT_FOUND, "not_found", message),
            Self::Conflict(message) => (StatusCode::CONFLICT, "conflict", message),
            Self::Unprocessable(message) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message)
            }
            Self::TooManyAttempts(message) => {
                (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", message)
            }
            Self::Internal(message) => (StatusCode::INTERNAL_SERVER_ERROR, "internal", message),
        };
        if status.is_server_error() {
            tracing::error!(error = %message, "管理面请求失败");
        }
        (status, Json(json!({ "code": code, "message": message }))).into_response()
    }
}
