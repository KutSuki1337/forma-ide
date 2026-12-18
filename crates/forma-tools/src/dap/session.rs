use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::frame::invalid;
use super::transport::Transport;

const MAX_PENDING: usize = 2;
const MAX_EVENT_COUNT: usize = 64;
const OUTPUT_BYTES: usize = 128 * 1024;
const MAX_OUTPUT_EVENTS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputChannel {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DebugOutput {
    pub channel: OutputChannel,
    pub text: String,
}

struct Pending {
    id: u64,
    command: &'static str,
}

pub(super) struct Session {
    transport: Transport,
    deadline: Duration,
    next_seq: u64,
    outstanding: Vec<Pending>,
    answers: BTreeMap<u64, Value>,
    events: VecDeque<(String, Value)>,
    output: VecDeque<DebugOutput>,
    output_bytes: usize,
    dropped_output: usize,
    pub(super) terminated: bool,
    pub(super) exit_code: Option<i32>,
}

impl Session {
    pub(super) fn new(transport: Transport, deadline: Duration) -> Self {
        Self {
            transport,
            deadline,
            next_seq: 1,
            outstanding: Vec::new(),
            answers: BTreeMap::new(),
            events: VecDeque::new(),
            output: VecDeque::new(),
            output_bytes: 0,
            dropped_output: 0,
            terminated: false,
            exit_code: None,
        }
    }

    fn next_id(&mut self) -> io::Result<u64> {
        let n = self.next_seq;
        self.next_seq = n
            .checked_add(1)
            .ok_or_else(|| invalid("DAP sequence exhausted"))?;
        Ok(n)
    }

    pub(super) fn start_request(&mut self, command: &'static str, args: Value) -> io::Result<u64> {
        if self.outstanding.len() >= MAX_PENDING {
            return Err(invalid("too many pending debug adapter requests"));
        }
        let number = self.next_id()?;
        self.transport.send(
            &json!({
                "seq": number, "type": "request", "command": command, "arguments": args
            }),
            Instant::now() + self.deadline,
        )?;
        self.outstanding.push(Pending {
            id: number,
            command,
        });
        Ok(number)
    }

    pub(super) fn response(&mut self, id: u64) -> io::Result<Value> {
        let end = Instant::now() + self.deadline;
        loop {
            if let Some(value) = self.answers.remove(&id) {
                let found = self
                    .outstanding
                    .iter()
                    .position(|p| p.id == id)
                    .ok_or_else(|| invalid("unmatched debug adapter response"))?;
                let pending = self.outstanding.swap_remove(found);
                if value["success"] == true {
                    return Ok(value.get("body").cloned().unwrap_or(Value::Null));
                }
                // Messages can echo arguments, variables, or environment on
                // errors. Never print or retain a raw adapter diagnostic.
                return Err(io::Error::other(format!(
                    "debug adapter rejected {}",
                    pending.command
                )));
            }
            self.handle(end)?;
        }
    }

    pub(super) fn call(&mut self, command: &'static str, args: Value) -> io::Result<Value> {
        let id = self.start_request(command, args)?;
        self.response(id)
    }

    pub(super) fn event(&mut self, name: &'static str) -> io::Result<Value> {
        let end = Instant::now() + self.deadline;
        loop {
            if let Some(i) = self.events.iter().position(|(key, _)| key == name) {
                let (_, body) = self.events.remove(i).expect("position exists");
                return Ok(body);
            }
            if self.terminated {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "debuggee exited before requested event",
                ));
            }
            self.handle(end)?;
        }
    }

    pub(super) fn wait_for_exit(&mut self) -> io::Result<Option<i32>> {
        if !self.terminated {
            self.event("terminated")?;
        }
        Ok(self.exit_code)
    }

    pub(super) fn drain_output(&mut self) -> (Vec<DebugOutput>, usize) {
        self.output_bytes = 0;
        (
            self.output.drain(..).collect(),
            std::mem::take(&mut self.dropped_output),
        )
    }

    pub(super) fn disconnect(&mut self) -> io::Result<()> {
        self.call(
            "disconnect",
            json!({"restart":false,"terminateDebuggee":true}),
        )?;
        self.transport.shutdown()
    }

    fn handle(&mut self, deadline: Instant) -> io::Result<()> {
        let msg = self.transport.next(deadline)?;
        if msg["seq"].as_u64().is_none() {
            return Err(invalid("debug adapter message has no sequence"));
        }
        match msg["type"].as_str() {
            Some("response") => {
                let id = msg["request_seq"]
                    .as_u64()
                    .ok_or_else(|| invalid("debug adapter response has no request ID"))?;
                let valid = self
                    .outstanding
                    .iter()
                    .any(|entry| entry.id == id && msg["command"] == entry.command);
                if !valid || msg["success"].as_bool().is_none() || self.answers.contains_key(&id) {
                    return Err(invalid(
                        "unsolicited, duplicate, or malformed debug adapter response",
                    ));
                }
                self.answers.insert(id, msg);
            }
            Some("event") => {
                let name = msg["event"]
                    .as_str()
                    .ok_or_else(|| invalid("debug adapter event has no name"))?;
                match name {
                    "initialized" | "stopped" | "terminated" => {
                        if self.events.len() >= MAX_EVENT_COUNT {
                            return Err(invalid("debug adapter event backlog limit exceeded"));
                        }
                        if name == "terminated" {
                            self.terminated = true;
                        }
                        self.events.push_back((
                            name.to_owned(),
                            msg.get("body").cloned().unwrap_or(Value::Null),
                        ));
                    }
                    "exited" => {
                        self.exit_code = msg["body"]["exitCode"]
                            .as_i64()
                            .and_then(|code| i32::try_from(code).ok());
                    }
                    "output" => self.save_output(&msg["body"]),
                    // No hidden subprocess support, remote routing, command
                    // evaluation, telemetry, source fetching, or event logs.
                    _ => {}
                }
            }
            Some("request") => {
                // Refuse *every* reverse request. Neither runInTerminal nor
                // startDebugging can cause native execution in the IDE.
                let command = msg["command"]
                    .as_str()
                    .filter(|s| s.len() <= 128 && !s.chars().any(|c| c.is_control()))
                    .ok_or_else(|| {
                        invalid("debug adapter reverse request has invalid command name")
                    })?;
                let seq = self.next_id()?;
                self.transport.send(&json!({
                    "seq": seq, "type": "response", "request_seq": msg["seq"], "command": command,
                    "success": false, "message": "Reverse requests are not supported"
                }), deadline)?;
            }
            _ => return Err(invalid("unknown DAP message type")),
        }
        Ok(())
    }

    fn save_output(&mut self, body: &Value) {
        let channel = match body["category"].as_str() {
            Some("stdout") => OutputChannel::Stdout,
            Some("stderr") => OutputChannel::Stderr,
            _ => return,
        };
        let Some(text) = body["output"].as_str() else {
            return;
        };
        let available = OUTPUT_BYTES - self.output_bytes;
        let mut keep = text.len().min(available);
        if self.output.len() >= MAX_OUTPUT_EVENTS {
            keep = 0;
        }
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        self.dropped_output = self.dropped_output.saturating_add(text.len() - keep);
        if keep > 0 {
            self.output_bytes += keep;
            self.output.push_back(DebugOutput {
                channel,
                text: text[..keep].to_owned(),
            });
        }
    }
}
