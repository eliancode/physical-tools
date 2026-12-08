//! Extractors that fail with an `ApiError` body instead of axum's plain text.

use crate::error::ApiFailure;
use axum::extract::{FromRequest, FromRequestParts, Request};
use bytes::Bytes;
use serde::de::DeserializeOwned;

/// A JSON body; bad JSON is 400 (`malformed_json`), a wrong shape is 422 (`invalid_body`).
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiFailure))]
pub struct ApiJson<T>(pub T);

#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(ApiFailure))]
pub struct ApiQuery<T>(pub T);

/// A JSON body that may be left out entirely (an empty body is `None`).
pub struct OptJson<T>(pub Option<T>);

impl<S, T> FromRequest<S> for OptJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiFailure;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state).await.map_err(|_| {
            ApiFailure::bad_request("bad_body", "the request body could not be read")
        })?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(OptJson(None));
        }
        match serde_json::from_slice(&bytes) {
            Ok(v) => Ok(OptJson(Some(v))),
            Err(e) if e.is_data() => Err(ApiFailure::unprocessable("invalid_body", e.to_string())),
            Err(e) => Err(ApiFailure::bad_request("malformed_json", e.to_string())),
        }
    }
}
