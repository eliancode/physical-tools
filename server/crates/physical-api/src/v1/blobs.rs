use crate::error::{ApiFailure, ApiResult};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// Blobs are content-addressed (the id is the SHA-256 of the bytes), so a given URL never changes meaning and
/// can be cached forever.
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub async fn get(
    State(s): State<AppState>,
    Path(sha): Path<String>,
    req_headers: HeaderMap,
) -> ApiResult<Response> {
    if !is_sha256_hex(&sha) {
        return Err(ApiFailure::bad_request(
            "invalid_blob_id",
            "a blob id is 64 lowercase hex characters (SHA-256)",
        ));
    }
    let etag = format!("\"{sha}\"");
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).map_err(ApiFailure::internal)?,
    );
    if req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"))
    {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }

    let bytes = s.blobs.get(&sha).await?;
    let ct = s.blob_meta.content_type(&sha, &bytes);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&ct).map_err(ApiFailure::internal)?,
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok((headers, bytes).into_response())
}
