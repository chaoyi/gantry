//! Every non-2xx response carries a JSON body with an `error` string.
//! Operation endpoints keep the `OpResponse` shape with `result: "failed"`;
//! everything else answers `{"error": ...}`.

use axum::Json;
use axum::extract::Request;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::error::GantryError;
use crate::ops::OpResponse;

fn status_of(error: &GantryError) -> StatusCode {
    match error {
        GantryError::NotFound(_) => StatusCode::NOT_FOUND,
        GantryError::Conflict(_) => StatusCode::CONFLICT,
        GantryError::Validation(_) => StatusCode::BAD_REQUEST,
        GantryError::Timeout => StatusCode::REQUEST_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The operation response shape, for operation and watch endpoints.
impl IntoResponse for GantryError {
    fn into_response(self) -> Response {
        let body = OpResponse {
            result: "failed".into(),
            duration_ms: 0,
            error: Some(self.to_string()),
            not_green: vec![],
            actions: Default::default(),
            probes: Default::default(),
            targets: Default::default(),
        };
        (status_of(&self), Json(body)).into_response()
    }
}

/// `{"error": message}` with a status.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<GantryError> for ApiError {
    fn from(error: GantryError) -> Self {
        Self::new(status_of(&error), error.to_string())
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: &self.message,
        };
        (self.status, Json(body)).into_response()
    }
}

/// Error bodies larger than this are replaced by the status reason.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Wrap a plain-text or empty error response as `{"error": text}`. This
/// covers axum's extractor rejections (a bad query string, a missing upgrade),
/// unknown routes and methods, and handlers outside this module.
pub async fn json_errors(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) || is_json(response.headers()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let message = match axum::body::to_bytes(body, MAX_ERROR_BODY).await {
        Ok(text) if !text.is_empty() => String::from_utf8_lossy(&text).into_owned(),
        _ => status.canonical_reason().unwrap_or("error").to_owned(),
    };
    parts.headers.remove(CONTENT_TYPE);
    parts.headers.remove(CONTENT_LENGTH);
    (parts, ApiError::new(status, message)).into_response()
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
}
