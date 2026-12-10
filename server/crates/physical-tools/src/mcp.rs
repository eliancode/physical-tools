//! The MCP endpoint T3 Code connects to: one URL, `/mcp`.
//!
//! The minimal subset of MCP's "Streamable HTTP" transport: JSON-RPC 2.0 messages are POSTed and answered with
//! `application/json` (no SSE stream), notifications get `202 Accepted`, and `GET` is `405` (the server never
//! opens a stream of its own). Supported methods: `initialize`, `notifications/*`, `ping`, `tools/list`,
//! `tools/call`, `resources/list`, `resources/read`. Every tool call goes through [`ToolRegistry::invoke`], where
//! permissions are enforced; this module never decides anything about permissions.
//!
//! Resources are static: the server passes them to [`mcp_router`] at start-up.
//!
//! `GET /viewer/data` serves the pages of `preview_data` straight to the viewer app, for when its host cannot call
//! tools. It is the only route a web page may read (CORS), and a file is named by its sha256.
//!
//! A POST to `/mcp` must say `Content-Type: application/json`. A web page can only send that after a CORS preflight,
//! which `/mcp` never grants, so no page (the viewer included) can call tools behind the harness's back.

use crate::{ToolContext, ToolError, ToolRegistry};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// The protocol version offered when the client asks for one we do not know (the client then decides whether it
/// can go on).
const PROTOCOL_VERSION: &str = "2025-03-26";

/// Versions a client may ask for and get echoed back. The parts this endpoint uses (`initialize`, `ping`,
/// `tools/list`, `tools/call` with text content, `resources/*`) are the same in all of them.
const SUPPORTED_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// JSON-RPC error code for "resource not found" (MCP's reserved range).
const RESOURCE_NOT_FOUND: i64 = -32002;

/// A static resource the server offers to the client: text with a URI and a media type.
#[derive(Clone, Debug)]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    pub mime_type: String,
    pub text: String,
    pub meta: Option<Value>,
}

impl McpResource {
    /// The entry `resources/list` shows for this resource (no contents).
    fn listing(&self) -> Value {
        let mut v = json!({"uri": self.uri, "name": self.name, "mimeType": self.mime_type});
        if let Some(m) = &self.meta {
            v["_meta"] = m.clone();
        }
        v
    }

    /// The entry `resources/read` returns for this resource.
    fn contents(&self) -> Value {
        let mut v = json!({"uri": self.uri, "mimeType": self.mime_type, "text": self.text});
        if let Some(m) = &self.meta {
            v["_meta"] = m.clone();
        }
        v
    }
}

#[derive(Clone)]
struct McpState {
    registry: Arc<ToolRegistry>,
    ctx: Arc<ToolContext>,
    instructions: Arc<str>,
    resources: Arc<[McpResource]>,
}

/// The router for `/mcp`. Merge it into the server's router.
///
/// `instructions` is sent in the `initialize` result (MCP's server instructions: how to use this server).
/// `resources` are served by `resources/list` and `resources/read`.
pub fn mcp_router(
    registry: Arc<ToolRegistry>,
    ctx: ToolContext,
    instructions: String,
    resources: Vec<McpResource>,
) -> Router {
    Router::new()
        .route(
            "/mcp",
            post(handle_post)
                .get(method_not_allowed)
                .delete(method_not_allowed),
        )
        .route("/viewer/data", get(viewer_data))
        .with_state(McpState {
            registry,
            ctx: Arc::new(ctx),
            instructions: instructions.into(),
            resources: resources.into(),
        })
}

async fn method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    let mut resp = (status, body.to_string()).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

#[derive(Deserialize)]
struct ViewerQuery {
    kind: String,
    sha256: String,
    #[serde(default)]
    page: usize,
}

async fn viewer_data(State(st): State<McpState>, Query(q): Query<ViewerQuery>) -> Response {
    let input = json!({"kind": q.kind, "sha256": q.sha256, "page": q.page});
    let mut resp = match st.registry.invoke(&st.ctx, "preview_data", input).await {
        Ok(page) => json_response(StatusCode::OK, &page),
        Err(e) => json_response(StatusCode::NOT_FOUND, &json!({"error": e.to_string()})),
    };
    // The app's frame is sandboxed, so its origin is `null`.
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp
}

async fn handle_post(State(st): State<McpState>, headers: HeaderMap, body: Bytes) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &error_reply(Value::Null, -32600, "Content-Type must be application/json"),
        );
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &error_reply(Value::Null, -32700, &format!("parse error: {e}")),
            );
        }
    };

    match message {
        Value::Array(batch) => {
            if batch.is_empty() {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &error_reply(Value::Null, -32600, "empty batch"),
                );
            }
            let mut replies = vec![];
            for m in batch {
                if let Some(r) = handle_message(&st, m).await {
                    replies.push(r);
                }
            }
            if replies.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                json_response(StatusCode::OK, &Value::Array(replies))
            }
        }
        single => match handle_message(&st, single).await {
            Some(r) => json_response(StatusCode::OK, &r),
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

fn ok_reply(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Handle one JSON-RPC message. `None` means no reply is due (a notification or a client response).
async fn handle_message(st: &McpState, msg: Value) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(error_reply(
            Value::Null,
            -32600,
            "a message must be a JSON object",
        ));
    };
    let method = obj.get("method").and_then(Value::as_str);
    let id = obj.get("id").cloned();
    let Some(method) = method else {
        // A response to a request we never send, or garbage. Nothing to answer.
        return id.map(|id| error_reply(id, -32600, "missing method"));
    };
    // No id: a notification (`notifications/initialized`, `notifications/cancelled`...). Never replied to.
    let id = id?;
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    Some(match method {
        "initialize" => ok_reply(id, initialize_result(st, &params)),
        "ping" => ok_reply(id, json!({})),
        "tools/list" => ok_reply(id, json!({"tools": st.registry.describe()})),
        "tools/call" => match call_tool(st, &params).await {
            Ok(result) => ok_reply(id, result),
            Err(message) => error_reply(id, -32602, &message),
        },
        "resources/list" => ok_reply(
            id,
            json!({"resources": st.resources.iter().map(McpResource::listing).collect::<Vec<_>>()}),
        ),
        "resources/read" => match read_resource(st, &params) {
            Ok(result) => ok_reply(id, result),
            Err((code, message)) => error_reply(id, code, &message),
        },
        other => error_reply(id, -32601, &format!("method not found: {other}")),
    })
}

fn initialize_result(st: &McpState, params: &Value) -> Value {
    let wanted = params.get("protocolVersion").and_then(Value::as_str);
    let version = wanted
        .filter(|v| SUPPORTED_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}, "resources": {}},
        "serverInfo": {"name": "physical", "version": env!("CARGO_PKG_VERSION")},
        "instructions": st.instructions.as_ref(),
    })
}

fn read_resource(st: &McpState, params: &Value) -> Result<Value, (i64, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or((-32602, "resources/read needs params.uri".to_string()))?;
    st.resources
        .iter()
        .find(|r| r.uri == uri)
        .map(|r| json!({"contents": [r.contents()]}))
        .ok_or((RESOURCE_NOT_FOUND, format!("resource not found: {uri}")))
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// `Err` is a JSON-RPC protocol error (the request itself is malformed); tool failures are `Ok` results with
/// `isError: true`, which is what lets the model read them and react. A successful object result is also sent as
/// `structuredContent`.
async fn call_tool(st: &McpState, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("tools/call needs params.name")?;
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);

    Ok(match st.registry.invoke(&st.ctx, name, arguments).await {
        Ok(mut value) => {
            // A tool that returns a picture puts it under `image` ({mime_type, data}); it goes out as an MCP image
            // block so the model sees it, not as a megabyte of base64 text, and stays out of structuredContent.
            let image = value
                .as_object_mut()
                .filter(|o| {
                    o.get("image")
                        .is_some_and(|i| i["data"].is_string() && i["mime_type"].is_string())
                })
                .and_then(|o| o.remove("image"));
            // A tool only the viewer app calls gets its data as structuredContent alone; repeating megabytes of
            // geometry as text would only double the message.
            let app_only = st
                .registry
                .get(name)
                .and_then(|t| t.meta())
                .is_some_and(|m| m["ui"]["visibility"] == serde_json::json!(["app"]));
            let text = if app_only && value.is_object() {
                "Data for the viewer app (see structuredContent).".to_string()
            } else if let Value::String(s) = &value {
                // Plain text (the briefing) reads as text, not as a quoted JSON string.
                s.clone()
            } else {
                serde_json::to_string(&value).unwrap_or_else(|_| value.to_string())
            };
            let mut result = text_result(text, false);
            if let Some(image) = image {
                result["content"]
                    .as_array_mut()
                    .expect("text_result makes a content array")
                    .push(json!({"type": "image", "data": image["data"], "mimeType": image["mime_type"]}));
            }
            if value.is_object() {
                result["structuredContent"] = value;
            }
            result
        }
        Err(ToolError::Denied(msg)) => text_result(format!("DENIED. {msg}"), true),
        Err(e) => text_result(format!("ERROR. {e}"), true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use axum::body::Body;
    use axum::http::Request;
    use physical_store::BlobStore;
    use physical_types::permissions::PermissionMode;
    use tower::ServiceExt;

    const INSTRUCTIONS: &str = "TEST BRIEFING: use absolute paths.";

    fn resource() -> McpResource {
        McpResource {
            uri: "physical://briefing".into(),
            name: "briefing".into(),
            mime_type: "text/markdown".into(),
            text: "# Briefing\n".into(),
            meta: Some(json!({"audience": "agents"})),
        }
    }

    #[tokio::test]
    async fn a_post_a_web_page_could_send_without_asking_is_refused() {
        let r = rig(PermissionMode::Plan);
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();
        for content_type in [None, Some("text/plain")] {
            let mut req = Request::post("/mcp");
            if let Some(t) = content_type {
                req = req.header("content-type", t);
            }
            let resp = r
                .router
                .clone()
                .oneshot(req.body(Body::from(call.clone())).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
    }

    #[tokio::test]
    async fn the_viewer_can_read_preview_pages_over_http() {
        let r = rig(PermissionMode::Plan);
        let gcode = include_bytes!("../../physical-gcode/tests/fixtures/cube_cc2_pla.gcode");
        let blob = r
            .fixture
            .blobs
            .put(gcode.to_vec().into(), Some("cube.gcode".into()), None)
            .await
            .unwrap();
        let get = |uri: String| {
            r.router
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        };
        let resp = get(format!(
            "/viewer/data?kind=gcode&sha256={}&page=0",
            blob.sha256
        ))
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
            .await
            .unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(!page["layers"].as_array().unwrap().is_empty());

        let missing = get(format!("/viewer/data?kind=gcode&sha256={}", "0".repeat(64)))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    struct Rig {
        router: Router,
        fixture: Fixture,
    }

    fn rig(mode: PermissionMode) -> Rig {
        let fixture = Fixture::new();
        let router = mcp_router(
            Arc::new(fixture.registry()),
            fixture.ctx(mode),
            INSTRUCTIONS.into(),
            vec![resource()],
        );
        Rig { router, fixture }
    }

    async fn post(router: &Router, body: Value) -> (StatusCode, Option<Value>) {
        let resp = router
            .clone()
            .oneshot(
                Request::post("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).ok())
    }

    fn rpc(id: i64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[tokio::test]
    async fn initialize_sends_instructions_and_notifications_get_202() {
        let r = rig(PermissionMode::Ask);
        let (s, body) = post(
            &r.router,
            rpc(1, "initialize", json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let body = body.unwrap();
        assert_eq!(body["id"], 1);
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(body["result"]["instructions"], INSTRUCTIONS);
        assert_eq!(body["result"]["serverInfo"]["name"], "physical");
        assert_eq!(body["result"]["capabilities"]["tools"], json!({}));
        assert_eq!(body["result"]["capabilities"]["resources"], json!({}));

        let (_, body) = post(
            &r.router,
            rpc(2, "initialize", json!({"protocolVersion": "1999-01-01"})),
        )
        .await;
        assert_eq!(body.unwrap()["result"]["protocolVersion"], PROTOCOL_VERSION);

        let (s, body) = post(
            &r.router,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        assert_eq!((s, body), (StatusCode::ACCEPTED, None));

        let (_, body) = post(&r.router, rpc(3, "ping", json!({}))).await;
        assert_eq!(body.unwrap()["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_exposes_every_tool_with_a_schema_and_annotations() {
        let r = rig(PermissionMode::Ask);
        let (_, body) = post(&r.router, rpc(1, "tools/list", json!({}))).await;
        let tools = body.unwrap()["result"]["tools"].as_array().unwrap().clone();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"slice_model") && names.contains(&"file_print_request"));
        for t in &tools {
            assert!(t["description"].as_str().unwrap().len() > 80, "{t}");
            assert_eq!(t["inputSchema"]["type"], "object");
        }
        let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
        for read_only in [
            "list_devices",
            "printer_status",
            "queue_status",
            "list_filament",
            "list_presets",
        ] {
            assert_eq!(
                by_name(read_only)["annotations"],
                json!({"readOnlyHint": true}),
                "{read_only}"
            );
        }
        assert!(by_name("slice_model").get("annotations").is_none());
    }

    #[tokio::test]
    async fn resources_list_and_read_serve_the_registered_resource() {
        let r = rig(PermissionMode::Ask);
        let (_, body) = post(&r.router, rpc(1, "resources/list", json!({}))).await;
        let list = &body.unwrap()["result"]["resources"];
        assert_eq!(list[0]["uri"], "physical://briefing");
        assert_eq!(list[0]["mimeType"], "text/markdown");
        assert_eq!(list[0]["_meta"], json!({"audience": "agents"}));
        assert!(list[0].get("text").is_none(), "listing carries no contents");

        let (_, body) = post(
            &r.router,
            rpc(2, "resources/read", json!({"uri": "physical://briefing"})),
        )
        .await;
        let c = &body.unwrap()["result"]["contents"][0];
        assert_eq!(c["uri"], "physical://briefing");
        assert_eq!(c["text"], "# Briefing\n");
        assert_eq!(c["_meta"], json!({"audience": "agents"}));

        let (_, body) = post(
            &r.router,
            rpc(3, "resources/read", json!({"uri": "physical://nope"})),
        )
        .await;
        assert_eq!(body.unwrap()["error"]["code"], RESOURCE_NOT_FOUND);
    }

    #[tokio::test]
    async fn an_empty_resource_list_is_still_a_result() {
        let fixture = Fixture::new();
        let router = mcp_router(
            Arc::new(fixture.registry()),
            fixture.ctx(PermissionMode::Ask),
            INSTRUCTIONS.into(),
            vec![],
        );
        let (_, body) = post(&router, rpc(1, "resources/list", json!({}))).await;
        assert_eq!(body.unwrap()["result"], json!({"resources": []}));
    }

    #[tokio::test]
    async fn tools_call_returns_text_and_structured_content() {
        let r = rig(PermissionMode::Ask);
        let (s, body) = post(
            &r.router,
            rpc(
                7,
                "tools/call",
                json!({"name": "list_devices", "arguments": {}}),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let result = &body.unwrap()["result"];
        assert_eq!(result["isError"], false);
        let text = result["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["devices"][0]["device_id"], "dev_one");
        assert_eq!(
            result["structuredContent"]["devices"][0]["device_id"],
            "dev_one"
        );
    }

    #[tokio::test]
    async fn a_snapshot_is_sent_as_an_image_block_and_not_as_text() {
        let fixture = Fixture::new();
        let mut ctx = fixture.ctx(PermissionMode::Ask);
        ctx.permissions
            .extra
            .insert(physical_types::permissions::Capability::Camera);
        let router = mcp_router(
            Arc::new(fixture.registry()),
            ctx,
            INSTRUCTIONS.into(),
            vec![],
        );
        let (_, body) = post(
            &router,
            rpc(
                3,
                "tools/call",
                json!({"name": "printer_snapshot", "arguments": {}}),
            ),
        )
        .await;
        let result = &body.unwrap()["result"];
        assert_eq!(result["isError"], false);
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/jpeg");
        assert!(content[1]["data"].as_str().is_some_and(|d| !d.is_empty()));
        let text = content[0]["text"].as_str().unwrap();
        assert!(!text.contains("base64") && !text.contains(content[1]["data"].as_str().unwrap()));
        assert!(result["structuredContent"].get("image").is_none());
        assert_eq!(result["structuredContent"]["size_bytes"], 4);
    }

    #[tokio::test]
    async fn a_refused_call_says_which_mode_to_change_and_does_nothing() {
        let r = rig(PermissionMode::Ask);
        let args = sample_input(&r.fixture, "slice_model");
        let (_, body) = post(
            &r.router,
            rpc(
                1,
                "tools/call",
                json!({"name": "slice_model", "arguments": args}),
            ),
        )
        .await;
        let result = &body.unwrap()["result"];
        assert_eq!(result["isError"], true);
        assert!(result.get("structuredContent").is_none());
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("DENIED") && text.contains("`slice`") && text.contains("(`ask`)"),
            "{text}"
        );
        assert!(r.fixture.slicer.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_granted_call_runs() {
        let r = rig(PermissionMode::Plan);
        let args = sample_input(&r.fixture, "slice_model");
        let (_, body) = post(
            &r.router,
            rpc(
                1,
                "tools/call",
                json!({"name": "slice_model", "arguments": args}),
            ),
        )
        .await;
        assert_eq!(body.unwrap()["result"]["isError"], false);
        assert_eq!(r.fixture.slicer.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn bad_tool_calls_come_back_as_readable_errors() {
        let r = rig(PermissionMode::Plan);
        for (params, needle) in [
            (
                json!({"name": "arm_print", "arguments": {}}),
                "no tool named",
            ),
            (
                json!({"name": "slice_model", "arguments": {}}),
                "input.model_path",
            ),
        ] {
            let (_, body) = post(&r.router, rpc(1, "tools/call", params)).await;
            let result = &body.unwrap()["result"];
            assert_eq!(result["isError"], true);
            assert!(
                result["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(needle)
            );
        }
        let (_, body) = post(&r.router, rpc(1, "tools/call", json!({}))).await;
        assert_eq!(body.unwrap()["error"]["code"], -32602);
        let (_, body) = post(&r.router, rpc(1, "resources/read", json!({}))).await;
        assert_eq!(body.unwrap()["error"]["code"], -32602);
        let (_, body) = post(&r.router, rpc(1, "prompts/list", json!({}))).await;
        assert_eq!(body.unwrap()["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn get_is_405_and_garbage_is_a_parse_error_and_batches_work() {
        let r = rig(PermissionMode::Ask);
        let resp = r
            .router
            .clone()
            .oneshot(Request::get("/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        let resp = r
            .router
            .clone()
            .oneshot(
                Request::post("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from("{not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let (s, body) = post(
            &r.router,
            json!([rpc(1, "ping", json!({})), {"jsonrpc": "2.0", "method": "notifications/initialized"}, rpc(2, "tools/list", json!({}))]),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(body.unwrap().as_array().unwrap().len(), 2);
    }
}
