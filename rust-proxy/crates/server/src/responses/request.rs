use crate::error::AppError;
use axum::http::{HeaderMap, header};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use omniroute_core::types::{ChatCompletionRequest, CodexReplay};
use serde_json::{Value, json};

fn invalid() -> AppError {
    AppError::InvalidRequest("invalid or unsupported Responses input".into())
}

pub(crate) fn request(body: Value, headers: &HeaderMap) -> Result<ChatCompletionRequest, AppError> {
    if !body["previous_response_id"].is_null() || !body["conversation"].is_null() {
        return Err(AppError::InvalidRequest(
            "send full input history for stateless responses".into(),
        ));
    }
    let stream = match &body["stream"] {
        Value::Bool(enabled) => *enabled,
        Value::Null => headers
            .get_all(header::ACCEPT)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|s| s.split(','))
            .any(|mime| {
                mime.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("text/event-stream"))
            }),
        _ => return Err(invalid()),
    };
    let mut messages = Vec::new();
    let mut tools = Vec::new();
    if let Some(instructions) = body["instructions"].as_str().filter(|s| !s.is_empty()) {
        messages.push(json!({"role":"system","content":instructions}));
    }
    add_tools(&body["tools"], &mut tools)?;
    let replay = add_input(&body, &mut messages, &mut tools)?;
    let mut chat = json!({"model":body["model"],"stream":stream,"reasoning_effort":body["reasoning"]["effort"],"max_completion_tokens":body["max_output_tokens"]});
    chat["messages"] = Value::Array(messages);
    if stream {
        chat["stream_options"] = json!({"include_usage":true});
    }
    if !tools.is_empty() {
        chat["tools"] = Value::Array(tools);
    }
    if !body["tool_choice"].is_null() {
        let choice = &body["tool_choice"];
        chat["tool_choice"] = match choice.as_str() {
            Some("auto" | "none" | "required") => choice.clone(),
            None if choice["type"] == "function" && choice["name"].is_string() => {
                json!({"type":"function","function":{"name":choice["name"]}})
            }
            _ => return Err(invalid()),
        };
    }
    for field in [
        "temperature",
        "top_p",
        "parallel_tool_calls",
        "prompt_cache_key",
        "session_id",
        "conversation_id",
    ] {
        if !body[field].is_null() {
            chat[field] = body[field].clone();
        }
    }
    let format = &body["text"]["format"];
    match format["type"].as_str() {
        Some("json_schema") if format["schema"].is_object() => {
            let mut schema = json!({"name":format["name"].as_str().unwrap_or("response"),"schema":format["schema"]});
            for k in ["description", "strict"] {
                if !format[k].is_null() {
                    schema[k] = format[k].clone();
                }
            }
            chat["response_format"] = json!({"type":"json_schema","json_schema":schema});
        }
        Some("json_object") => chat["response_format"] = json!({"type":"json_object"}),
        Some("text") | None => (),
        _ => return Err(invalid()),
    }
    let mut request: ChatCompletionRequest = serde_json::from_value(chat).map_err(|_| invalid())?;
    if !replay.before_message.is_empty() {
        request.codex_replay = Some(replay.into());
    }
    Ok(request)
}

fn web_tool(tool: &Value) -> bool {
    matches!(
        tool["type"].as_str(),
        Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11")
    )
}

fn add_input(
    body: &Value,
    messages: &mut Vec<Value>,
    tools: &mut Vec<Value>,
) -> Result<CodexReplay, AppError> {
    let input = body.get("input").ok_or_else(invalid)?;
    let items = input
        .as_array()
        .map_or_else(|| std::slice::from_ref(input), Vec::as_slice);
    if items.is_empty() {
        messages.push(json!({"role":"user","content":"..."}));
    }
    let replay_search = input.is_array()
        && body.get("tools").is_none_or(Value::is_array)
        && body["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .is_some_and(|meta| meta["request_kind"] == "compaction")
        && items.iter().any(|item| item["type"] == "web_search_call");
    let mut replay = CodexReplay::default();
    if replay_search {
        replay.web_tools = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tool| web_tool(tool))
            .cloned()
            .collect();
    }
    for item in items {
        let opaque = matches!(
            item["type"].as_str(),
            Some("compaction" | "compaction_summary" | "context_compaction")
        ) && item["encrypted_content"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && !s.starts_with("ocx1:"));
        if opaque || (replay_search && item["type"] == "web_search_call") {
            replay.before_message.push((messages.len(), item.clone()));
            continue;
        }
        let boundary = replay
            .before_message
            .last()
            .is_some_and(|(index, _)| *index == messages.len());
        add_item(item, messages, tools, boundary)?;
    }
    Ok(replay)
}

fn add_tools(value: &Value, tools: &mut Vec<Value>) -> Result<(), AppError> {
    if value.is_null() {
        return Ok(());
    }
    for tool in value.as_array().ok_or_else(invalid)? {
        match tool["type"].as_str() {
            Some("function") => {
                let function = tool.get("function").unwrap_or(tool);
                tools.push(json!({"type":"function","function":function}));
            }
            Some("tool_search" | "image_generation" | "x_search") => (),
            _ if web_tool(tool) => (),
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

fn part(value: &Value) -> Result<Value, AppError> {
    match value["type"].as_str() {
        Some("input_text" | "output_text" | "text") => {
            Ok(json!({"type":"text","text":value["text"]}))
        }
        Some("refusal") => Ok(json!({"type":"text","text":value["refusal"]})),
        Some("input_image") => Ok(
            json!({"type":"image_url","image_url":{"url":value["image_url"],"detail":value["detail"]}}),
        ),
        Some("image_url") => Ok(value.clone()),
        _ => Err(invalid()),
    }
}

fn add_result(messages: &mut Vec<Value>, id: &Value, output: &Value) -> Result<(), AppError> {
    let mut images = Vec::new();
    let content = match output {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let mut text = Vec::new();
            for item in parts {
                match item["type"].as_str() {
                    Some("input_text" | "output_text") => {
                        if let Some(s) = item["text"].as_str().filter(|s| !s.is_empty()) {
                            text.push(s.to_owned());
                        }
                    }
                    Some("input_image") => {
                        images.push(part(item)?);
                        text.push(
                            "[Image omitted: not supported on Chat Completions tool results]"
                                .to_owned(),
                        );
                    }
                    _ => text.push(
                        item.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| item.to_string()),
                    ),
                }
            }
            text.join("\n")
        }
        _ => output.to_string(),
    };
    messages.push(
        json!({"role":"tool","tool_call_id":id.as_str().ok_or_else(invalid)?,"content":content}),
    );
    if !images.is_empty() {
        messages.push(json!({"role":"user","content":images}));
    }
    Ok(())
}

fn readable_summary(item: &Value) -> Result<String, AppError> {
    const PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";
    let encoded = item["encrypted_content"]
        .as_str()
        .and_then(|s| s.strip_prefix("ocx1:"))
        .ok_or_else(invalid)?;
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid())?;
    let summary = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    if summary
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .is_empty()
    {
        return Err(invalid());
    }
    Ok(format!("{PREFIX}\n\n{summary}"))
}

fn agent_text(item: &Value) -> Option<String> {
    if let Some(text) = item["content"].as_str().or_else(|| item["text"].as_str()) {
        return Some(text.to_owned());
    }
    let parts = item["content"]
        .as_array()?
        .iter()
        .map(|part| match part["type"].as_str() {
            Some("text" | "input_text" | "output_text") => part["text"].as_str(),
            _ => part.as_str(),
        })
        .collect::<Option<Vec<_>>>()?;
    Some(parts.join("\n"))
}

fn add_item(
    item: &Value,
    messages: &mut Vec<Value>,
    tools: &mut Vec<Value>,
    replay_boundary: bool,
) -> Result<(), AppError> {
    if let Some(text) = item.as_str() {
        messages.push(json!({"role":"user","content":if text.is_empty(){"..."}else{text}}));
        return Ok(());
    }
    match item["type"].as_str().unwrap_or("message") {
        "context_compaction"
            if item.get("id").is_none_or(Value::is_string)
                && item
                    .as_object()
                    .is_some_and(|obj| obj.keys().all(|k| matches!(k.as_str(), "id" | "type"))) => {
        }
        "compaction" | "compaction_summary" | "context_compaction" => {
            let text = readable_summary(item)?;
            messages.push(json!({"role":"user","content":[{"type":"text","text":text}]}));
        }
        kind if kind == "agent_message" || item["role"] == "agent_message" => {
            if let Some(text) = agent_text(item).filter(|s| !s.trim().is_empty()) {
                messages.push(json!({"role":"assistant","content":[{"type":"text","text":text}]}));
            }
        }
        "message" => {
            let role = match item["role"].as_str().unwrap_or("user") {
                "tool" => return add_result(messages, &item["tool_call_id"], &item["content"]),
                role => role,
            };
            let content = match item.get("content").or_else(|| item.get("text")) {
                Some(Value::Array(parts)) => {
                    Value::Array(parts.iter().map(part).collect::<Result<_, _>>()?)
                }
                Some(text @ Value::String(_)) => text.clone(),
                _ if role == "assistant" && item["tool_calls"].is_array() => Value::Null,
                _ => return Err(invalid()),
            };
            let mut msg = json!({"role":role,"content":content});
            if role == "assistant" && item["tool_calls"].is_array() {
                msg["tool_calls"] = item["tool_calls"].clone();
            }
            messages.push(msg);
        }
        "function_call" => {
            let Some(name) = item["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(());
            };
            let Some(id) = item["call_id"].as_str().filter(|s| !s.trim().is_empty()) else {
                return Ok(());
            };
            let args = match &item["arguments"] {
                Value::String(s) if serde_json::from_str::<Value>(s).is_ok() => s.clone(),
                Value::Null | Value::String(_) => "{}".into(),
                other => other.to_string(),
            };
            if replay_boundary || !messages.last().is_some_and(|m| m["role"] == "assistant") {
                messages.push(json!({"role":"assistant"}));
            }
            let msg = messages.last_mut().ok_or_else(invalid)?;
            if msg["tool_calls"].is_null() {
                msg["tool_calls"] = json!([]);
            }
            msg["tool_calls"]
                .as_array_mut()
                .ok_or_else(invalid)?
                .push(json!({"id":id,"type":"function","function":{"name":name,"arguments":args}}));
        }
        "function_call_output" => add_result(messages, &item["call_id"], &item["output"])?,
        "additional_tools" => add_tools(&item["tools"], tools)?,
        "reasoning" | "tool_search_call" | "tool_search_result" | "web_search_call" => (),
        _ => return Err(invalid()),
    }
    Ok(())
}
