//! Incremental Server-Sent Events decoder.
//!
//! It accepts LF, CRLF and lone-CR line endings, including a CRLF split across two chunks, joins
//! multiple `data:` lines with `\n`, ignores comments, and only dispatches events with a data
//! field. Lines are limited to 16 MiB and accumulated event data to 64 MiB so a hostile or broken
//! server can fail cleanly instead of exhausting memory.

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    /// The `event:` field, when present.
    pub event: Option<String>,
    /// The joined `data:` payload.
    pub data: String,
    /// The `retry:` field in milliseconds, when valid.
    pub retry_ms: Option<u64>,
}

/// The decoder.
#[derive(Debug, Default)]
pub struct SseDecoder {
    pending: Vec<u8>,
    skip_lf: bool,
    started: bool,
    event: Option<String>,
    data: Option<String>,
    retry_ms: Option<u64>,
}

const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 64 * 1024 * 1024;
const REUSABLE_LINE_BYTES: usize = 64 * 1024;

impl SseDecoder {
    /// A fresh decoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes and return every event completed by them.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, String> {
        let mut events = Vec::new();
        self.push_with(bytes, |event| {
            events.push(event);
            true
        })?;
        Ok(events)
    }

    /// Feed bytes, delivering each completed event before parsing the next one. Return false
    /// from `emit` to stop at that event boundary and discard the rest of this chunk. This lets
    /// a protocol terminator stop decoding before unrelated trailing bytes or framing errors.
    pub fn push_with(&mut self, bytes: &[u8], mut emit: impl FnMut(SseEvent) -> bool) -> Result<(), String> {
        let mut rest = bytes;
        while !rest.is_empty() {
            if self.skip_lf {
                self.skip_lf = false;
                if rest[0] == b'\n' {
                    rest = &rest[1..];
                    continue;
                }
            }
            // Scan only the new bytes, never the already-buffered part of a fragmented line.
            let end = rest.iter().position(|byte| matches!(byte, b'\r' | b'\n'));
            let segment = &rest[..end.unwrap_or(rest.len())];
            if self.pending.len().saturating_add(segment.len()) > MAX_LINE_BYTES {
                return Err("SSE line exceeds 16 MiB".into());
            }
            let Some(end) = end else {
                self.pending.extend_from_slice(segment);
                break;
            };
            let event = if self.pending.is_empty() {
                self.process_bytes(segment)?
            } else {
                self.pending.extend_from_slice(segment);
                let mut line = std::mem::take(&mut self.pending);
                let result = self.process_bytes(&line);
                // Reuse normal packet storage, not a one-off multi-MiB line
                // for the remaining lifetime of a long-running SSE session.
                if line.capacity() <= REUSABLE_LINE_BYTES {
                    line.clear();
                    self.pending = line;
                }
                result?
            };
            self.skip_lf = rest[end] == b'\r';
            rest = &rest[end + 1..];
            if let Some(event) = event
                && !emit(event)
            {
                break;
            }
        }
        Ok(())
    }

    /// Flush at end of stream. An event without a final blank line is not dispatched, per the
    /// SSE specification. A CR already terminated its line in `push`, even at a chunk boundary.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, String> {
        // EOF is also a connection boundary: discard all unfinished fields,
        // the CR/LF state and BOM detection before the next stream.
        *self = Self::default();
        Ok(Vec::new())
    }

    fn process_bytes(&mut self, bytes: &[u8]) -> Result<Option<SseEvent>, String> {
        let line = std::str::from_utf8(bytes).map_err(|_| "SSE line is not valid UTF-8".to_owned())?;
        let line = if !self.started {
            self.started = true;
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };
        self.process_line(line)
    }

    fn process_line(&mut self, line: &str) -> Result<Option<SseEvent>, String> {
        if line.is_empty() {
            return Ok(self.dispatch());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => {
                // One data line is by far the common case. Store exactly the payload:
                // appending a temporary newline doubles a full String's allocation.
                if let Some(data) = &mut self.data {
                    if data.len() + 1 + value.len() > MAX_EVENT_BYTES {
                        return Err("SSE event data exceeds 64 MiB".into());
                    }
                    data.reserve(1 + value.len());
                    data.push('\n');
                    data.push_str(value);
                } else {
                    // A single line is already bounded by MAX_LINE_BYTES.
                    self.data = Some(value.to_owned());
                }
            }
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                self.retry_ms = Some(value.parse::<u64>().unwrap_or(u64::MAX).min(86_400_000));
            }
            _ => {}
        }
        Ok(None)
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let data = self.data.take();
        let event = self.event.take();
        let retry_ms = self.retry_ms.take();
        // A missing data field differs from a present but empty data field.
        Some(SseEvent {
            event,
            data: data?,
            retry_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_lines_join_and_events_dispatch_on_blank_lines() {
        let mut d = SseDecoder::new();
        let events = d.push(b"event: message\ndata: {\"a\":1}\ndata: second\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, "{\"a\":1}\nsecond");
    }

    #[test]
    fn crlf_split_across_chunks_is_one_terminator() {
        let mut d = SseDecoder::new();
        assert!(d.push(b"data: one\r").unwrap().is_empty());
        let events = d.push(b"\n\r\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "one");
    }

    #[test]
    fn a_lone_cr_ends_a_line() {
        let mut d = SseDecoder::new();
        let mut events = d.push(b"data: one\r\r").unwrap();
        events.extend(d.finish().unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "one");
    }

    #[test]
    fn comments_and_empty_data_are_ignored() {
        let mut d = SseDecoder::new();
        assert!(d.push(b": keepalive\n\n").unwrap().is_empty());
        assert!(d.push(b"event: ping\n\n").unwrap().is_empty());
    }

    #[test]
    fn data_with_a_blank_value_is_an_empty_string() {
        let mut d = SseDecoder::new();
        let events = d.push(b"data:\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "");
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        let mut d = SseDecoder::new();
        assert!(d.push(b"data: \xff\n\n").is_err());
    }

    #[test]
    fn the_last_newline_is_stripped_once() {
        let mut d = SseDecoder::new();
        let events = d.push(b"data: a\ndata:\ndata: b\n\n").unwrap();
        assert_eq!(events[0].data, "a\n\nb");
    }

    #[test]
    fn empty_edge_lines_and_large_retry_values_survive_bytewise_delivery() {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for byte in b"retry: 18446744073709551616\r\ndata\ndata: x\ndata:\n\ndata\n\n".chunks(1) {
            events.extend(decoder.push(byte).unwrap());
        }
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "\nx\n");
        assert_eq!(events[0].retry_ms, Some(86_400_000));
        assert_eq!(events[1], SseEvent::default());
    }
    #[test]
    fn all_chunk_boundaries_preserve_utf8_bom_and_mixed_line_endings() {
        let input = "\u{feff}event: message\r\ndata: héllo 🌍\rdata: second\n\r\n".as_bytes();
        let expected = SseDecoder::new().push(input).unwrap();
        assert_eq!(expected[0].data, "héllo 🌍\nsecond");
        for split in 0..=input.len() {
            let mut decoder = SseDecoder::new();
            let mut actual = decoder.push(&input[..split]).unwrap();
            actual.extend(decoder.push(&input[split..]).unwrap());
            actual.extend(decoder.finish().unwrap());
            assert_eq!(actual, expected, "split at {split}");
        }
    }

    #[test]
    fn long_fragmented_lines_and_many_events_do_not_retain_the_stream() {
        let mut decoder = SseDecoder::new();
        decoder.push(b"data: ").unwrap();
        for _ in 0..32_000 {
            assert!(decoder.push(b"x").unwrap().is_empty());
        }
        assert_eq!(decoder.push(b"\n\n").unwrap()[0].data.len(), 32_000);
        for _ in 0..20_000 {
            assert_eq!(decoder.push(b"data: next\n\n").unwrap()[0].data, "next");
            assert!(decoder.pending.is_empty());
            assert!(decoder.data.is_none());
        }
    }

    #[test]
    fn oversized_unterminated_line_is_rejected_before_copying() {
        let mut decoder = SseDecoder::new();
        let bytes = vec![b'x'; MAX_LINE_BYTES + 1];
        assert!(decoder.push(&bytes).is_err());
        assert!(decoder.pending.is_empty());
    }

    #[test]
    fn a_reconnected_stream_does_not_inherit_any_unfinished_fields() {
        let mut decoder = SseDecoder::new();
        for partial in [
            b"retry: 100\nevent: stale\ndata: lost\r".as_slice(),
            b"data: unfinished\ndata: line",
        ] {
            assert!(decoder.push(partial).unwrap().is_empty());
            assert!(decoder.finish().unwrap().is_empty());
            let events = decoder.push("\u{feff}data: 新\r\n\r\n".as_bytes()).unwrap();
            assert_eq!(
                events,
                [SseEvent {
                    data: "新".into(),
                    ..Default::default()
                }]
            );
        }
    }

    #[test]
    fn a_large_fragmented_line_does_not_pin_its_scratch_buffer() {
        let mut decoder = SseDecoder::new();
        decoder.push(b"data: ").unwrap();
        let part = vec![b'x'; REUSABLE_LINE_BYTES];
        for _ in 0..16 {
            decoder.push(&part).unwrap();
        }
        let events = decoder.push(b"\n\ndata: small\n\n").unwrap();
        assert_eq!(events[0].data.len(), 16 * part.len());
        assert_eq!(events[1].data, "small");
        assert!(decoder.pending.capacity() <= REUSABLE_LINE_BYTES);
    }

    #[test]
    fn an_unterminated_event_is_not_dispatched_at_eof() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: truncated\n").unwrap().is_empty());
        assert!(decoder.finish().unwrap().is_empty());
    }

    #[test]
    fn event_delivery_stops_before_invalid_trailing_bytes() {
        let mut decoder = SseDecoder::new();
        let mut seen = Vec::new();
        decoder
            .push_with(b"data: done\r\n\r\ndata: \xff\n\n", |event| {
                seen.push(event.data);
                false
            })
            .unwrap();
        assert_eq!(seen, ["done"]);
        assert!(decoder.pending.is_empty());
    }

    #[test]
    fn earlier_events_are_delivered_before_a_later_framing_error() {
        let mut decoder = SseDecoder::new();
        let mut seen = Vec::new();
        let result = decoder.push_with(b"data: first\n\ndata: \xff\n\n", |event| {
            seen.push(event.data);
            true
        });
        assert!(result.is_err());
        assert_eq!(seen, ["first"]);
    }

    #[test]
    fn event_delivery_preserves_fragmentation_and_enforces_line_and_event_limits() {
        let input = b"data: first\r\n\r\ndata: second\n\n";
        for split in 0..=input.len() {
            let mut decoder = SseDecoder::new();
            let mut seen = Vec::new();
            for bytes in [&input[..split], &input[split..]] {
                decoder
                    .push_with(bytes, |event| {
                        seen.push(event.data);
                        true
                    })
                    .unwrap();
            }
            assert_eq!(seen, ["first", "second"], "split at {split}");
        }
        let mut decoder = SseDecoder::new();
        let oversized = vec![b'x'; MAX_LINE_BYTES + 1];
        assert!(decoder.push_with(&oversized, |_| true).is_err());
        // Exercise the aggregate cap with individually valid lines, not just one long line.
        let line = format!("data: {}\n", "x".repeat(MAX_LINE_BYTES - 6));
        let mut decoder = SseDecoder::new();
        for _ in 0..4 {
            decoder.push_with(line.as_bytes(), |_| true).unwrap();
        }
        assert!(decoder.push_with(line.as_bytes(), |_| true).is_err());
    }
}
