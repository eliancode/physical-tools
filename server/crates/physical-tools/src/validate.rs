//! A small, cheap JSON Schema check run before a tool is called (and before its permission is checked).
//!
//! It covers what the tools' own schemas use: `type`, `enum`, `required`, `properties` and `items`. It does not
//! try to be a full validator; the tools still parse their input strictly. The point is a clear message for a
//! weak model ("`quality` must be one of ...") instead of a bare deserialization error.

use serde_json::Value;

/// Returns every problem found, empty when the input fits the schema.
pub fn problems(schema: &Value, input: &Value) -> Vec<String> {
    let mut out = Vec::new();
    check(schema, input, "input", &mut out);
    out
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn matches_type(expected: &str, v: &Value) -> bool {
    match expected {
        "null" => v.is_null(),
        "boolean" => v.is_boolean(),
        "integer" => {
            v.is_i64()
                || v.is_u64()
                || v.as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        "number" => v.is_number(),
        "string" => v.is_string(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        _ => true,
    }
}

fn check(schema: &Value, v: &Value, path: &str, out: &mut Vec<String>) {
    if let Some(t) = schema.get("type") {
        let allowed: Vec<&str> = match t {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if !allowed.is_empty() && !allowed.iter().any(|t| matches_type(t, v)) {
            out.push(format!(
                "`{path}` must be of type {} but is {}",
                allowed.join(" or "),
                type_name(v)
            ));
            return;
        }
    }
    if let Some(Value::Array(options)) = schema.get("enum")
        && !options.contains(v)
    {
        let list: Vec<String> = options
            .iter()
            .map(|o| match o {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect();
        out.push(format!("`{path}` must be one of: {}", list.join(", ")));
        return;
    }
    if let Value::Object(map) = v {
        if let Some(Value::Array(req)) = schema.get("required") {
            for name in req.iter().filter_map(Value::as_str) {
                if map.get(name).is_none_or(Value::is_null) {
                    out.push(format!("`{path}.{name}` is required but missing"));
                }
            }
        }
        if let Some(Value::Object(props)) = schema.get("properties") {
            for (name, sub) in props {
                if let Some(value) = map.get(name)
                    && !value.is_null()
                {
                    check(sub, value, &format!("{path}.{name}"), out);
                }
            }
        }
    }
    if let (Some(items), Value::Array(list)) = (schema.get("items"), v) {
        for (i, item) in list.iter().enumerate() {
            check(items, item, &format!("{path}[{i}]"), out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "required": ["name", "quality"],
            "properties": {
                "name": {"type": "string"},
                "quality": {"type": "string", "enum": ["fine", "draft"]},
                "count": {"type": "integer"},
                "tags": {"type": "array", "items": {"type": "string"}},
            }
        })
    }

    #[test]
    fn accepts_valid_input() {
        assert!(
            problems(
                &schema(),
                &json!({"name": "x", "quality": "fine", "count": 3, "tags": ["a"]})
            )
            .is_empty()
        );
    }

    #[test]
    fn reports_missing_wrong_type_and_enum() {
        let p = problems(&schema(), &json!({"quality": "best", "count": "3"}));
        assert!(
            p.iter()
                .any(|m| m.contains("input.name") && m.contains("missing"))
        );
        assert!(
            p.iter()
                .any(|m| m.contains("input.quality") && m.contains("fine, draft"))
        );
        assert!(
            p.iter()
                .any(|m| m.contains("input.count") && m.contains("integer"))
        );
    }

    #[test]
    fn rejects_non_objects_and_checks_array_items() {
        assert!(!problems(&schema(), &json!("nope")).is_empty());
        let p = problems(
            &schema(),
            &json!({"name": "x", "quality": "fine", "tags": [1]}),
        );
        assert!(p.iter().any(|m| m.contains("tags[0]")));
    }
}
