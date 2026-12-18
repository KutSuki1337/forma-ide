//! Bounded NDJSON decoder: one line is buffered, no transcript is assembled.
use super::{End, Error, Limits, Statistics};
use serde_json::Value;

const MAX_FRAME_LINE: usize = 64 * 1024;
const MAX_RECORDS: usize = 4096;
const MAX_DISPLAYED_BYTES: usize = 128 * 1024;

pub(super) struct Stream<F> {
    limits: Limits,
    display: F,
    line: Vec<u8>,
    wire: usize,
    records: usize,
    visible: usize,
    final_record: Option<(End, Option<u64>, Option<u64>)>,
}
impl<F: FnMut(&str) -> Result<(), Error>> Stream<F> {
    pub fn new(limits: Limits, display: F) -> Self {
        Self {
            limits,
            display,
            line: Vec::new(),
            wire: 0,
            records: 0,
            visible: 0,
            final_record: None,
        }
    }
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), Error> {
        if chunk.len() > self.limits.max_wire_bytes - self.wire {
            return Err(Error::WireSize);
        }
        self.wire += chunk.len();
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            let (text, ended) = part
                .strip_suffix(b"\n")
                .map_or((part, false), |x| (x, true));
            if text.len() > MAX_FRAME_LINE - self.line.len() {
                return Err(Error::LineSize);
            }
            self.line.extend_from_slice(text);
            if ended {
                self.read_line()?;
            }
        }
        Ok(())
    }
    fn read_line(&mut self) -> Result<(), Error> {
        if self.records == MAX_RECORDS {
            return Err(Error::RecordCount);
        }
        self.records += 1;
        let line = std::mem::take(&mut self.line);
        let (first, last) = (
            line.iter().position(|b| !b.is_ascii_whitespace()),
            line.iter().rposition(|b| !b.is_ascii_whitespace()),
        );
        let outcome = if let (Some(first), Some(last)) = (first, last) {
            self.record(&line[first..=last])
        } else {
            Ok(())
        };
        self.line = line;
        self.line.clear();
        outcome
    }
    fn record(&mut self, line: &[u8]) -> Result<(), Error> {
        if self.final_record.is_some() {
            return Err(Error::ResponseFormat);
        }
        let v: Value = serde_json::from_slice(line).map_err(|_| Error::ResponseFormat)?;
        let object = v.as_object().ok_or(Error::ResponseFormat)?;
        if object.contains_key("error") {
            return Err(Error::ServerRejected);
        }
        if object.get("tool_calls").is_some_and(has_tools) {
            return Err(Error::ToolsDenied);
        }
        let done = object
            .get("done")
            .and_then(Value::as_bool)
            .ok_or(Error::ResponseFormat)?;
        let content = match object.get("message") {
            Some(Value::Object(msg)) => {
                if msg.get("role").and_then(Value::as_str) != Some("assistant")
                    || msg.get("tool_calls").is_some_and(has_tools)
                    || msg.get("images").is_some_and(has_tools)
                {
                    return Err(Error::ToolsDenied);
                }
                msg.get("content")
                    .and_then(Value::as_str)
                    .ok_or(Error::ResponseFormat)?
            }
            None if done => "",
            _ => return Err(Error::ResponseFormat),
        };
        if done {
            let inputs = opt_count(object.get("prompt_eval_count"))?;
            let outputs = opt_count(object.get("eval_count"))?;
            if outputs.is_some_and(|x| x > u64::from(self.limits.max_tokens)) {
                return Err(Error::TokenLimit);
            }
            let end = match object.get("done_reason").and_then(Value::as_str) {
                Some("stop") => End::Stop,
                Some("length") => End::Length,
                _ => End::Other,
            };
            self.final_record = Some((end, inputs, outputs));
        }
        if !content.is_empty() {
            let rendered = plain_text(content);
            if rendered.len() > MAX_DISPLAYED_BYTES - self.visible {
                return Err(Error::OutputSize);
            }
            (self.display)(&rendered)?;
            self.visible += rendered.len();
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<Statistics, Error> {
        // NDJSON normally ends with LF. A complete final JSON object without
        // LF is harmless; a torn object or a missing `done` is not success.
        if !self.line.is_empty() {
            self.read_line()?;
        }
        let (end, input_tokens, output_tokens) = self.final_record.ok_or(Error::Incomplete)?;
        if self.visible == 0 {
            return Err(Error::EmptyAnswer);
        }
        Ok(Statistics {
            end,
            input_tokens,
            output_tokens,
            displayed_bytes: self.visible,
        })
    }
}
fn has_tools(v: &Value) -> bool {
    !v.is_null() && !v.as_array().is_some_and(Vec::is_empty)
}
fn opt_count(value: Option<&Value>) -> Result<Option<u64>, Error> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or(Error::ResponseFormat),
    }
}
fn plain_text(text: &str) -> String {
    text.chars().map(|c|{
        if (c.is_control()&&!matches!(c,'\n'|'\t')) || matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'){'\u{fffd}'}else{c}
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_utf8_split_across_http_frames_and_displays_only_content() {
        let mut output = String::new();
        let mut parser = Stream::new(Limits::default(), |s: &str| {
            output.push_str(s);
            Ok(())
        });
        let sample="{\"done\":false,\"message\":{\"role\":\"assistant\",\"content\":\"北京 🦀\\u001b[0m\",\"thinking\":\"do not display\"}}\r\n{\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":5,\"eval_count\":7}";
        for byte in sample.as_bytes() {
            parser.push(std::slice::from_ref(byte)).unwrap();
        }
        let report = parser.finish().unwrap();
        assert_eq!(output, "北京 🦀�[0m");
        assert_eq!(report.output_tokens, Some(7));
        assert_eq!(report.end, End::Stop);
    }
    #[test]
    fn layer_limits_and_forbidden_tools_fail_closed() {
        let nop = |_: &str| Ok(());
        let make = |cap| {
            Stream::new(
                Limits {
                    max_wire_bytes: cap,
                    ..Limits::default()
                },
                nop,
            )
        };
        assert_eq!(make(8).push(b"bad frame"), Err(Error::WireSize));
        assert_eq!(
            make(200_000).push(&vec![b'a'; MAX_FRAME_LINE + 1]),
            Err(Error::LineSize)
        );
        assert_eq!(
            make(200_000).push(&vec![b'\n'; MAX_RECORDS + 1]),
            Err(Error::RecordCount)
        );
        assert_eq!(make(200_000).push(b"{\"done\":false,\"message\":{\"role\":\"assistant\",\"content\":\"x\",\"tool_calls\":[{}]}}\n"),Err(Error::ToolsDenied));
        assert_eq!(
            make(200_000).push(b"{\"error\":\"opaque provider error\"}\n"),
            Err(Error::ServerRejected)
        );
        assert_eq!(
            make(200_000).push(b"{\"done\":true,\"eval_count\":513}\n"),
            Err(Error::TokenLimit)
        );
        assert_eq!(make(200_000).finish(), Err(Error::Incomplete));
        let mut done = make(200_000);
        assert!(done.push(b"{\"done\":true}\n").is_ok());
        assert_eq!(done.finish(), Err(Error::EmptyAnswer));
    }
}
