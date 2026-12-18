use crate::native;
use lru::LruCache;
use omniroute_core::{error::UpstreamError, types::*};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, num::NonZeroUsize, sync::Mutex};
use uuid::Uuid;

// Continuity for thinking-capable sessions is a map of transcript digests to
// opaque conversation IDs, *not* storage for private thoughts or signatures.
// Never share by tool ID / text globally. Anonymous callers never hit the cache.
type Key = ([u8; 32], [u8; 32]);
pub(super) struct PublicHistory(Mutex<LruCache<Key, Uuid>>);
impl Default for PublicHistory {
    fn default() -> Self {
        Self(Mutex::new(LruCache::new(NonZeroUsize::new(2000).unwrap())))
    }
}
fn digest(scope: &str, c: &ProviderConnection, model: &str, msg: &[ChatMessage]) -> [u8; 32] {
    let mut h = Sha256::new();
    for s in [scope, c.id.as_str(), model] {
        h.update(s.len().to_be_bytes());
        h.update(s.as_bytes());
    }
    for m in msg {
        let v = json!([m.role, m.content, m.name, m.tool_calls, m.tool_call_id]).to_string();
        h.update(v.len().to_be_bytes());
        h.update(v.as_bytes());
    }
    h.finalize().into()
}
impl PublicHistory {
    pub(super) fn start(
        &self,
        scope: Option<&str>,
        c: &ProviderConnection,
        model: &str,
        msg: &[ChatMessage],
    ) -> (Uuid, Option<[u8; 32]>) {
        let Some(scope) = scope else {
            return (Uuid::new_v4(), None);
        };
        let before = digest(scope, c, model, msg);
        if let Some((i, m)) = msg
            .iter()
            .enumerate()
            .rev()
            .find(|(_, m)| m.role == Role::Assistant)
            && m.tool_calls.as_ref().is_none_or(Vec::is_empty)
            && let Some(MessageContent::Text(t)) = &m.content
            && let Some(id) = self
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(
                    digest(scope, c, model, &msg[..i]),
                    Sha256::digest(t.as_bytes()).into(),
                ))
                .copied()
        {
            return (id, Some(before));
        }
        (Uuid::new_v4(), Some(before))
    }
    pub(super) fn remember(&self, before: [u8; 32], answer: [u8; 32], id: Uuid) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put((before, answer), id);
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
pub(super) fn body(
    c: &ProviderConnection,
    model: &str,
    req: &ChatCompletionRequest,
    id: Uuid,
) -> Result<Value, UpstreamError> {
    let mut turns: Vec<Value> = vec![];
    let mut sys = Vec::new();
    let mut prior = HashMap::new();
    for m in &req.messages {
        if matches!(m.role, Role::System | Role::Developer) {
            sys.push(native::text(&m.content)?);
            continue;
        }
        if m.role == Role::Assistant {
            let mut calls = Vec::new();
            for call in m.tool_calls.iter().flatten() {
                let args: Value = serde_json::from_str(&call.function.arguments)
                    .map_err(|_| native::invalid("invalid tool arguments"))?;
                prior.insert(call.id.as_str(), call.function.name.as_str());
                calls.push(json!({"toolUseId":call.id,"name":call.function.name,"input":args}));
            }
            if turns.is_empty() {
                turns.push(json!({"userInputMessage":{"content":"(empty)","modelId":model,"origin":"AI_EDITOR"}}));
            }
            if turns
                .last()
                .is_none_or(|x| x.get("assistantResponseMessage").is_none())
            {
                turns.push(json!({"assistantResponseMessage":{"content":""}}));
            }
            let a = &mut turns.last_mut().unwrap()["assistantResponseMessage"];
            join_text(a, "content", &native::text(&m.content)?);
            append(a, "toolUses", calls);
            continue;
        }
        if turns
            .last()
            .is_none_or(|x| x.get("userInputMessage").is_none())
        {
            turns.push(
                json!({"userInputMessage":{"content":"","modelId":model,"origin":"AI_EDITOR"}}),
            );
        }
        let u = &mut turns.last_mut().unwrap()["userInputMessage"];
        if m.role == Role::Tool {
            let id = m
                .tool_call_id
                .as_deref()
                .filter(|id| prior.contains_key(id))
                .ok_or_else(|| native::invalid("tool result has no matching tool call"))?;
            append(
                &mut u["userInputMessageContext"],
                "toolResults",
                vec![
                    json!({"toolUseId":id,"content":[{"text":native::text(&m.content)?}],"status":"success"}),
                ],
            );
        } else {
            match &m.content {
                Some(MessageContent::Text(s)) => join_text(u, "content", s),
                Some(MessageContent::Parts(p)) => {
                    for part in p {
                        match part {
                            ContentPart::Text { text } => join_text(u, "content", text),
                            ContentPart::ImageUrl { image_url } => {
                                let (mime, data) = native::data_image(&image_url.url)?;
                                append(
                                    u,
                                    "images",
                                    vec![
                                        json!({"format":mime.trim_start_matches("image/"),"source":{"bytes":data}}),
                                    ],
                                );
                            }
                        }
                    }
                }
                None => {}
            }
        }
    }
    if turns.is_empty() {
        return Err(native::invalid("Kiro requires input messages"));
    }
    if turns
        .last()
        .is_some_and(|v| v.get("userInputMessage").is_none())
    {
        turns.push(
            json!({"userInputMessage":{"content":"Continue","modelId":model,"origin":"AI_EDITOR"}}),
        );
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
    let mut current = turns.pop().unwrap();
    let mut specs = vec![];
    let mut docs = Vec::new();
    for Tool::Function { function: f } in req.tools.iter().flatten() {
        let description = f.description.as_deref().unwrap_or(&f.name);
        let description = if description.len() > 10_000 {
            docs.push(format!("{}:\n{}", f.name, description));
            f.name.as_str()
        } else {
            description
        };
        specs.push(json!({"toolSpecification":{"name":f.name,"description":description,"inputSchema":{"json":f.parameters.clone().unwrap_or_else(||json!({"type":"object","properties":{}}))}}}));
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
    if let Some(arn) = native::property(c, "profileArn") {
        b["profileArn"] = json!(arn);
    }
    if let Some(t) = req.temperature {
        b["inferenceConfig"]["temperature"] = json!(t);
    }
    if let Some(p) = req.top_p {
        b["inferenceConfig"]["topP"] = json!(p);
    }
    if let Some(n) = req.max_completion_tokens.or(req.max_tokens) {
        b["inferenceConfig"]["maxTokens"] = json!(n);
    }
    if let Some(e) = req.reasoning_effort.filter(|e| *e != ReasoningEffort::None) {
        match model {
            "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => {
                b["additionalModelRequestFields"]["reasoning"] = json!({"effort":e})
            }
            "claude-sonnet-5" | "claude-opus-5" => {
                b["additionalModelRequestFields"] = json!({"thinking":{"type":"adaptive","display":"summarized"},"output_config":{"effort":e}});
                if let Some(cfg) = b.get_mut("inferenceConfig").and_then(Value::as_object_mut) {
                    cfg.remove("temperature");
                    cfg.remove("topP");
                }
                if b.get("inferenceConfig")
                    .is_some_and(|cfg| cfg.as_object().is_some_and(serde_json::Map::is_empty))
                {
                    b.as_object_mut().unwrap().remove("inferenceConfig");
                }
            }
            _ => {}
        }
    }
    Ok(b)
}
