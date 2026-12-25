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
    /// 内部错误：文案只进服务端日志，响应体统一回「服务端内部错误」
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
            // 内部错误细节（anyhow / SQLite / serde / 路径）只写日志，不回给客户端：
            // 这些文案可能暴露表结构、文件路径或依赖版本
            Self::Internal(detail) => {
                tracing::error!(error = %detail, "管理面内部错误");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "code": "internal", "message": "服务端内部错误" })),
                )
                    .into_response();
            }
        };
        (status, Json(json!({ "code": code, "message": message }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内部错误细节只进日志，响应体统一通用文案（不泄露 SQLite / 文件路径 / 依赖错误）
    #[tokio::test]
    async fn internal_error_hides_details_from_response() {
        let response =
            ApiError::Internal("sqlite error at /srv/secret/frl.db".to_string()).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "internal");
        assert_eq!(body["message"], "服务端内部错误");
        assert!(!serde_json::to_string(&body).unwrap().contains("secret"));
    }
}
