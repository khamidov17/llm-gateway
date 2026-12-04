//! Incremental Server-Sent Events parser.

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Feed raw bytes, get complete events. Handles `\n`, `\r\n` and chunk splits
/// in the middle of a line or a UTF-8 sequence.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buf[start..].iter().position(|b| *b == b'\n') {
            let end = start + pos;
            let mut line = &self.buf[start..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            let line = String::from_utf8_lossy(line).into_owned();
            start = end + 1;
            if line.is_empty() {
                if !self.data.is_empty() || self.event.is_some() {
                    out.push(SseEvent {
                        event: self.event.take(),
                        data: self.data.join("\n"),
                    });
                    self.data.clear();
                }
            } else if line.starts_with(':') {
                // comment / keep-alive
            } else {
                let (field, value) = match line.split_once(':') {
                    Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                    None => (line.as_str(), ""),
                };
                match field {
                    "data" => self.data.push(value.to_string()),
                    "event" => self.event = Some(value.to_string()),
                    _ => {}
                }
            }
        }
        self.buf.drain(..start);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_across_chunk_boundaries() {
        let mut p = SseParser::new();
        let mut evs = p.push(b"event: a\r\ndata: he");
        assert!(evs.is_empty());
        evs.extend(p.push(b"llo\r\n\r\ndata: x\ndata: y\n\n: ping\n\n"));
        assert_eq!(evs.len(), 2);
        assert_eq!(
            evs[0],
            SseEvent {
                event: Some("a".into()),
                data: "hello".into()
            }
        );
        assert_eq!(evs[1].data, "x\ny");
    }

    #[test]
    fn split_utf8() {
        let s = "data: héllo\n\n".as_bytes();
        let mut p = SseParser::new();
        let mut evs = p.push(&s[..8]);
        evs.extend(p.push(&s[8..]));
        assert_eq!(evs[0].data, "héllo");
    }
}
