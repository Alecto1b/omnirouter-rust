use std::collections::HashMap;

use bytes::{Buf, BytesMut};
use serde_json::{Value, json};

const MIN_FRAME_LEN: usize = 16;
const MAX_FRAME_LEN: usize = 32 * 1024 * 1024;
const PRELUDE_LEN: usize = 12;
const TRAILING_CRC_LEN: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct EventFrame {
    pub headers: HashMap<String, String>,
    pub payload: Option<Value>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EventStreamError {
    #[error("frame length {0} out of valid bounds")]
    InvalidLength(usize),
    #[error("headers length {headers_len} exceeds frame length {total_len}")]
    InvalidHeadersLength {
        headers_len: usize,
        total_len: usize,
    },
    #[error("prelude CRC32 mismatch: expected {expected:#010x}, computed {computed:#010x}")]
    PreludeCrcMismatch { expected: u32, computed: u32 },
    #[error("message CRC32 mismatch: expected {expected:#010x}, computed {computed:#010x}")]
    MessageCrcMismatch { expected: u32, computed: u32 },
    #[error("malformed eventstream header at offset {0}")]
    MalformedHeader(usize),
}

pub struct EventStreamDecoder {
    buf: BytesMut,
}

impl EventStreamDecoder {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(8192),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<EventFrame>, EventStreamError> {
        if self.buf.len() < MIN_FRAME_LEN {
            return Ok(None);
        }

        let total_len =
            u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&total_len) {
            self.buf.clear();
            return Err(EventStreamError::InvalidLength(total_len));
        }

        if self.buf.len() < total_len {
            return Ok(None);
        }

        let frame_bytes = self.buf.split_to(total_len);
        parse_event_frame(&frame_bytes).map(Some)
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }
}

impl Default for EventStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

pub fn parse_event_frame(data: &[u8]) -> Result<EventFrame, EventStreamError> {
    if data.len() < MIN_FRAME_LEN || data.len() > MAX_FRAME_LEN {
        return Err(EventStreamError::InvalidLength(data.len()));
    }

    let total_len = read_u32_be(data, 0) as usize;
    let headers_len = read_u32_be(data, 4) as usize;
    let prelude_crc = read_u32_be(data, 8);

    if total_len != data.len() {
        return Err(EventStreamError::InvalidLength(total_len));
    }
    if PRELUDE_LEN.saturating_add(headers_len) > total_len - TRAILING_CRC_LEN {
        return Err(EventStreamError::InvalidHeadersLength {
            headers_len,
            total_len,
        });
    }

    let computed_prelude = crc32fast::hash(&data[..8]);
    if prelude_crc != computed_prelude {
        return Err(EventStreamError::PreludeCrcMismatch {
            expected: prelude_crc,
            computed: computed_prelude,
        });
    }

    let message_crc_offset = total_len - TRAILING_CRC_LEN;
    let message_crc = read_u32_be(data, message_crc_offset);
    let computed_message = crc32fast::hash(&data[..message_crc_offset]);
    if message_crc != computed_message {
        return Err(EventStreamError::MessageCrcMismatch {
            expected: message_crc,
            computed: computed_message,
        });
    }

    let headers = parse_headers(&data[PRELUDE_LEN..PRELUDE_LEN + headers_len])?;
    let payload_slice = &data[PRELUDE_LEN + headers_len..message_crc_offset];
    let payload = parse_payload(payload_slice);

    Ok(EventFrame { headers, payload })
}

fn parse_headers(mut slice: &[u8]) -> Result<HashMap<String, String>, EventStreamError> {
    let mut headers = HashMap::new();
    let initial_len = slice.len();

    while !slice.is_empty() {
        let offset = initial_len - slice.len();
        let name_len = slice.get_u8() as usize;
        if slice.len() < name_len + 1 {
            return Err(EventStreamError::MalformedHeader(offset));
        }

        let name = String::from_utf8_lossy(&slice[..name_len]).into_owned();
        slice.advance(name_len);
        let value_type = slice.get_u8();

        match value_type {
            0 | 1 => {}
            2 => advance_checked(&mut slice, 1, offset)?,
            3 => advance_checked(&mut slice, 2, offset)?,
            4 => advance_checked(&mut slice, 4, offset)?,
            5 | 8 => advance_checked(&mut slice, 8, offset)?,
            6 => {
                if slice.len() < 2 {
                    return Err(EventStreamError::MalformedHeader(offset));
                }
                let len = slice.get_u16() as usize;
                advance_checked(&mut slice, len, offset)?;
            }
            7 => {
                if slice.len() < 2 {
                    return Err(EventStreamError::MalformedHeader(offset));
                }
                let len = slice.get_u16() as usize;
                if slice.len() < len {
                    return Err(EventStreamError::MalformedHeader(offset));
                }
                let value = String::from_utf8_lossy(&slice[..len]).into_owned();
                slice.advance(len);
                headers.insert(name, value);
            }
            9 => advance_checked(&mut slice, 16, offset)?,
            _ => return Err(EventStreamError::MalformedHeader(offset)),
        }
    }

    Ok(headers)
}

fn advance_checked(slice: &mut &[u8], count: usize, offset: usize) -> Result<(), EventStreamError> {
    if slice.len() < count {
        return Err(EventStreamError::MalformedHeader(offset));
    }
    slice.advance(count);
    Ok(())
}

fn parse_payload(payload_slice: &[u8]) -> Option<Value> {
    if payload_slice.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(payload_slice);
    if text.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(val) => Some(val),
        Err(_) => Some(json!({ "raw": text.into_owned() })),
    }
}

fn read_u32_be(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

#[cfg(test)]
pub fn encode_event_frame(headers: &[(&str, &str)], payload: Option<&Value>) -> Vec<u8> {
    let mut header_bytes = Vec::new();
    for (name, value) in headers {
        let name_bytes = name.as_bytes();
        let val_bytes = value.as_bytes();
        header_bytes.push(name_bytes.len() as u8);
        header_bytes.extend_from_slice(name_bytes);
        header_bytes.push(7);
        header_bytes.extend_from_slice(&(val_bytes.len() as u16).to_be_bytes());
        header_bytes.extend_from_slice(val_bytes);
    }

    let payload_bytes = payload
        .map(|v| serde_json::to_vec(v).expect("serialize test payload"))
        .unwrap_or_default();

    let total_len =
        (PRELUDE_LEN + header_bytes.len() + payload_bytes.len() + TRAILING_CRC_LEN) as u32;
    let headers_len = header_bytes.len() as u32;

    let mut frame = Vec::with_capacity(total_len as usize);
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32fast::hash(&frame[..8]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(&payload_bytes);
    let message_crc = crc32fast::hash(&frame);
    frame.extend_from_slice(&message_crc.to_be_bytes());
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_single_frame() {
        let payload = json!({ "content": "hello world" });
        let encoded = encode_event_frame(
            &[
                (":event-type", "assistantResponseEvent"),
                (":message-type", "event"),
            ],
            Some(&payload),
        );
        let frame = parse_event_frame(&encoded).expect("valid frame");
        assert_eq!(
            frame.headers.get(":event-type").map(String::as_str),
            Some("assistantResponseEvent")
        );
        assert_eq!(frame.payload, Some(payload));
    }

    #[test]
    fn streaming_decoder_handles_partial_and_multi_frame_chunks() {
        let f1 = encode_event_frame(
            &[(":event-type", "assistantResponseEvent")],
            Some(&json!({ "content": "part1" })),
        );
        let f2 = encode_event_frame(
            &[(":event-type", "messageStopEvent")],
            Some(&json!({ "stopReason": "end_turn" })),
        );
        let mut combined = Vec::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&f2);

        let mut decoder = EventStreamDecoder::new();
        let mut decoded = Vec::new();
        for chunk in combined.chunks(5) {
            decoder.push(chunk);
            while let Some(frame) = decoder.next_frame().expect("decode") {
                decoded.push(frame);
            }
        }

        assert_eq!(decoded.len(), 2);
        assert_eq!(
            decoded[0]
                .payload
                .as_ref()
                .and_then(|v| v.get("content"))
                .and_then(Value::as_str),
            Some("part1")
        );
        assert_eq!(
            decoded[1].headers.get(":event-type").map(String::as_str),
            Some("messageStopEvent")
        );
        assert_eq!(decoder.len(), 0);
    }

    #[test]
    fn rejects_prelude_and_message_crc_corruption() {
        let mut bad_prelude = encode_event_frame(
            &[(":event-type", "assistantResponseEvent")],
            Some(&json!({ "content": "ok" })),
        );
        bad_prelude[8] ^= 0xff;
        assert!(matches!(
            parse_event_frame(&bad_prelude),
            Err(EventStreamError::PreludeCrcMismatch { .. })
        ));

        let mut bad_message = encode_event_frame(
            &[(":event-type", "assistantResponseEvent")],
            Some(&json!({ "content": "ok" })),
        );
        let last = bad_message.len() - 1;
        bad_message[last] ^= 0x01;
        assert!(matches!(
            parse_event_frame(&bad_message),
            Err(EventStreamError::MessageCrcMismatch { .. })
        ));
    }

    #[test]
    fn skips_non_string_typed_headers() {
        let mut header_bytes = Vec::new();
        header_bytes.push(4);
        header_bytes.extend_from_slice(b"flag");
        header_bytes.push(0);

        header_bytes.push(3);
        header_bytes.extend_from_slice(b"num");
        header_bytes.push(4);
        header_bytes.extend_from_slice(&42i32.to_be_bytes());

        let name = b":event-type";
        let val = b"metricsEvent";
        header_bytes.push(name.len() as u8);
        header_bytes.extend_from_slice(name);
        header_bytes.push(7);
        header_bytes.extend_from_slice(&(val.len() as u16).to_be_bytes());
        header_bytes.extend_from_slice(val);

        let payload = br#"{"inputTokens":12,"outputTokens":34}"#;
        let total_len =
            (PRELUDE_LEN + header_bytes.len() + payload.len() + TRAILING_CRC_LEN) as u32;
        let mut frame = Vec::new();
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
        frame.extend_from_slice(&crc32fast::hash(&frame[..8]).to_be_bytes());
        frame.extend_from_slice(&header_bytes);
        frame.extend_from_slice(payload);
        frame.extend_from_slice(&crc32fast::hash(&frame).to_be_bytes());

        let parsed = parse_event_frame(&frame).expect("valid mixed headers");
        assert_eq!(
            parsed.headers.get(":event-type").map(String::as_str),
            Some("metricsEvent")
        );
        assert_eq!(
            parsed
                .payload
                .as_ref()
                .and_then(|v| v.get("inputTokens"))
                .and_then(Value::as_u64),
            Some(12)
        );
    }
}
