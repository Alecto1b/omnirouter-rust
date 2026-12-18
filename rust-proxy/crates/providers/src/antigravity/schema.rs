//! Matches the Node function-declaration path (not its response-schema path):
//! coerce a root object, inline only local refs, flatten unions, and prune keys
//! at schema nodes without deleting customer properties named after keywords.
use crate::native;
use omniroute_core::error::UpstreamError;
use serde_json::{Map, Value, json};
use std::collections::HashSet;

pub(super) fn sanitize(raw: &Value) -> Result<Value, UpstreamError> {
    let mut root = raw.as_object().cloned().unwrap_or_default();
    if root.get("type") != Some(&json!("object")) && !root.contains_key("$ref") {
        root.insert("type".into(), json!("object"));
        if !root.get("properties").is_some_and(Value::is_object) {
            root.insert("properties".into(), json!({}));
        }
    }
    let v = Value::Object(root);
    walk(&v, &v, 0, &mut 4096, &mut HashSet::new())
}
fn kind(s: &str, node: &Value) -> &'static str {
    match s.to_ascii_lowercase().as_str() {
        "string" | "str" | "bytes" => "string",
        "object" | "dict" | "map" => "object",
        "array" | "list" | "set" => "array",
        "integer" | "int" | "int32" | "int64" | "uint" | "uint32" | "uint64" => "integer",
        "number" | "float" | "double" => "number",
        "boolean" | "bool" => "boolean",
        _ if node.get("properties").is_some() => "object",
        _ if node.get("items").is_some() => "array",
        _ => "string",
    }
}
fn walk(
    node: &Value,
    root: &Value,
    depth: u8,
    budget: &mut usize,
    seen: &mut HashSet<String>,
) -> Result<Value, UpstreamError> {
    if depth > 32 || *budget == 0 {
        return Err(native::invalid("tool schema too complex"));
    }
    *budget -= 1;
    let raw = node
        .as_object()
        .ok_or_else(|| native::invalid("invalid tool schema"))?;
    if let Some(reference) = raw.get("$ref") {
        let path = reference
            .as_str()
            .and_then(|s| s.strip_prefix('#'))
            .filter(|s| s.starts_with("/$defs/") || s.starts_with("/definitions/"))
            .ok_or_else(|| native::invalid("unsupported schema reference"))?;
        if !seen.insert(path.to_owned()) {
            return Err(native::invalid("recursive tool schema"));
        }
        let r = walk(
            root.pointer(path)
                .ok_or_else(|| native::invalid("unknown schema reference"))?,
            root,
            depth + 1,
            budget,
            seen,
        );
        seen.remove(path);
        return r;
    }
    let mut props = Map::new();
    let mut required = Vec::new();
    let mut out = json!({});
    for (k, v) in raw {
        match k.as_str() {
            "type" => {
                let t = v
                    .as_str()
                    .or_else(|| {
                        v.as_array()
                            .and_then(|a| a.iter().filter_map(Value::as_str).find(|v| *v != "null"))
                    })
                    .unwrap_or("string");
                out["type"] = json!(kind(t, node));
            }
            "properties" => {
                if let Some(p) = v.as_object() {
                    for (name, s) in p {
                        props.insert(name.clone(), walk(s, root, depth + 1, budget, seen)?);
                    }
                }
            }
            "items" => {
                if v.is_object() {
                    out["items"] = walk(v, root, depth + 1, budget, seen)?;
                }
            }
            "required" => {
                if let Some(a) = v.as_array() {
                    required.extend(a.iter().filter_map(Value::as_str).map(str::to_owned));
                }
            }
            "description" | "minimum" | "maximum" | "pattern" | "nullable" => out[k] = v.clone(),
            "enum" | "const" => {
                if k == "const" && raw.contains_key("enum") {
                    continue;
                }
                let values = if k == "const" {
                    std::slice::from_ref(v)
                } else {
                    v.as_array().map(Vec::as_slice).unwrap_or(&[])
                };
                let vals: Vec<String> = values
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                if !vals.is_empty() {
                    out["enum"] = json!(vals);
                }
            }
            _ => {}
        }
    }
    if let Some(all) = raw.get("allOf").and_then(Value::as_array) {
        for node in all {
            let child = walk(node, root, depth + 1, budget, seen)?;
            if let Some(p) = child.get("properties").and_then(Value::as_object) {
                props.extend(p.clone());
            }
            if let Some(r) = child.get("required").and_then(Value::as_array) {
                required.extend(r.iter().filter_map(Value::as_str).map(str::to_owned));
            }
        }
    }
    if !props.is_empty() {
        if out.get("type").is_none() {
            out["type"] = json!("object");
        }
        let mut uniq = HashSet::new();
        required.retain(|s| props.contains_key(s) && uniq.insert(s.clone()));
        out["properties"] = Value::Object(props);
        if !required.is_empty() {
            out["required"] = json!(required);
        }
    }
    for k in ["anyOf", "oneOf"] {
        if let Some(a) = raw.get(k).and_then(Value::as_array) {
            let mut best_score = 0;
            let mut best = None;
            for candidate in a {
                if candidate["type"] == "null" || !candidate.is_object() {
                    continue;
                }
                let score =
                    if candidate["type"] == "object" || candidate.get("properties").is_some() {
                        3
                    } else if candidate["type"] == "array" || candidate.get("items").is_some() {
                        2
                    } else {
                        1
                    };
                if score > best_score {
                    best = Some(candidate);
                    best_score = score;
                }
            }
            if let Some(selected) = best {
                let child = walk(selected, root, depth + 1, budget, seen)?;
                out.as_object_mut()
                    .unwrap()
                    .extend(child.as_object().cloned().unwrap_or_default());
            }
        }
    }
    if out.get("enum").is_some() && out.get("type").is_none() {
        out["type"] = json!("string");
    }
    if out["type"] == "object"
        && out
            .get("properties")
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
    {
        out["properties"] = json!({"reason":{"type":"string","description":"Brief explanation of why you are calling this tool"}});
        out["required"] = json!(["reason"]);
    }
    if out["type"] == "array" && out.get("items").is_none() {
        out["items"] = json!({"type":"string"});
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn node_style_union_selection_and_required_dedup() {
        let s = json!({"type":"object","properties":{"a":{"oneOf":[{"type":"null"},{"type":"integer"},{"type":"list","maxItems":4}]},"b":{"enum":[3,""]}},"required":["a","missing","a"],"allOf":[{"properties":{"c":{"type":"float","minimum":0,"format":"number"}}}]});
        assert_eq!(
            sanitize(&s).unwrap(),
            json!({"type":"object","required":["a"],"properties":{"a":{"type":"integer"},"b":{"enum":["3"],"type":"string"},"c":{"type":"number","minimum":0}}})
        );
    }
    #[test]
    fn adds_expected_placeholder_for_missing_root_parameters() {
        let r = sanitize(&Value::Null).unwrap();
        assert_eq!(r["type"], "object");
        assert_eq!(r["required"], json!(["reason"]));
    }
}
