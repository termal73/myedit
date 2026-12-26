//! Minimal Server-Sent Events parser (one line at a time).

/// One dispatched event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` field (empty when absent).
    pub event: String,
    /// `data:` lines joined with `\n`.
    pub data: String,
}

#[derive(Default)]
pub struct Parser {
    event: String,
    data: Vec<String>,
}

impl Parser {
    /// Feeds one line (without its terminator); returns an event when the
    /// line is the blank line that dispatches it.
    pub fn push_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            if self.data.is_empty() && self.event.is_empty() {
                return None;
            }
            let ev = SseEvent {
                event: std::mem::take(&mut self.event),
                data: std::mem::take(&mut self.data).join("\n"),
            };
            return Some(ev);
        }
        if line.starts_with(':') {
            return None; // comment
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        let mut p = Parser::default();
        let mut out = Vec::new();
        for l in [
            ": comentario",
            "event: content_block_delta",
            "data: {\"a\":1}",
            "",
            "",
            "data: uno",
            "data:dos",
            "",
        ] {
            out.extend(p.push_line(l));
        }
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].event, "content_block_delta");
        assert_eq!(out[0].data, "{\"a\":1}");
        assert_eq!(out[1].event, "");
        assert_eq!(out[1].data, "uno\ndos");
    }
}
