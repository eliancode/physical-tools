//! The tool registry and the one place permissions are enforced.

use crate::validate;
use crate::{Tool, ToolContext, ToolError};
use futures::FutureExt;
use physical_types::permissions::Decision;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

/// All the tools the agent can reach, by name.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a tool. Names are unique; a second tool with the same name is a programming error and is refused.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<&mut Self, ToolError> {
        let name = tool.name().to_string();
        if name.is_empty() {
            return Err(ToolError::Failed("a tool needs a name".into()));
        }
        if self.tools.contains_key(&name) {
            return Err(ToolError::Failed(format!(
                "a tool named `{name}` is already registered"
            )));
        }
        self.tools.insert(name, tool);
        Ok(self)
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// Tools sorted by name.
    pub fn tools(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// What `tools/list` shows: name, description, input schema, and annotations and `_meta` when a tool has them.
    pub fn describe(&self) -> Vec<Value> {
        self.tools()
            .map(|t| {
                let mut v = json!({
                    "name": t.name(),
                    "description": t.description(),
                    "inputSchema": t.input_schema(),
                });
                if let Some(a) = t.annotations() {
                    v["annotations"] = a;
                }
                if let Some(m) = t.meta() {
                    v["_meta"] = m;
                }
                v
            })
            .collect()
    }

    /// THE enforcement point. In order:
    ///
    /// 1. Unknown tool: an error that lists the tools that exist.
    /// 2. Input is checked against the tool's schema, so a malformed call is refused before anything else.
    /// 3. `ctx.permissions.decide(tool.capability())`: a capability that is not granted is refused with
    ///    [`ToolError::Denied`], and the tool does not run.
    ///
    /// The tool's `call` is never reached unless step 3 allowed it. A panic inside a tool is contained and
    /// reported as a failed call.
    pub async fn invoke(
        &self,
        ctx: &ToolContext,
        tool_name: &str,
        input: Value,
    ) -> Result<Value, ToolError> {
        let tool = self.tools.get(tool_name).ok_or_else(|| {
            ToolError::UnknownTool(format!(
                "There is no tool named `{tool_name}`. The tools that exist are: {}.",
                self.names().join(", ")
            ))
        })?;

        let input = if input.is_null() { json!({}) } else { input };
        let problems = validate::problems(&tool.input_schema(), &input);
        if !problems.is_empty() {
            return Err(ToolError::InvalidInput(format!(
                "The input to `{tool_name}` is not valid: {}. Fix these and call the tool again.",
                problems.join("; ")
            )));
        }

        let capability = tool.capability();
        if ctx.permissions.decide(capability) == Decision::Ask {
            let cap = name_of(&capability);
            let mode = name_of(&ctx.permissions.mode);
            return Err(ToolError::Denied(format!(
                "`{tool_name}` needs the `{cap}` capability, which this server's permission mode (`{mode}`) \
                 does not grant. The person sets the mode in the server config. Do not retry this call \
                 unchanged; tell the person what you wanted to do, or carry on without it."
            )));
        }

        match AssertUnwindSafe(tool.call(ctx, input)).catch_unwind().await {
            Ok(result) => result,
            Err(_) => {
                tracing::error!(tool = tool_name, "tool panicked");
                Err(ToolError::Failed(format!(
                    "`{tool_name}` failed with an internal error. Nothing was changed that you can rely on; \
                     tell the person if it keeps happening."
                )))
            }
        }
    }
}

/// The serde name of a unit enum value (`read_devices`, `plan`), as the config and the API spell it.
fn name_of<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        _ => "unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use async_trait::async_trait;
    use physical_types::permissions::{AutoPermissions, Capability, PermissionMode};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting {
        cap: Capability,
        calls: Arc<AtomicUsize>,
        panics: bool,
    }

    #[async_trait]
    impl Tool for Counting {
        fn name(&self) -> &str {
            "counting"
        }
        fn description(&self) -> &str {
            "test"
        }
        fn input_schema(&self) -> Value {
            json!({"type":"object","required":["x"],"properties":{"x":{"type":"string"}}})
        }
        fn capability(&self) -> Capability {
            self.cap
        }
        async fn call(&self, _ctx: &ToolContext, _input: Value) -> Result<Value, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.panics {
                panic!("boom");
            }
            Ok(json!({"ok": true}))
        }
    }

    fn registry(cap: Capability, panics: bool) -> (ToolRegistry, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut r = ToolRegistry::new();
        r.register(Arc::new(Counting {
            cap,
            calls: calls.clone(),
            panics,
        }))
        .unwrap();
        (r, calls)
    }

    #[tokio::test]
    async fn granted_capability_runs() {
        let (r, calls) = registry(Capability::Slice, false);
        let ctx = ctx_with(PermissionMode::Design, vec![]);
        let out = r.invoke(&ctx, "counting", json!({"x": "a"})).await.unwrap();
        assert_eq!(out, json!({"ok": true}));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ungranted_capability_is_refused_and_never_runs() {
        let (r, calls) = registry(Capability::Slice, false);
        let ctx = ctx_with(PermissionMode::Ask, vec![]);
        let err = r
            .invoke(&ctx, "counting", json!({"x": "a"}))
            .await
            .unwrap_err();
        match err {
            ToolError::Denied(m) => {
                assert!(m.contains("`counting` needs the `slice` capability"), "{m}");
                assert!(m.contains("(`ask`)"), "{m}");
                assert!(m.contains("server config"), "{m}");
            }
            other => panic!("expected Denied, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "refused call must not run");
    }

    #[tokio::test]
    async fn extra_capability_grants_it() {
        let (r, calls) = registry(Capability::Slice, false);
        let mut ctx = ctx_with(PermissionMode::Ask, vec![]);
        ctx.permissions = AutoPermissions {
            mode: PermissionMode::Ask,
            extra: [Capability::Slice].into(),
        };
        r.invoke(&ctx, "counting", json!({"x": "a"})).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_before_the_permission_check() {
        let (r, calls) = registry(Capability::Slice, false);
        let ctx = ctx_with(PermissionMode::Ask, vec![]);
        let err = r.invoke(&ctx, "counting", json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(m) if m.contains("input.x")));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unknown_tool_lists_the_real_ones() {
        let (r, _) = registry(Capability::Slice, false);
        let ctx = ctx_with(PermissionMode::Plan, vec![]);
        let err = r.invoke(&ctx, "start_print", json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::UnknownTool(m) if m.contains("counting")));
    }

    #[tokio::test]
    async fn a_panicking_tool_is_contained() {
        let (r, calls) = registry(Capability::ReadDevices, true);
        let ctx = ctx_with(PermissionMode::Ask, vec![]);
        let err = r
            .invoke(&ctx, "counting", json!({"x": "a"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Failed(m) if m.contains("internal error")));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn describe_lists_annotations_only_when_a_tool_has_them() {
        struct Read;
        #[async_trait]
        impl Tool for Read {
            fn name(&self) -> &str {
                "read"
            }
            fn description(&self) -> &str {
                "test"
            }
            fn input_schema(&self) -> Value {
                json!({"type": "object"})
            }
            fn capability(&self) -> Capability {
                Capability::ReadDevices
            }
            fn annotations(&self) -> Option<Value> {
                Some(json!({"readOnlyHint": true}))
            }
            async fn call(&self, _: &ToolContext, _: Value) -> Result<Value, ToolError> {
                Ok(json!({}))
            }
        }
        let mut r = ToolRegistry::new();
        r.register(Arc::new(Read)).unwrap();
        let (plain, _) = registry(Capability::Slice, false);
        let d = r.describe();
        assert_eq!(d[0]["annotations"], json!({"readOnlyHint": true}));
        assert!(d[0].get("_meta").is_none());
        assert!(plain.describe()[0].get("annotations").is_none());
    }

    #[test]
    fn duplicate_names_are_refused() {
        let (mut r, calls) = registry(Capability::Slice, false);
        let dup = Counting {
            cap: Capability::Slice,
            calls,
            panics: false,
        };
        assert!(r.register(Arc::new(dup)).is_err());
    }
}
