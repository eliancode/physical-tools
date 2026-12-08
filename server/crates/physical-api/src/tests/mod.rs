//! API tests: `tower::ServiceExt::oneshot` against the router with in-memory fakes, plus real-socket tests for the
//! WebSocket stream.

mod http;
mod stream;

use crate::fakes::{FakeEventStore, Fakes};
use crate::{AppState, router};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

pub struct Harness {
    pub fakes: Fakes,
    pub state: AppState,
    pub app: Router,
}

impl Harness {
    pub fn new() -> Self {
        Self::with_store(FakeEventStore::default())
    }

    pub fn with_store(store: FakeEventStore) -> Self {
        let fakes = Fakes::new(store);
        let state = fakes.state(std::env::temp_dir(), "9.9.9-test");
        let app = router(state.clone());
        Self { fakes, state, app }
    }

    pub async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> Reply {
        let mut b = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(b.body(body).unwrap())
            .await
            .unwrap();
        Reply::from(resp).await
    }

    pub async fn raw(&self, req: Request<Body>) -> Reply {
        Reply::from(self.app.clone().oneshot(req).await.unwrap()).await
    }

    pub async fn get(&self, uri: &str) -> Reply {
        self.call(Method::GET, uri, None).await
    }
    pub async fn post(&self, uri: &str, body: Value) -> Reply {
        self.call(Method::POST, uri, Some(body)).await
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub bytes: bytes::Bytes,
}

impl Reply {
    async fn from(resp: axum::response::Response) -> Self {
        let (parts, body) = resp.into_parts();
        Self {
            status: parts.status,
            headers: parts.headers,
            bytes: body.collect().await.unwrap().to_bytes(),
        }
    }
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", self.bytes))
    }
    /// Asserts the status and that the body is an `ApiError` with this code.
    pub fn assert_error(&self, status: StatusCode, code: &str) {
        assert_eq!(
            self.status,
            status,
            "body: {}",
            String::from_utf8_lossy(&self.bytes)
        );
        let v = self.json();
        assert_eq!(v["code"], code, "body: {v}");
        assert!(
            v["error"].as_str().is_some_and(|e| !e.is_empty()),
            "body: {v}"
        );
    }
}
