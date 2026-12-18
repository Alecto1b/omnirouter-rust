use std::num::NonZeroUsize;
use std::sync::Mutex;

use lru::LruCache;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_CACHE_ENTRIES: usize = 2000;
const OPEN_TAG: &str = "<thinking>";
const CLOSE_TAG: &str = "</thinking>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineSegment {
    Content(String),
    Reasoning(String),
}

#[derive(Debug, Default)]
pub struct InlineThinkingSplitter {
    thinking_mode: bool,
    pending_tag: String,
}

impl InlineThinkingSplitter {
    pub fn split(&mut self, raw: &str) -> Vec<InlineSegment> {
        let mut segments = Vec::new();
        let mut text = String::with_capacity(self.pending_tag.len() + raw.len());
        text.push_str(&self.pending_tag);
        text.push_str(raw);
        self.pending_tag.clear();

        let mut rest = text.as_str();
        while !rest.is_empty() {
            let target = if self.thinking_mode {
                CLOSE_TAG
            } else {
                OPEN_TAG
            };
            if let Some(idx) = rest.find(target) {
                let before = &rest[..idx];
                if !before.is_empty() {
                    segments.push(self.segment(before));
                }
                self.thinking_mode = !self.thinking_mode;
                rest = &rest[idx + target.len()..];
            } else {
                let hold_from = find_partial_tag_start(rest, target);
                let flushable = &rest[..hold_from];
                if !flushable.is_empty() {
                    segments.push(self.segment(flushable));
                }
                self.pending_tag.push_str(&rest[hold_from..]);
                break;
            }
        }

        segments
    }

    pub fn flush(&mut self) -> Option<InlineSegment> {
        if self.pending_tag.is_empty() {
            return None;
        }
        let leftover = std::mem::take(&mut self.pending_tag);
        Some(if self.thinking_mode {
            InlineSegment::Reasoning(leftover)
        } else {
            InlineSegment::Content(leftover)
        })
    }

    fn segment(&self, text: &str) -> InlineSegment {
        if self.thinking_mode {
            InlineSegment::Reasoning(text.to_owned())
        } else {
            InlineSegment::Content(text.to_owned())
        }
    }
}

fn find_partial_tag_start(text: &str, target: &str) -> usize {
    let max_suffix = target.len().saturating_sub(1);
    let min_start = text.len().saturating_sub(max_suffix);
    for (idx, _) in text.char_indices() {
        if idx < min_start {
            continue;
        }
        let tail = &text[idx..];
        if !tail.is_empty() && target.starts_with(tail) {
            return idx;
        }
    }
    text.len()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningFields {
    pub text: String,
    pub signature: String,
    pub redacted: String,
}

pub fn extract_reasoning_fields(event_type: &str, payload: &Value) -> Option<ReasoningFields> {
    let obj = payload.as_object()?;
    let nested = obj
        .get("reasoningContentEvent")
        .and_then(Value::as_object)
        .unwrap_or(obj);

    let is_reasoning = event_type == "reasoningContentEvent"
        || nested.contains_key("reasoningText")
        || nested.contains_key("signature")
        || nested.contains_key("redactedContent")
        || nested.contains_key("reasoningContent");

    if !is_reasoning {
        return None;
    }

    let rt = nested.get("reasoningText");
    let text = if let Some(rt_obj) = rt.and_then(Value::as_object) {
        rt_obj
            .get("text")
            .or_else(|| rt_obj.get("Text"))
            .and_then(Value::as_str)
            .unwrap_or("")
    } else if let Some(s) = rt.and_then(Value::as_str) {
        s
    } else {
        nested.get("text").and_then(Value::as_str).unwrap_or("")
    };

    let signature = if let Some(rt_obj) = rt.and_then(Value::as_object) {
        rt_obj
            .get("signature")
            .or_else(|| rt_obj.get("Signature"))
            .and_then(Value::as_str)
            .unwrap_or("")
    } else {
        nested
            .get("signature")
            .or_else(|| nested.get("Signature"))
            .and_then(Value::as_str)
            .unwrap_or("")
    };

    let redacted = nested
        .get("redactedContent")
        .and_then(Value::as_str)
        .or_else(|| {
            nested
                .get("reasoningContent")
                .and_then(Value::as_object)
                .and_then(|rc| rc.get("redactedContent"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");

    Some(ReasoningFields {
        text: text.to_owned(),
        signature: signature.to_owned(),
        redacted: redacted.to_owned(),
    })
}

pub struct ThinkingPrepResult {
    pub original_payload: Value,
    pub injected_keys: Vec<String>,
    pub modified: bool,
}

pub struct ThinkingHistoryCache {
    cache: Mutex<LruCache<String, Value>>,
}

impl ThinkingHistoryCache {
    pub fn new() -> Self {
        Self::with_capacity(MAX_CACHE_ENTRIES)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).expect("non-zero cache capacity");
        Self {
            cache: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn prepare_payload(&self, payload: &mut Value) -> ThinkingPrepResult {
        let original_payload = payload.clone();
        let mut injected_keys = Vec::new();
        let mut modified = false;

        let has_adaptive_thinking = payload
            .pointer("/additionalModelRequestFields/thinking/type")
            .and_then(Value::as_str)
            == Some("adaptive");

        let conversation_id = payload
            .pointer("/conversationState/conversationId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        if let Some(current_user) = payload
            .pointer_mut("/conversationState/currentMessage/userInputMessage")
            .and_then(Value::as_object_mut)
        {
            let has_tool_results = current_user
                .get("userInputMessageContext")
                .and_then(Value::as_object)
                .and_then(|ctx| ctx.get("toolResults"))
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());

            if let Some(content) = current_user.get("content").and_then(Value::as_str) {
                let mut next_content = content.to_owned();
                if has_adaptive_thinking
                    && let Some(stripped) = strip_leading_thinking_tags(&next_content)
                {
                    next_content = stripped;
                }
                if has_tool_results {
                    let without_clock = strip_leading_clock_line(&next_content);
                    if without_clock.trim().is_empty() && !next_content.is_empty() {
                        next_content.clear();
                    }
                }
                if next_content != content {
                    current_user.insert("content".to_owned(), Value::String(next_content));
                    modified = true;
                }
            }
        }

        if let Some(history) = payload
            .pointer_mut("/conversationState/history")
            .and_then(Value::as_array_mut)
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            for entry in history {
                let Some(arm) = entry
                    .get_mut("assistantResponseMessage")
                    .and_then(Value::as_object_mut)
                else {
                    continue;
                };

                if !arm.contains_key("reasoningContent")
                    && let Some((key, value)) =
                        lookup_cached_reasoning(&mut guard, arm, &conversation_id)
                {
                    arm.insert("reasoningContent".to_owned(), value);
                    injected_keys.push(key);
                    modified = true;
                }

                let has_tool_uses = arm
                    .get("toolUses")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty());
                let is_empty_placeholder =
                    arm.get("content").and_then(Value::as_str) == Some("(empty)");
                if is_empty_placeholder && (has_tool_uses || arm.contains_key("reasoningContent")) {
                    arm.insert("content".to_owned(), Value::String(String::new()));
                    modified = true;
                }
            }
        }

        ThinkingPrepResult {
            original_payload,
            injected_keys,
            modified,
        }
    }

    pub fn record_turn(
        &self,
        conversation_id: &str,
        reasoning_text: &str,
        signature: &str,
        redacted: &str,
        tool_use_ids: &[String],
        assistant_text: &str,
    ) {
        let Some(entry) = build_reasoning_entry(reasoning_text, signature, redacted) else {
            return;
        };

        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for id in tool_use_ids {
            if !id.is_empty() && !conversation_id.is_empty() {
                guard.put(format!("conv:{conversation_id}:tool:{id}"), entry.clone());
            }
        }

        let trimmed = assistant_text.trim();
        if !conversation_id.is_empty() && !trimmed.is_empty() {
            let key = format!("conv:{conversation_id}:txt:{}", sha256_hex(trimmed));
            guard.put(key, entry);
        }
    }

    pub fn evict_keys(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            guard.pop(key);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Default for ThinkingHistoryCache {
    fn default() -> Self {
        Self::new()
    }
}

pub fn is_retryable_thinking_400(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("thinking_signature_invalid")
        || lower.contains("reasoningcontent")
        || lower.contains("signature")
        || lower.contains("improperly formed request")
}

fn build_reasoning_entry(reasoning_text: &str, signature: &str, redacted: &str) -> Option<Value> {
    if !signature.is_empty() && !reasoning_text.is_empty() {
        return Some(json!({
            "reasoningText": {
                "text": reasoning_text,
                "signature": signature,
            }
        }));
    }
    if !redacted.is_empty() {
        return Some(json!({
            "redactedContent": redacted,
        }));
    }
    None
}

fn lookup_cached_reasoning(
    cache: &mut LruCache<String, Value>,
    arm: &serde_json::Map<String, Value>,
    conversation_id: &str,
) -> Option<(String, Value)> {
    if let Some(tool_uses) = arm.get("toolUses").and_then(Value::as_array) {
        for tu in tool_uses {
            if let Some(id) = tu
                .get("toolUseId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if conversation_id.is_empty() {
                    continue;
                }
                let key = format!("conv:{conversation_id}:tool:{id}");
                if let Some(hit) = cache.get(&key) {
                    return Some((key, hit.clone()));
                }
            }
        }
    }

    let trimmed = arm
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !conversation_id.is_empty() && !trimmed.is_empty() && trimmed != "(empty)" {
        let key = format!("conv:{conversation_id}:txt:{}", sha256_hex(trimmed));
        if let Some(hit) = cache.get(&key) {
            return Some((key, hit.clone()));
        }
    }

    None
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn strip_leading_thinking_tags(content: &str) -> Option<String> {
    let trimmed = content.trim_start();
    let mode_tag = "<thinking_mode>enabled</thinking_mode>";
    if !trimmed
        .get(..mode_tag.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(mode_tag))
    {
        return None;
    }
    let after_mode = trimmed[mode_tag.len()..].trim_start();
    let max_open = "<max_thinking_length>";
    if !after_mode
        .get(..max_open.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(max_open))
    {
        return None;
    }
    let after_open = &after_mode[max_open.len()..];
    let digit_end = after_open
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(after_open.len());
    if digit_end == 0 {
        return None;
    }
    let after_digits = &after_open[digit_end..];
    let max_close = "</max_thinking_length>";
    if !after_digits
        .get(..max_close.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(max_close))
    {
        return None;
    }
    Some(after_digits[max_close.len()..].trim_start().to_owned())
}

fn strip_leading_clock_line(content: &str) -> &str {
    let trimmed = content.trim_start();
    let prefix = "[Context:";
    if !trimmed
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    {
        return content;
    }
    let after_prefix = trimmed[prefix.len()..].trim_start();
    let needle = "Current time is ";
    if !after_prefix
        .get(..needle.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(needle))
    {
        return content;
    }
    let Some(close_idx) = after_prefix.find(']') else {
        return content;
    };
    after_prefix[close_idx + 1..].trim_start()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_thinking_splitter_handles_split_tags_and_flush() {
        let mut splitter = InlineThinkingSplitter::default();
        let mut content = String::new();
        let mut reasoning = String::new();

        for chunk in ["hi <thin", "king>deep thought</th", "inking>answer <thi"] {
            for seg in splitter.split(chunk) {
                match seg {
                    InlineSegment::Content(s) => content.push_str(&s),
                    InlineSegment::Reasoning(s) => reasoning.push_str(&s),
                }
            }
        }
        if let Some(seg) = splitter.flush() {
            match seg {
                InlineSegment::Content(s) => content.push_str(&s),
                InlineSegment::Reasoning(s) => reasoning.push_str(&s),
            }
        }

        assert_eq!(reasoning, "deep thought");
        assert_eq!(content, "hi answer <thi");
    }

    #[test]
    fn thinking_history_cache_injects_by_tool_use_and_text_hash_and_evicts() {
        let cache = ThinkingHistoryCache::with_capacity(4);
        cache.record_turn(
            "conv-1",
            "plan step 1",
            "sig-tool-1",
            "",
            &["tu-1".to_owned()],
            "",
        );
        cache.record_turn(
            "conv-1",
            "plan step 2",
            "sig-text-2",
            "",
            &[],
            "Final assistant text",
        );

        let mut payload = json!({
            "additionalModelRequestFields": {
                "thinking": { "type": "adaptive", "display": "summarized" }
            },
            "conversationState": {
                "conversationId": "conv-1",
                "currentMessage": {
                    "userInputMessage": {
                        "content": "<thinking_mode>enabled</thinking_mode><max_thinking_length>32000</max_thinking_length>\n\n[Context: Current time is 2026-12-18T10:00:00Z]\n\n",
                        "userInputMessageContext": {
                            "toolResults": [{ "toolUseId": "tu-1", "content": [{ "text": "ok" }] }]
                        }
                    }
                },
                "history": [
                    {
                        "assistantResponseMessage": {
                            "content": "(empty)",
                            "toolUses": [{ "toolUseId": "tu-1", "name": "read", "input": {} }]
                        }
                    },
                    {
                        "assistantResponseMessage": {
                            "content": "Final assistant text"
                        }
                    }
                ]
            }
        });

        let prep = cache.prepare_payload(&mut payload);
        assert!(prep.modified);
        assert_eq!(prep.injected_keys.len(), 2);
        assert_eq!(
            payload.pointer("/conversationState/currentMessage/userInputMessage/content"),
            Some(&Value::String(String::new()))
        );
        assert_eq!(
            payload.pointer("/conversationState/history/0/assistantResponseMessage/content"),
            Some(&Value::String(String::new()))
        );
        assert_eq!(
            payload.pointer(
                "/conversationState/history/0/assistantResponseMessage/reasoningContent/reasoningText/signature"
            ),
            Some(&Value::String("sig-tool-1".to_owned()))
        );
        assert_eq!(
            payload.pointer(
                "/conversationState/history/1/assistantResponseMessage/reasoningContent/reasoningText/signature"
            ),
            Some(&Value::String("sig-text-2".to_owned()))
        );

        cache.evict_keys(&prep.injected_keys);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn retryable_400_detector_matches_expected_messages() {
        assert!(is_retryable_thinking_400("THINKING_SIGNATURE_INVALID"));
        assert!(is_retryable_thinking_400("Improperly formed request."));
        assert!(is_retryable_thinking_400("invalid reasoningContent field"));
        assert!(!is_retryable_thinking_400(
            "Invalid model. Please select a different model"
        ));
    }
}
