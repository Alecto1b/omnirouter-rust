//! Incrementally frame SSE data. Keep arbitrary UTF-8 splits in bytes until a
//! complete line is available and never accumulate more than one bounded event.

const LIMIT: usize = 1 << 20;

#[derive(Default)]
pub struct Decoder {
    line: Vec<u8>,
    data: String,
    skip_lf: bool,
    has_data: bool,
}

impl Decoder {
    pub fn has_pending_data(&self) -> bool {
        self.has_data || self.line.starts_with(b"data:") || self.line == b"data"
    }

    pub fn push_byte(&mut self, byte: u8) -> Result<Option<String>, &'static str> {
        if self.skip_lf {
            self.skip_lf = false;
            if byte == b'\n' {
                return Ok(None);
            }
        }
        match byte {
            b'\n' | b'\r' => {
                self.skip_lf = byte == b'\r';
                if self.line.is_empty() {
                    return Ok(if std::mem::take(&mut self.has_data) {
                        Some(std::mem::take(&mut self.data))
                    } else {
                        None
                    });
                }
                let line =
                    std::str::from_utf8(&self.line).map_err(|_| "invalid UTF-8 in SSE line")?;
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                if field == "data" {
                    if self.has_data {
                        self.data.push('\n');
                    }
                    self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    self.has_data = true;
                }
                self.line.clear();
                Ok(None)
            }
            _ => {
                if self.line.len() + self.data.len() >= LIMIT {
                    return Err("upstream SSE event exceeds limit");
                }
                self.line.push(byte);
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_crlf_comments_multiline_and_split_utf8() {
        let mut parser = Decoder::default();
        let frames: Vec<_> = ":ping\r\ndata: hai 🚦\rdata: lagi\r\rdata: [DONE]\n\n"
            .bytes()
            .filter_map(|b| parser.push_byte(b).unwrap())
            .collect();
        assert_eq!(frames, ["hai 🚦\nlagi", "[DONE]"]);
    }
    #[test]
    fn bounds_unterminated_lines() {
        let mut parser = Decoder::default();
        for _ in 0..LIMIT {
            assert!(parser.push_byte(b'x').unwrap().is_none());
        }
        assert!(parser.push_byte(b'x').is_err());
    }
}
