//! `preview_data`: the pages of a model or G-code that the viewer MCP App (`apps/viewer.html`) draws.
//!
//! Only the app calls it (`_meta.ui.visibility = ["app"]`): it asks the host to call this tool, one page at a time.
//! The host refuses once the thread that made the view has stopped, so the app then fetches the same pages from
//! `GET /viewer/data` (see `mcp.rs`). A file is parsed once into all its pages and the last few files are kept, so
//! paging through a large G-code does not parse it again per page.

use super::parse_input;
use crate::{McpResource, Tool, ToolContext, ToolError};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use physical_gcode::preview;
use physical_store::BlobStore;
use physical_types::permissions::Capability;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// How many parsed files are kept.
const CACHE_FILES: usize = 4;

/// The viewer app as an MCP resource. It loads three.js from jsdelivr and may fetch its data from `server_url` (this
/// server, `http://host:port`); its CSP must declare both. `card_token` lets the queue card read the queue and start
/// prints (see [`crate::card_router`]); empty means the card only shows what the tool result said.
pub fn viewer_resource(server_url: &str, card_token: &str) -> McpResource {
    // Keep the typeface and its licence in the app, including for offline queue and status cards.
    let geist = STANDARD.encode(include_bytes!("../../../../apps/fonts/geist-latin.woff2"));
    McpResource {
        uri: super::VIEWER_URI.to_string(),
        name: "Physical tools workbench".to_string(),
        mime_type: "text/html;profile=mcp-app".to_string(),
        text: include_str!("../../../../apps/viewer.html")
            .replace("__VIEWER_DATA_URL__", &format!("{server_url}/viewer/data"))
            .replace(
                "__VIEWER_QUEUE_URL__",
                &format!("{server_url}/viewer/queue"),
            )
            .replace("__VIEWER_QUEUE_TOKEN__", card_token)
            .replace(
                "__GEIST_LICENSE__",
                include_str!("../../../../apps/fonts/Geist-OFL.txt"),
            )
            .replace("__GEIST_WOFF2__", &geist),
        meta: Some(json!({
            "ui": {
                "csp": {"resourceDomains": ["https://cdn.jsdelivr.net"], "connectDomains": [server_url]},
                "prefersBorder": true
            }
        })),
    }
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
    use crate::testkit::Fixture;
    use physical_store::BlobStore;
    use physical_types::permissions::PermissionMode;
    use serde_json::json;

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
    fn the_viewer_resource_is_an_mcp_app_with_its_cdn_and_server_declared() {
        let r = super::viewer_resource("http://127.0.0.1:7878", "tok123");
        assert!(r.text.contains("'http://127.0.0.1:7878/viewer/data'"));
        assert!(r.text.contains("'http://127.0.0.1:7878/viewer/queue'"));
        assert!(r.text.contains("'tok123'"));
        assert_eq!(r.uri, "ui://physical/viewer");
        assert_eq!(r.mime_type, "text/html;profile=mcp-app");
        assert!(r.text.contains("ui/initialize"));
        let csp = r.meta.unwrap()["ui"]["csp"].clone();
        assert_eq!(csp["resourceDomains"], json!(["https://cdn.jsdelivr.net"]));
        assert_eq!(csp["connectDomains"], json!(["http://127.0.0.1:7878"]));
    }
}
