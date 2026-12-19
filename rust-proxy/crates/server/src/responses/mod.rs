mod request;
mod stream;

pub(crate) use request::request;
pub(crate) use stream::Events;

use crate::error::AppError;
use omniroute_core::{
    error::UpstreamError,
    types::{ChatCompletionResponse, FinishReason, Usage},
};
use serde_json::{Value, json};

struct Response {
    id: String,
    created: i64,
    model: String,
    output: Vec<Value>,
    usage: Option<Usage>,
    finish: Option<FinishReason>,
}

impl Response {
    fn new(model: String, created: i64) -> Self {
        Self {
            id: format!("resp_{}", uuid::Uuid::new_v4().simple()),
            created,
            model,
            output: vec![],
            usage: None,
            finish: None,
        }
    }

    fn envelope(&self, status: &str) -> Value {
        json!({"id":self.id,"object":"response","created_at":self.created,"model":self.model,
            "status":status,"background":false,"store":false,"error":null,"incomplete_details":null,"output":[]})
    }

    fn terminal(&mut self) -> (&'static str, Value) {
        let reason = match self.finish {
            Some(FinishReason::Length) => Some("max_output_tokens"),
            Some(FinishReason::ContentFilter) => Some("content_filter"),
            _ => None,
        };
        let mut response = self.envelope(if reason.is_some() {
            "incomplete"
        } else {
            "completed"
        });
        response["output"] = Value::Array(std::mem::take(&mut self.output));
        if let Some(u) = &self.usage {
            response["usage"] = json!({"input_tokens":u.prompt_tokens,"output_tokens":u.completion_tokens,"total_tokens":u.total_tokens,
                "input_tokens_details":{"cached_tokens":u.prompt_tokens_details.as_ref().map_or(0,|d|d.cached_tokens)},
                "output_tokens_details":{"reasoning_tokens":u.completion_tokens_details.as_ref().map_or(0,|d|d.reasoning_tokens)}});
        }
        if let Some(reason) = reason {
            response["incomplete_details"] = json!({"reason":reason});
            ("response.incomplete", response)
        } else {
            ("response.completed", response)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TextKind {
    Reasoning,
    Message,
}

impl TextKind {
    fn id(self, response: &Response, index: usize) -> String {
        let prefix = match self {
            Self::Reasoning => "rs",
            Self::Message => "msg",
        };
        format!("{prefix}_{}_{index}", response.id)
    }

    fn part(self, text: &str) -> Value {
        match self {
            Self::Reasoning => json!({"type":"summary_text","text":text}),
            Self::Message => {
                json!({"type":"output_text","text":text,"annotations":[],"logprobs":[]})
            }
        }
    }

    fn item(self, id: &str, text: Option<&str>) -> Value {
        let parts = text.map(|t| vec![self.part(t)]).unwrap_or_default();
        let status = if text.is_some() {
            "completed"
        } else {
            "in_progress"
        };
        match self {
            Self::Reasoning => json!({"id":id,"type":"reasoning","summary":parts,"status":status}),
            Self::Message => {
                json!({"id":id,"type":"message","role":"assistant","content":parts,"status":status})
            }
        }
    }
}

fn function(id: &str, name: &str, args: Option<&str>) -> Value {
    let arguments = match args {
        Some("") => "{}",
        Some(s) => s,
        None => "",
    };
    json!({"id":format!("fc_{id}"),"type":"function_call","call_id":id,"name":name,"arguments":arguments,
        "status":if args.is_some(){"completed"}else{"in_progress"}})
}

pub(crate) fn complete(model: String, chat: ChatCompletionResponse) -> Result<Value, AppError> {
    let choice = chat
        .choices
        .into_iter()
        .find(|c| c.index == 0)
        .ok_or_else(|| UpstreamError::Protocol("missing response choice".into()))?;
    let mut response = Response::new(model, chat.created);
    response.finish = choice.finish_reason;
    response.usage = chat.usage;
    let msg = choice.message;
    for (kind, text) in [
        (TextKind::Reasoning, msg.reasoning_content),
        (TextKind::Message, msg.content),
    ] {
        if let Some(text) = text.filter(|s| !s.is_empty()) {
            let id = kind.id(&response, response.output.len());
            response.output.push(kind.item(&id, Some(&text)));
        }
    }
    for call in msg.tool_calls.into_iter().flatten() {
        response.output.push(function(
            &call.id,
            &call.function.name,
            Some(&call.function.arguments),
        ));
    }
    Ok(response.terminal().1)
}
