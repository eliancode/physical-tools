//! One error type for every route: a status code plus the `ApiError` body (`{error, code}`).
//!
//! Messages that reach a client are either written here or are a domain refusal reason (`PrintError::Refused`).
//! Anything unexpected becomes a generic 500; the real error goes to the log, never to the client, so a response
//! cannot leak paths, secrets or internals.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use physical_device::DeviceError;
use physical_printing::PrintError;
use physical_store::StoreError;
use physical_types::api::v1::ApiError;

#[derive(Debug)]
pub struct ApiFailure {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApiFailure {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("{what} not found"),
        )
    }
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }
    /// A well-formed request the server cannot accept as given.
    pub fn unprocessable(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
    }
    /// Valid request, wrong state (a run that is busy, a request already approved).
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
    /// Log the real error, tell the client nothing about it.
    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!(error = %err, "internal error serving a request");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        )
    }
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        let body = ApiError {
            error: self.message,
            code: self.code.to_string(),
        };
        (self.status, Json(body)).into_response()
    }
}

impl From<PrintError> for ApiFailure {
    fn from(e: PrintError) -> Self {
        match e {
            PrintError::NotFound(what) => ApiFailure::not_found(what),
            PrintError::Refused(why) => ApiFailure::conflict("refused", why),
            PrintError::Other(e) => ApiFailure::internal(e),
        }
    }
}

impl From<StoreError> for ApiFailure {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound(what) => ApiFailure::not_found(what),
            StoreError::Other(e) => ApiFailure::internal(e),
        }
    }
}

impl From<DeviceError> for ApiFailure {
    fn from(e: DeviceError) -> Self {
        match e {
            DeviceError::Unreachable(_) => ApiFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "device_unreachable",
                "the device is unreachable",
            ),
            DeviceError::Refused(why) => ApiFailure::conflict("device_refused", why),
            DeviceError::Unsupported(what) => ApiFailure::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_supported",
                format!("not supported: {what}"),
            ),
            DeviceError::Other(e) => ApiFailure::internal(e),
        }
    }
}

impl From<anyhow::Error> for ApiFailure {
    /// Services return `anyhow`; recover the typed error when there is one, otherwise it is a 500.
    fn from(e: anyhow::Error) -> Self {
        let e = match e.downcast::<PrintError>() {
            Ok(p) => return p.into(),
            Err(e) => e,
        };
        let e = match e.downcast::<StoreError>() {
            Ok(s) => return s.into(),
            Err(e) => e,
        };
        let e = match e.downcast::<DeviceError>() {
            Ok(d) => return d.into(),
            Err(e) => e,
        };
        ApiFailure::internal(format!("{e:#}"))
    }
}

impl From<JsonRejection> for ApiFailure {
    fn from(r: JsonRejection) -> Self {
        let (code, message) = match &r {
            JsonRejection::JsonDataError(_) => ("invalid_body", r.body_text()),
            JsonRejection::JsonSyntaxError(_) => ("malformed_json", r.body_text()),
            JsonRejection::MissingJsonContentType(_) => (
                "unsupported_media_type",
                "send the body as application/json".to_string(),
            ),
            _ => ("bad_body", "the request body could not be read".to_string()),
        };
        ApiFailure::new(r.status(), code, message)
    }
}

impl From<QueryRejection> for ApiFailure {
    fn from(r: QueryRejection) -> Self {
        ApiFailure::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_query",
            r.body_text(),
        )
    }
}

pub type ApiResult<T> = Result<T, ApiFailure>;
