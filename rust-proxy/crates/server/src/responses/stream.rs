use super::{Response, TextKind, function};
use axum::response::sse::Event;
use omniroute_core::types::{ChatCompletionChunk, ToolCallDelta};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_CALLS: usize = 128;
const MAX_ITEMS: usize = 1024;

#[derive(Default)]
struct Sequence(u64);

impl Sequence {
    fn event(&mut self, kind: &str, mut data: Value) -> Event {
        self.0 += 1;
        data["type"] = kind.into();
        data["sequence_number"] = self.0.into();
        Event::default().event(kind).data(data.to_string())
    }
}

struct Text {
    kind: TextKind,
    id: String,
    index: usize,
    content: String,
}

impl Text {
    fn fields(&self) -> Value {
        let mut fields = json!({"item_id":self.id,"output_index":self.index});
        fields[match self.kind {
            TextKind::Reasoning => "summary_index",
            TextKind::Message => "content_index",
        }] = 0.into();
        fields
    }

    fn part(&self, seq: &mut Sequence, done: bool) -> Event {
        let kind = match (self.kind, done) {
            (TextKind::Reasoning, false) => "response.reasoning_summary_part.added",
            (TextKind::Reasoning, true) => "response.reasoning_summary_part.done",
            (TextKind::Message, false) => "response.content_part.added",
            (TextKind::Message, true) => "response.content_part.done",
        };
        let mut data = self.fields();
        data["part"] = self.kind.part(&self.content);
        seq.event(kind, data)
    }

    fn text(&self, seq: &mut Sequence, delta: Option<&str>) -> Event {
        let kind = match (self.kind, delta) {
            (TextKind::Reasoning, Some(_)) => "response.reasoning_summary_text.delta",
            (TextKind::Reasoning, None) => "response.reasoning_summary_text.done",
            (TextKind::Message, Some(_)) => "response.output_text.delta",
            (TextKind::Message, None) => "response.output_text.done",
        };
        let mut data = self.fields();
        if self.kind == TextKind::Message {
            data["logprobs"] = json!([]);
        }
        if let Some(delta) = delta {
            data["delta"] = delta.into();
        } else {
            data["text"] = self.content.as_str().into();
        }
        seq.event(kind, data)
    }
}

#[derive(Default)]
struct Call {
    index: usize,
    id: String,
    name: String,
    args: String,
    added: bool,
}

impl Call {
    fn close(&self, seq: &mut Sequence, batch: &mut Vec<Event>) -> Value {
        let item = function(&self.id, &self.name, Some(&self.args));
        batch.push(seq.event(
            "response.function_call_arguments.done",
            json!({"item_id":item["id"],"output_index":self.index,"arguments":item["arguments"]}),
        ));
        batch.push(seq.event(
            "response.output_item.done",
            json!({"output_index":self.index,"item":item}),
        ));
        item
    }
}

pub(crate) struct Events {
    response: Response,
    seq: Sequence,
    active: Option<Text>,
    calls: BTreeMap<u32, Call>,
    remaining: usize,
}

impl Events {
    pub(crate) fn new(model: String) -> Self {
        Self {
            response: Response::new(model, chrono::Utc::now().timestamp()),
            seq: Sequence::default(),
            active: None,
            calls: BTreeMap::new(),
            remaining: MAX_BYTES,
        }
    }

    pub(crate) fn start(&mut self) -> [Event; 2] {
        [
            self.seq.event(
                "response.created",
                json!({"response":self.response.envelope("in_progress")}),
            ),
            self.keepalive(),
        ]
    }

    pub(crate) fn keepalive(&mut self) -> Event {
        self.seq.event(
            "response.in_progress",
            json!({"response":self.response.envelope("in_progress")}),
        )
    }

    pub(crate) fn error(&mut self, code: &str) -> Event {
        self.seq.event(
            "error",
            json!({"code":code,"message":"Upstream request failed","param":null}),
        )
    }

    fn reserve(&mut self) -> Option<usize> {
        let index = self.response.output.len();
        if index >= MAX_ITEMS {
            return None;
        }
        self.response.output.push(Value::Null);
        Some(index)
    }

    fn close_text(&mut self, batch: &mut Vec<Event>) {
        let Some(active) = self.active.take() else {
            return;
        };
        batch.push(active.text(&mut self.seq, None));
        batch.push(active.part(&mut self.seq, true));
        let item = active.kind.item(&active.id, Some(&active.content));
        batch.push(self.seq.event(
            "response.output_item.done",
            json!({"output_index":active.index,"item":item}),
        ));
        self.response.output[active.index] = item;
    }

    fn text(&mut self, kind: TextKind, delta: &str, batch: &mut Vec<Event>) -> Option<()> {
        self.remaining = self.remaining.checked_sub(delta.len())?;
        if !self.active.as_ref().is_some_and(|a| a.kind == kind) {
            self.close_text(batch);
            let index = self.reserve()?;
            let id = kind.id(&self.response, index);
            batch.push(self.seq.event(
                "response.output_item.added",
                json!({"output_index":index,"item":kind.item(&id,None)}),
            ));
            let active = Text {
                kind,
                id,
                index,
                content: String::new(),
            };
            batch.push(active.part(&mut self.seq, false));
            self.active = Some(active);
        }
        let active = self.active.as_mut()?;
        batch.push(active.text(&mut self.seq, Some(delta)));
        active.content.push_str(delta);
        Some(())
    }

    fn tool(&mut self, delta: ToolCallDelta, batch: &mut Vec<Event>) -> Option<()> {
        self.close_text(batch);
        if !self.calls.contains_key(&delta.index) {
            if self.calls.len() >= MAX_CALLS {
                return None;
            }
            let index = self.reserve()?;
            self.calls.insert(
                delta.index,
                Call {
                    index,
                    ..Default::default()
                },
            );
        }
        let call = self.calls.get_mut(&delta.index)?;
        let f = delta.function.unwrap_or_default();
        if let Some(id) = delta.id.filter(|s| !s.is_empty()) {
            if id.len() > 1024 {
                return None;
            }
            if !call.id.is_empty() && call.id != id {
                if call.added {
                    call.close(&mut self.seq, batch);
                }
                *call = Call {
                    index: call.index,
                    ..Default::default()
                };
            }
            call.id = id;
        }
        if let Some(name) = f.name.filter(|s| !s.is_empty()) {
            if name.len() > 1024 || (!call.name.is_empty() && call.name != name) {
                return None;
            }
            call.name = name;
        }
        let start = if call.added { call.args.len() } else { 0 };
        if let Some(s) = f.arguments {
            let fragment = s.strip_prefix(call.args.as_str()).unwrap_or(&s);
            self.remaining = self.remaining.checked_sub(fragment.len())?;
            call.args.push_str(fragment);
        }
        if !call.added {
            if call.id.is_empty() || call.name.is_empty() {
                return Some(());
            }
            batch.push(self.seq.event(
                "response.output_item.added",
                json!({"output_index":call.index,"item":function(&call.id,&call.name,None)}),
            ));
            call.added = true;
        }
        if call.args.len() > start {
            batch.push(self.seq.event("response.function_call_arguments.delta",json!({"output_index":call.index,"item_id":format!("fc_{}",call.id),"delta":&call.args[start..]})));
        }
        Some(())
    }

    pub(crate) fn push(&mut self, chunk: ChatCompletionChunk) -> Option<Vec<Event>> {
        if chunk.usage.is_some() {
            self.response.usage = chunk.usage;
        }
        let mut events = Vec::new();
        for choice in chunk.choices.into_iter().filter(|c| c.index == 0) {
            if choice.finish_reason.is_some() {
                self.response.finish = choice.finish_reason;
            }
            let d = choice.delta;
            for (kind, text) in [
                (TextKind::Reasoning, d.reasoning_content),
                (TextKind::Message, d.content),
            ] {
                if let Some(s) = text.filter(|s| !s.is_empty()) {
                    self.text(kind, &s, &mut events)?;
                }
            }
            for call in d.tool_calls.into_iter().flatten() {
                self.tool(call, &mut events)?;
            }
        }
        Some(events)
    }

    pub(crate) fn finish(&mut self) -> Option<Vec<Event>> {
        if self.calls.values().any(|call| !call.added) {
            return None;
        }
        let mut batch = Vec::new();
        self.close_text(&mut batch);
        for call in self.calls.values() {
            self.response.output[call.index] = call.close(&mut self.seq, &mut batch);
        }
        let (kind, response) = self.response.terminal();
        let mut data = json!({});
        data["response"] = response;
        batch.push(self.seq.event(kind, data));
        Some(batch)
    }
}
