//! `preview_data`: the pages of a model or G-code that the viewer MCP App (`apps/viewer.html`) draws.
//!
//! Only the app calls it (`_meta.ui.visibility = ["app"]`): it asks the host to call this tool, one page at a time.
//! The host refuses once the thread that made the view has stopped, so the app then fetches the same pages from
//! `GET /viewer/data` (see `mcp.rs`). A file is parsed once into all its pages and the last few files are kept, so
//! paging through a large G-code does not parse it again per page.

use super::parse_input;
use crate::queue::snapshot;
use crate::{McpResource, Tool, ToolContext, ToolError};
use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use physical_device::DeviceLookup;
use physical_gcode::preview;
use physical_printing::PrintService;
use physical_store::BlobStore;
use physical_types::permissions::Capability;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// How many parsed files are kept.
const CACHE_FILES: usize = 4;

/// The workbench (`apps/viewer.html`) as this server has it now. It is served to any web page, so it has no card token
/// in it: the card fills in its own.
#[derive(Clone)]
pub struct ViewerApp {
    server_url: String,
    html: Arc<str>,
    /// Changes when `html` does.
    version: Arc<str>,
}

impl ViewerApp {
    /// `server_url` is this server (`http://host:port`), where the app fetches its data.
    pub fn new(server_url: &str) -> Self {
        // Keep the typeface and its licence in the app, including for offline queue and status cards.
        let geist = STANDARD.encode(include_bytes!("../../../../apps/fonts/geist-latin.woff2"));
        let html = include_str!("../../../../apps/viewer.html")
            .replace("__VIEWER_DATA_URL__", &format!("{server_url}/viewer/data"))
            .replace(
                "__VIEWER_QUEUE_URL__",
                &format!("{server_url}/viewer/queue"),
            )
            .replace(
                "__GEIST_LICENSE__",
                include_str!("../../../../apps/fonts/Geist-OFL.txt"),
            )
            .replace("__GEIST_WOFF2__", &geist);
        Self {
            server_url: server_url.to_string(),
            version: hex::encode(Sha256::digest(&html)).into(),
            html: html.into(),
        }
    }

    /// The card as an MCP resource: `apps/card.html` around this workbench. The host saves it with each card, and from
    /// then on the card asks [`Self::router`] for a newer workbench. The workbench loads three.js from jsdelivr and
    /// fetches from this server; the CSP must declare both, and a saved card keeps the CSP it was made with, so a
    /// newer workbench cannot use further hosts in old cards.
    ///
    /// `card_token` lets the queue card read the queue and start prints (see [`crate::card_router`]); empty means the
    /// card only shows what the tool result said.
    pub fn resource(&self, card_token: &str) -> McpResource {
        // Inside a script element `<` could end it, so it goes in escaped.
        let app = Value::from(&*self.html).to_string().replace('<', "\\u003c");
        McpResource {
            uri: super::VIEWER_URI.to_string(),
            name: "Physical tools workbench".to_string(),
            mime_type: "text/html;profile=mcp-app".to_string(),
            text: include_str!("../../../../apps/card.html")
                .replace("__CARD_SERVER__", &self.server_url)
                .replace("__CARD_TOKEN__", card_token)
                .replace("__CARD_VERSION__", &self.version)
                .replace("__CARD_APP__", &app),
            meta: Some(json!({
                "ui": {
                    "csp": {"resourceDomains": ["https://cdn.jsdelivr.net"], "connectDomains": [self.server_url]},
                    "prefersBorder": true
                }
            })),
        }
    }

    /// `GET /viewer/app?have=<version>`: the workbench for a saved card, or `204` when the card already has it. Saved
    /// cards rely on this answer, so it can gain fields but not change.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/viewer/app", get(current_app))
            .with_state(self.clone())
    }

    /// The print queue as a page of its own at `/`, for a person to open in a browser, such as T3 Code's browser
    /// panel. No model is involved. It has no card token, so it can only read, from `/queue.json`.
    pub fn queue_page(
        &self,
        printing: Arc<dyn PrintService>,
        devices: Arc<dyn DeviceLookup>,
    ) -> Router {
        let page: Arc<str> = self
            .html
            .replace("'__VIEWER_STANDALONE__'", "'yes'")
            .replace("'__VIEWER_QUEUE_TOKEN__'", "''")
            .replace(
                "<title>Physical viewer</title>",
                "<title>Print queue</title>",
            )
            .into();
        Router::new()
            .route("/", get(move || async move { Html(page.to_string()) }))
            .route("/queue.json", get(queue_json))
            .with_state((printing, devices))
    }
}

#[derive(Deserialize)]
struct Have {
    #[serde(default)]
    have: String,
}

async fn queue_json(
    State((printing, devices)): State<(Arc<dyn PrintService>, Arc<dyn DeviceLookup>)>,
) -> Response {
    // No CORS header: only the page this server serves can read the answer in a browser.
    match snapshot(printing.as_ref(), devices.as_ref()).await {
        Ok(queue) => Json(queue).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn current_app(State(app): State<ViewerApp>, Query(q): Query<Have>) -> Response {
    // The card's frame is sandboxed, so its origin is `null`.
    let cors = [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")];
    if q.have == *app.version {
        return (StatusCode::NO_CONTENT, cors).into_response();
    }
    let body = json!({"app": "physical-viewer", "version": &*app.version, "html": &*app.html});
    (cors, Json(body)).into_response()
}

type Pages = Arc<Vec<Value>>;

pub struct PreviewData {
    blobs: Arc<dyn BlobStore>,
    cache: Mutex<VecDeque<(String, Pages)>>,
}

impl PreviewData {
    pub fn new(deps: &super::ToolDeps) -> Self {
        Self {
            blobs: deps.blobs.clone(),
            cache: Mutex::new(VecDeque::new()),
        }
    }

    fn cached(&self, key: &str) -> Option<Pages> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.iter().find(|(k, _)| k == key).map(|(_, p)| p.clone())
    }

    fn remember(&self, key: String, pages: Pages) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(k, _)| *k != key);
        cache.push_front((key, pages));
        cache.truncate(CACHE_FILES);
    }

    async fn pages(&self, kind: &str, sha256: &str) -> Result<Pages, ToolError> {
        let key = format!("{kind}:{sha256}");
        if let Some(p) = self.cached(&key) {
            return Ok(p);
        }
        let data = self.blobs.get(sha256).await.map_err(|e| {
            ToolError::InvalidInput(format!("No stored file with sha256 `{sha256}`: {e}"))
        })?;
        let kind_owned = kind.to_string();
        let pages = tokio::task::spawn_blocking(move || match kind_owned.as_str() {
            "gcode" => Ok(preview::gcode_pages(&String::from_utf8_lossy(&data))),
            _ => preview::stl_pages(&data),
        })
        .await
        .map_err(|e| ToolError::Failed(format!("preview parsing stopped: {e}")))?
        .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let pages = Arc::new(pages);
        self.remember(key, pages.clone());
        Ok(pages)
    }
}

#[derive(Deserialize)]
struct Input {
    kind: String,
    sha256: String,
    #[serde(default)]
    page: usize,
}

#[async_trait]
impl Tool for PreviewData {
    fn name(&self) -> &str {
        "preview_data"
    }

    fn description(&self) -> &str {
        "Used by the 3D viewer app, not by agents: one page of a stored model (`kind: model`, an STL) or sliced \
         print (`kind: gcode`) as geometry for drawing. Pages start at 0; follow `next_page` until it is null."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["model", "gcode"]},
                "sha256": {"type": "string", "description": "The stored file's sha256."},
                "page": {"type": "integer", "minimum": 0, "description": "Page number, from 0."}
            },
            "required": ["kind", "sha256"],
            "additionalProperties": false
        })
    }

    fn capability(&self) -> Capability {
        Capability::ReadWorkspace
    }

    fn annotations(&self) -> Option<Value> {
        Some(json!({"readOnlyHint": true}))
    }

    fn meta(&self) -> Option<Value> {
        Some(json!({"ui": {"resourceUri": super::VIEWER_URI, "visibility": ["app"]}}))
    }

    async fn call(&self, _ctx: &ToolContext, input: Value) -> Result<Value, ToolError> {
        let input: Input = parse_input(self.name(), input)?;
        let pages = self.pages(&input.kind, &input.sha256).await?;
        pages.get(input.page).cloned().ok_or_else(|| {
            ToolError::InvalidInput(format!(
                "page {} does not exist (there are {})",
                input.page,
                pages.len()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Fixture;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use physical_types::permissions::PermissionMode;
    use physical_types::printing::PrintRequestState;
    use tower::ServiceExt;

    fn cube_stl() -> Vec<u8> {
        let mut b = vec![0u8; 80];
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[0u8; 12]);
        for v in [[0f32, 0., 0.], [10., 0., 0.], [0., 10., 5.]] {
            for c in v {
                b.extend_from_slice(&c.to_le_bytes());
            }
        }
        b.extend_from_slice(&[0u8; 2]);
        b
    }

    #[tokio::test]
    async fn pages_a_stored_model_and_refuses_unknown_files_and_pages() {
        let f = Fixture::new();
        let blob = f
            .blobs
            .put(cube_stl().into(), Some("cube.stl".into()), None)
            .await
            .unwrap();
        let r = f.registry();
        let ctx = f.ctx(PermissionMode::Ask);
        let page = r
            .invoke(
                &ctx,
                "preview_data",
                json!({"kind": "model", "sha256": blob.sha256}),
            )
            .await
            .unwrap();
        assert_eq!(page["kind"], "model");
        assert_eq!(page["triangle_count"], 1);
        assert_eq!(page["next_page"], serde_json::Value::Null);
        assert_eq!(page["bbox"]["max"], json!([10.0, 10.0, 5.0]));
        // Cached: a second call gives the same page.
        let again = r
            .invoke(
                &ctx,
                "preview_data",
                json!({"kind": "model", "sha256": blob.sha256}),
            )
            .await
            .unwrap();
        assert_eq!(page, again);
        assert!(
            r.invoke(
                &ctx,
                "preview_data",
                json!({"kind": "model", "sha256": blob.sha256, "page": 1})
            )
            .await
            .is_err()
        );
        assert!(
            r.invoke(
                &ctx,
                "preview_data",
                json!({"kind": "gcode", "sha256": "0".repeat(64)})
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn the_card_is_an_mcp_app_with_its_cdn_and_server_declared() {
        let r = ViewerApp::new("http://127.0.0.1:7878").resource("tok123");
        assert!(r.text.contains("'http://127.0.0.1:7878/viewer/app'"));
        assert!(r.text.contains("'http://127.0.0.1:7878/viewer/data'"));
        assert!(r.text.contains("'http://127.0.0.1:7878/viewer/queue'"));
        assert!(r.text.contains("'tok123'"));
        assert!(!r.text.contains("__CARD_"));
        // The workbench inside is one string: only the card's own script element ends.
        assert_eq!(r.text.matches("</script>").count(), 1);
        assert_eq!(r.uri, "ui://physical/viewer");
        assert_eq!(r.mime_type, "text/html;profile=mcp-app");
        let csp = r.meta.unwrap()["ui"]["csp"].clone();
        assert_eq!(csp["resourceDomains"], json!(["https://cdn.jsdelivr.net"]));
        assert_eq!(csp["connectDomains"], json!(["http://127.0.0.1:7878"]));
    }

    #[tokio::test]
    async fn the_queue_page_reads_the_queue_and_holds_no_token() {
        let f = Fixture::new();
        let id = f.put_request("dev_one", PrintRequestState::Approved);
        let deps = f.deps();
        let page = ViewerApp::new("http://127.0.0.1:7878").queue_page(deps.printing, deps.devices);
        let get = async |uri: &str| {
            let resp = page
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(!resp.headers().contains_key("access-control-allow-origin"));
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        };
        let html = get("/").await;
        assert!(html.contains("var STANDALONE = 'yes' === 'yes'"));
        assert!(html.contains("<title>Print queue</title>"));
        // Without the token nothing on this page can approve or start a print.
        assert!(html.contains("var QUEUE_TOKEN = '';"));
        let queue: Value = serde_json::from_str(&get("/queue.json").await).unwrap();
        assert_eq!(queue["queue"][0]["request_id"], id.to_string());
    }

    #[tokio::test]
    async fn a_saved_card_gets_the_current_workbench_without_the_token() {
        let app = ViewerApp::new("http://127.0.0.1:7878");
        let get = async |have: &str| {
            let uri = format!("/viewer/app?have={have}");
            let resp = app
                .router()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.headers()["access-control-allow-origin"], "*");
            let status = resp.status();
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            (status, body)
        };
        let (status, body) = get("older").await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["app"], "physical-viewer");
        let html = v["html"].as_str().unwrap();
        assert!(html.contains("ui/initialize"));
        // Any web page can read this answer. The card replaces this placeholder with its own token.
        assert!(html.contains("'__VIEWER_QUEUE_TOKEN__'"));

        let version = v["version"].as_str().unwrap();
        assert!(app.resource("tok123").text.contains(version));
        assert_eq!(get(version).await.0, StatusCode::NO_CONTENT);
    }
}
