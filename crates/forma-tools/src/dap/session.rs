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

struct Event {
    name: String,
    body: Value,
    execution_generation: u64,
}

pub(super) struct Session {
    transport: Transport,
    deadline: Duration,
    next_seq: u64,
    outstanding: Vec<Pending>,
    answers: BTreeMap<u64, Value>,
    events: VecDeque<Event>,
    execution_generation: u64,
    last_continued: Option<u64>,
    capture_output: bool,
    output: VecDeque<DebugOutput>,
    output_bytes: usize,
    dropped_output: usize,
    pub(super) terminated: bool,
    exited: bool,
    pub(super) exit_code: Option<i32>,
}

impl Session {
    pub(super) fn new(transport: Transport, deadline: Duration, capture_output: bool) -> Self {
        Self {
            transport,
            deadline,
            next_seq: 1,
            outstanding: Vec::new(),
            answers: BTreeMap::new(),
            events: VecDeque::new(),
            execution_generation: 0,
            last_continued: None,
            capture_output,
            output: VecDeque::new(),
            output_bytes: 0,
            dropped_output: 0,
            terminated: false,
            exited: false,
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
            if let Some(mut value) = self.answers.remove(&id) {
                let found = self
                    .outstanding
                    .iter()
                    .position(|p| p.id == id)
                    .ok_or_else(|| invalid("unmatched debug adapter response"))?;
                let pending = self.outstanding.swap_remove(found);
                if value["success"] == true {
                    return Ok(value
                        .get_mut("body")
                        .map(Value::take)
                        .unwrap_or(Value::Null));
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
        Ok(self.event_until(name, Instant::now() + self.deadline)?.body)
    }

    pub(super) fn stop_event(&mut self) -> io::Result<(Value, u64)> {
        let end = Instant::now() + self.deadline;
        loop {
            let stop = self.event_until("stopped", end)?;
            if self.is_current(stop.execution_generation) {
                return Ok((stop.body, stop.execution_generation));
            }
        }
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        !self.terminated && !self.exited && self.execution_generation == generation
    }

    pub(super) fn is_step_stop(&self, before: u64, stopped: u64) -> bool {
        self.is_current(stopped)
            && match stopped.checked_sub(before) {
                Some(1) => true,
                Some(2) => self.last_continued == before.checked_add(1),
                _ => false,
            }
    }

    fn event_until(&mut self, name: &'static str, end: Instant) -> io::Result<Event> {
        loop {
            if let Some(i) = self.events.iter().position(|event| event.name == name) {
                return Ok(self.events.remove(i).expect("position exists"));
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

    /// Process already-received messages as well as messages observed before
    /// a response. Never block waiting for a later event to prove liveness.
    pub(super) fn observe_buffered(&mut self) -> io::Result<()> {
        let end = Instant::now() + self.deadline;
        for count in 0..=MAX_EVENT_COUNT {
            let Some(frame) = self.transport.buffered()? else {
                return Ok(());
            };
            if count == MAX_EVENT_COUNT {
                return Err(invalid("debug adapter buffered message limit exceeded"));
            }
            self.handle_frame(frame, end)?;
        }
        unreachable!()
    }

    /// A failed in-flight read leaves no reusable paused state or transcript.
    /// Closing stdio asks the pinned adapter to terminate its launched child;
    /// the transport bounds cleanup even if the adapter fails to cooperate.
    pub(super) fn abort(&mut self) -> io::Result<()> {
        self.terminated = true;
        self.outstanding.clear();
        self.answers.clear();
        self.events.clear();
        self.output.clear();
        self.output_bytes = 0;
        self.dropped_output = 0;
        self.transport.shutdown()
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
        self.handle_frame(msg, deadline)
    }

    fn handle_frame(&mut self, msg: Value, deadline: Instant) -> io::Result<()> {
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
                if matches!(name, "stopped" | "continued" | "exited" | "terminated") {
                    self.execution_generation = self
                        .execution_generation
                        .checked_add(1)
                        .ok_or_else(|| invalid("debug execution generation exhausted"))?;
                }
                match name {
                    "initialized" | "stopped" | "terminated" => {
                        if self.events.len() >= MAX_EVENT_COUNT {
                            return Err(invalid("debug adapter event backlog limit exceeded"));
                        }
                        if name == "terminated" {
                            self.terminated = true;
                        }
                        self.events.push_back(Event {
                            name: name.to_owned(),
                            body: msg.get("body").cloned().unwrap_or(Value::Null),
                            execution_generation: self.execution_generation,
                        });
                    }
                    "continued" => self.last_continued = Some(self.execution_generation),
                    "exited" => {
                        self.exited = true;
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
        if !self.capture_output {
            return;
        }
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
