use crate::native;
use omniroute_core::{error::UpstreamError, types::*};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use uuid::Uuid;

const CONVERSATION_NAMESPACE: Uuid = Uuid::from_u128(0x34f7193f_561d_4050_bc84_9547d953d6bf);
const DEFAULT_MAX_TOKENS: u32 = 32_000;

pub(super) struct Upstream {
    pub model: String,
    pub effort: Option<ReasoningEffort>,
}

pub(super) fn resolve(model: &str, req: &ChatCompletionRequest) -> Result<Upstream, UpstreamError> {
    if model.contains("[1m]") || model.ends_with("-agentic") || model == "auto-kiro" {
        return Err(native::invalid("unsupported Kiro model alias"));
    }
    let (base, suffix) = match model.strip_suffix("-thinking") {
        Some(b) => (b, true),
        None => (model, false),
    };
    let effort = req
        .reasoning_effort
        .or(suffix.then_some(ReasoningEffort::High));
    Ok(Upstream {
        model: dotted(base),
        effort,
    })
}

fn dotted(model: &str) -> String {
    let Some((head, minor)) = model.rsplit_once('-') else {
        return model.to_owned();
    };
    let Some((family, major)) = head.rsplit_once('-') else {
        return model.to_owned();
    };
    let digits = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
    };
    let family_ok = ["claude-opus", "claude-sonnet", "claude-haiku"].contains(&family)
        || family
            .strip_prefix("claude-3-")
            .is_some_and(|n| digits(n, 3));
    if family_ok && digits(major, 3) && digits(minor, 2) {
        format!("{head}.{minor}")
    } else {
        model.to_owned()
    }
}

pub(super) fn conversation_id(
    scope: Option<&str>,
    c: &ProviderConnection,
    req: &ChatCompletionRequest,
) -> Uuid {
    let first = req
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .and_then(|m| native::text(&m.content).ok())
        .unwrap_or_default();
    let first: String = first.chars().take(4000).collect();
    let seed = json!([scope.unwrap_or(""), c.id, first]).to_string();
    Uuid::new_v5(&CONVERSATION_NAMESPACE, seed.as_bytes())
}

fn effort_name(e: ReasoningEffort) -> &'static str {
    match e {
        ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

fn join_text(base: &mut Value, field: &str, extra: &str) {
    let combined = base[field].as_str().filter(|s| !s.is_empty()).map_or_else(
        || extra.to_owned(),
        |s| {
            if extra.is_empty() {
                s.into()
            } else {
                format!("{s}\n{extra}")
            }
        },
    );
    base[field] = json!(combined);
}
fn append(base: &mut Value, key: &str, mut a: Vec<Value>) {
    if a.is_empty() {
        return;
    }
    if let Some(existing) = base[key].as_array_mut() {
        existing.append(&mut a);
    } else {
        base[key] = Value::Array(a);
    }
}
fn user_turn(model: &str, content: &str) -> Value {
    json!({"userInputMessage":{"content":content,"modelId":model,"origin":"AI_EDITOR"}})
}

fn tool_result_ids(turn: Option<&Value>) -> HashSet<String> {
    turn.and_then(|t| t.pointer("/userInputMessage/userInputMessageContext/toolResults"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r["toolUseId"].as_str().map(str::to_owned))
        .collect()
}

/// Kiro rejects tool uses that are not answered by the very next user turn.
fn strip_unanswered_tool_uses(turns: &mut [Value]) {
    for i in 0..turns.len() {
        if turns[i].get("assistantResponseMessage").is_none() {
            continue;
        }
        let answered = tool_result_ids(turns.get(i + 1));
        let arm = &mut turns[i]["assistantResponseMessage"];
        let Some(uses) = arm.get_mut("toolUses").and_then(Value::as_array_mut) else {
            continue;
        };
        uses.retain(|u| {
            u["toolUseId"]
                .as_str()
                .is_some_and(|id| answered.contains(id))
        });
        if uses.is_empty()
            && let Some(o) = arm.as_object_mut()
        {
            o.remove("toolUses");
        }
        if arm["content"].as_str().is_some_and(str::is_empty) && arm.get("toolUses").is_none() {
            arm["content"] = json!("(empty)");
        }
    }
}

pub(super) fn body(
    c: &ProviderConnection,
    up: &Upstream,
    req: &ChatCompletionRequest,
    id: Uuid,
) -> Result<Value, UpstreamError> {
    let model = up.model.as_str();
    let images = model.contains("claude");
    let mut turns: Vec<Value> = vec![];
    let mut sys = Vec::new();
    let mut names = BTreeSet::new();
    let mut pending = HashSet::new();
    for m in &req.messages {
        if matches!(m.role, Role::System | Role::Developer) {
            sys.push(native::text(&m.content)?);
            continue;
        }
        if m.role == Role::Assistant {
            if turns
                .last()
                .is_some_and(|t| t.get("userInputMessage").is_some())
            {
                pending.clear();
            }
            let mut calls = Vec::new();
            for call in m.tool_calls.iter().flatten() {
                let args: Value = serde_json::from_str(&call.function.arguments)
                    .map_err(|_| native::invalid("invalid tool arguments"))?;
                pending.insert(call.id.as_str());
                names.insert(&call.function.name);
                calls.push(json!({"toolUseId":call.id,"name":call.function.name,"input":args}));
            }
            if turns.is_empty() {
                turns.push(user_turn(model, "(empty)"));
            }
            if turns
                .last()
                .is_none_or(|x| x.get("assistantResponseMessage").is_none())
            {
                turns.push(json!({"assistantResponseMessage":{"content":""}}));
            }
            let a = &mut turns.last_mut().expect("pushed")["assistantResponseMessage"];
            join_text(a, "content", &native::text(&m.content)?);
            append(a, "toolUses", calls);
            continue;
        }
        if turns
            .last()
            .is_none_or(|x| x.get("userInputMessage").is_none())
        {
            turns.push(user_turn(model, ""));
        }
        let u = &mut turns.last_mut().expect("pushed")["userInputMessage"];
        if m.role == Role::Tool {
            let result = native::text(&m.content)?;
            match m.tool_call_id.as_deref().filter(|id| pending.remove(*id)) {
                Some(id) => append(
                    &mut u["userInputMessageContext"],
                    "toolResults",
                    vec![json!({"toolUseId":id,"content":[{"text":result}],"status":"success"})],
                ),
                None => join_text(
                    u,
                    "content",
                    &format!(
                        "[Tool Result ({})]\n{result}",
                        m.tool_call_id.as_deref().unwrap_or("unknown")
                    ),
                ),
            }
            continue;
        }
        match &m.content {
            Some(MessageContent::Text(s)) => join_text(u, "content", s),
            Some(MessageContent::Parts(p)) => {
                for part in p {
                    match part {
                        ContentPart::Text { text } => join_text(u, "content", text),
                        ContentPart::ImageUrl { image_url } if images => {
                            let (mime, data) = native::data_image(&image_url.url)?;
                            append(
                                u,
                                "images",
                                vec![
                                    json!({"format":mime.trim_start_matches("image/"),"source":{"bytes":data}}),
                                ],
                            );
                        }
                        ContentPart::ImageUrl { .. } => {}
                    }
                }
            }
            None => {}
        }
    }
    if turns.is_empty() {
        return Err(native::invalid("Kiro requires input messages"));
    }
    if turns
        .last()
        .is_some_and(|v| v.get("userInputMessage").is_none())
    {
        turns.push(user_turn(model, "Continue"));
    }
    strip_unanswered_tool_uses(&mut turns);
    for t in &mut turns {
        let u = &mut t["userInputMessage"];
        if u.is_object() && u["content"].as_str().is_some_and(str::is_empty) {
            u["content"] = json!(
                if u.pointer("/userInputMessageContext/toolResults").is_some() {
                    ""
                } else {
                    "(empty)"
                }
            );
        }
    }
    if !sys.is_empty() {
        let u = &mut turns[0]["userInputMessage"];
        let old = u["content"].as_str().unwrap_or("");
        u["content"] = json!(format!(
            "<system-reminder>\n{}\n</system-reminder>\n\n{}",
            sys.join("\n\n"),
            old
        ));
    }
    let mut current = turns.pop().expect("non-empty");
    let mut specs = vec![];
    let mut docs = Vec::new();
    for Tool::Function { function: f } in req.tools.iter().flatten() {
        let fallback = format!("Tool: {}", f.name);
        let description = f
            .description
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or(&fallback);
        let description = if description.len() > 10_000 {
            docs.push(format!("## {}\n{}", f.name, description));
            format!("See Tool Documentation section for {}", f.name)
        } else {
            description.to_owned()
        };
        specs.push(json!({"toolSpecification":{"name":f.name,"description":description,"inputSchema":{"json":f.parameters.clone().unwrap_or_else(||json!({"type":"object","properties":{}}))}}}));
    }
    if specs.is_empty() {
        for name in names {
            specs.push(json!({"toolSpecification":{"name":name,"description":format!("Tool: {name}"),"inputSchema":{"json":{"type":"object","properties":{}}}}}));
        }
    }
    if !docs.is_empty() {
        let u = &mut current["userInputMessage"];
        let old = u["content"].as_str().unwrap_or("");
        u["content"] = json!(format!(
            "# Tool Documentation\n\n{}\n\n---\n\n{}",
            docs.join("\n\n"),
            old
        ));
    }
    if !specs.is_empty() {
        current["userInputMessage"]["userInputMessageContext"]["tools"] = json!(specs);
    }
    let mut b = json!({"conversationState":{"chatTriggerType":"MANUAL","conversationId":id.to_string(),"currentMessage":current,"history":turns}});
    if let Some(arn) = native::property(c, "profileArn").filter(|s| !s.is_empty()) {
        b["profileArn"] = json!(arn);
    }
    let max_tokens = req
        .max_completion_tokens
        .or(req.max_tokens)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    b["inferenceConfig"]["maxTokens"] = json!(max_tokens);
    if let Some(t) = req.temperature {
        b["inferenceConfig"]["temperature"] = json!(t);
    }
    if let Some(p) = req.top_p {
        b["inferenceConfig"]["topP"] = json!(p);
    }
    let Some(e) = up.effort.filter(|e| *e != ReasoningEffort::None) else {
        return Ok(b);
    };
    let effort = effort_name(e);
    let thinking = match model {
        "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => {
            b["additionalModelRequestFields"] = json!({"reasoning":{"effort":effort}});
            true
        }
        "claude-sonnet-5" | "claude-opus-5" => {
            b["additionalModelRequestFields"] = json!({
                "thinking":{"type":"adaptive","display":"summarized"},
                "output_config":{"effort":effort},
                "max_tokens":max_tokens.max(1024),
            });
            true
        }
        _ => false,
    };
    if thinking && let Some(cfg) = b["inferenceConfig"].as_object_mut() {
        cfg.remove("temperature");
        cfg.remove("topP");
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dashed_claude_versions_become_dotted() {
        assert_eq!(dotted("claude-opus-4-6"), "claude-opus-4.6");
        assert_eq!(dotted("claude-3-7-sonnet"), "claude-3-7-sonnet");
        assert_eq!(dotted("claude-sonnet-5"), "claude-sonnet-5");
        assert_eq!(dotted("claude-opus-5.5"), "claude-opus-5.5");
        assert_eq!(dotted("gpt-5-6"), "gpt-5-6");
    }
}
