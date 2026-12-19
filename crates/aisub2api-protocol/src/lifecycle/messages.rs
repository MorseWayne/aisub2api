use super::{Outcome, valid_arguments};
use crate::SseEvent;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct State {
    started: bool,
    open: Option<String>,
    next: u64,
    reason: Option<String>,
    ids: HashSet<String>,
    arguments: String,
    invalid: bool,
    has_initial_input: bool,
    retained: u64,
    pub(super) tool_pending: bool,
}
impl State {
    fn tool(&mut self, b: &Value) -> Result<(), &'static str> {
        let id = b["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("missing Messages tool ID")?;
        if b["name"].as_str().is_none_or(str::is_empty) || !self.ids.insert(id.into()) {
            return Err("missing or duplicate Messages tool identity");
        }
        self.retained = self.retained.saturating_add(64 + id.len() as u64);
        self.tool_pending = true;
        Ok(())
    }
    fn finish(&self) -> Result<Option<Outcome>, &'static str> {
        let r = self
            .reason
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or("missing Messages stop_reason")?;
        if matches!(
            r,
            "max_tokens" | "model_context_window_exceeded" | "refusal"
        ) {
            return Ok(Some(Outcome::Incomplete));
        }
        if self.invalid || (r == "tool_use") != self.tool_pending {
            return Err("invalid Messages tool call");
        }
        Ok(Some(Outcome::Completed))
    }
    pub(super) fn observe(
        &mut self,
        e: &SseEvent,
        limit: u64,
    ) -> Result<Option<Outcome>, &'static str> {
        let d = &e.data;
        let seq = d["index"].as_u64() == Some(self.next);
        match e.event.as_str() {
            "error" => return Ok(Some(Outcome::Failed)),
            "ping" => {}
            "message" if !self.started => {
                for b in d["content"].as_array().ok_or("missing message content")? {
                    if b["type"] == "tool_use" {
                        self.tool(b)?;
                        self.invalid |= !b["input"].is_object()
                    }
                }
                self.reason = d["stop_reason"].as_str().map(str::to_owned);
                return self.finish();
            }
            "message_start" if !self.started && d["message"].is_object() => self.started = true,
            "content_block_start"
                if self.started && self.reason.is_none() && self.open.is_none() && seq =>
            {
                let b = &d["content_block"];
                let ty = b["type"].as_str().ok_or("missing content block type")?;
                self.open = Some(ty.into());
                if ty == "tool_use" {
                    self.tool(b)?;
                    self.has_initial_input = b["input"].as_object().is_some_and(|o| !o.is_empty());
                    self.invalid |= !b["input"].is_null() && !b["input"].is_object();
                }
            }
            "content_block_delta" if self.open.is_some() && seq => {
                let delta = &d["delta"];
                match (delta["type"].as_str(), self.open.as_deref()) {
                    (Some("input_json_delta"), Some("tool_use")) if !self.has_initial_input => {
                        self.arguments.push_str(
                            delta["partial_json"]
                                .as_str()
                                .ok_or("invalid tool argument fragment")?,
                        )
                    }
                    (Some("input_json_delta"), Some("server_tool_use" | "mcp_tool_use")) => {}
                    (Some("text_delta"), Some("text")) if delta["text"].is_string() => {}
                    (Some("thinking_delta" | "signature_delta"), Some("thinking")) => {}
                    (
                        None
                        | Some(
                            "input_json_delta" | "text_delta" | "thinking_delta"
                            | "signature_delta",
                        ),
                        _,
                    ) => return Err("invalid Messages content block delta"),
                    _ => {}
                }
            }
            "content_block_stop" if self.open.is_some() && seq => {
                self.open = None;
                self.next += 1;
                self.invalid |= !self.arguments.is_empty() && !valid_arguments(&self.arguments);
                self.arguments = String::new();
            }
            "message_delta" if self.started && self.open.is_none() => {
                super::bind(&mut self.reason, d["delta"]["stop_reason"].as_str())?;
            }
            "message_stop" if self.started && self.open.is_none() => return self.finish(),
            "message_start"
            | "message_stop"
            | "message"
            | "message_delta"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop" => return Err("invalid Messages event order"),
            _ => {}
        }
        if self.retained.saturating_add(self.arguments.len() as u64) > limit {
            return Err("Messages state budget exceeded");
        }
        Ok(None)
    }
}
