//! 统一错误：对外返回稳定的 JSON 契约，对内保留原因链。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "upstream_error", message)
    }

    /// 语义无效（格式合法但值不可用）：422 + invalid。
    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", message)
    }

    /// 409 冲突族：code 区分 address_changed / address_conflict / customer_mismatch /
    /// state_conflict / upstream_rejected / upstream_duplicate。
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// 上游报告保存成功，但回读与目标快照不符：502 + readback_mismatch。
    pub fn readback_mismatch(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "readback_mismatch", message)
    }

    /// 写提交超时且回读未确认：504 + upstream_timeout（结果未知，禁止盲重发）。
    pub fn upstream_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout", message)
    }

    /// 写提交后上游返回临时错误/响应无法识别且回读未确认：502 + upstream_uncertain
    /// （已提交，结果未知，只能 GET 对账，禁止自动重发）。
    pub fn upstream_uncertain(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "upstream_uncertain", message)
    }

    /// 网关自身配置缺失（不是上游故障）：500 + config_error。
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "config_error", message)
    }

    /// 带修复提示；序列化时进入 error.hint。
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self::upstream(format!("{err:#}"))
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(err: reqwest::Error) -> Self {
        let mut message = format!("智邦请求失败：{err}");
        if let Some(url) = err.url() {
            message.push_str(&format!("（{url}）"));
        }
        if err.is_timeout() {
            message.push_str("；请求超时");
        }
        Self::upstream(message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "ok": false,
            "error": { "code": self.code, "message": self.message, "hint": self.hint }
        });
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn config_error_is_500_with_code() {
        let err = ApiError::config("缺少账号");
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.code, "config_error");
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let value = json_body(response).await;
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "config_error");
        assert_eq!(value["error"]["message"], "缺少账号");
    }

    #[tokio::test]
    async fn config_error_keeps_hint() {
        let response = ApiError::config("缺少账号")
            .with_hint("设置 ZB_API_USER")
            .into_response();
        let value = json_body(response).await;
        assert_eq!(value["error"]["hint"], "设置 ZB_API_USER");
    }
}
