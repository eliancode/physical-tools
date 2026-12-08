//! HTTP + WebSocket API (Axum) over the traits of the other crates.
//!
//! `router(AppState)` serves `GET /health`, `GET /api/versions` (both version-independent) and the versioned
//! routes under `/v1`. Handlers stay thin: they validate, call a service trait, and map the result. Everything
//! specific to one API version lives in its own module (`v1`), so a `v2` can sit beside it without touching
//! stored data. See `docs/api-v1.md` for the route list.

pub mod error;
mod extract;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
mod health;
pub mod schema;
pub mod state;
#[cfg(test)]
mod tests;
pub mod v1;

pub use health::disk_free_bytes;
pub use state::{AppState, BlobMetaLookup, HealthWarnings, ServerMeta, SniffingBlobMeta};

use axum::Router;
use axum::http::{StatusCode, Uri};
use axum::routing::get;
use error::ApiFailure;
use physical_types::api::SUPPORTED_VERSIONS;
use tower_http::trace::TraceLayer;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health::health))
        .route("/api/versions", get(health::versions))
        .nest("/v1", v1::router())
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// `/v7/...` on a server that does not speak v7 says so, so a newer client can pick an older version.
async fn not_found(uri: Uri) -> ApiFailure {
    let first = uri
        .path()
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    let looks_like_version =
        first.len() > 1 && first.starts_with('v') && first[1..].bytes().all(|b| b.is_ascii_digit());
    if looks_like_version && !SUPPORTED_VERSIONS.contains(&first) {
        return ApiFailure::new(
            StatusCode::NOT_FOUND,
            "unsupported_version",
            format!(
                "this server does not serve API {first}; it serves: {}",
                SUPPORTED_VERSIONS.join(", ")
            ),
        );
    }
    ApiFailure::new(StatusCode::NOT_FOUND, "not_found", "no such route")
}

async fn method_not_allowed() -> ApiFailure {
    ApiFailure::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "that method is not allowed on this route",
    )
}
