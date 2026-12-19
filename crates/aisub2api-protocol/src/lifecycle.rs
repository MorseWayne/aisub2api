//! One wire lifecycle per request. Output encoders may not reopen a terminal.
use super::{Frame, Protocol};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

mod chat;
mod items;
mod messages;
pub use items::ResponseItems;

fn bind(identity: &mut Option<String>, value: Option<&str>) -> Result<(), &'static str> {
    if let Some(value) = value {
        if value.is_empty() || identity.as_deref().is_some_and(|old| old != value) {
            return Err("missing or conflicting upstream identity");
        }
        identity.get_or_insert_with(|| value.into());
    }
    Ok(())
}

fn valid_arguments(s: &str) -> bool {
    serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Incomplete,
    Failed,
}
#[derive(Default)]
pub struct Lifecycle {
    pub terminal: Option<Outcome>,
    pub usage: crate::ProviderUsageMetadata,
    pub tool_pending: bool,
    items: ResponseItems,
    messages: messages::State,
    chat: chat::State,
    pub deferred: bool,
}
impl Lifecycle {
    pub fn next_output_index(&self) -> u64 {
        self.items.cursor()
    }
    pub fn chat_eof(&mut self) -> bool {
        self.terminal = self.chat.eof();
        self.terminal.is_some()
    }
    pub fn accept(
        &mut self,
        frame: &mut Frame,
        target: Protocol,
        limit: u64,
    ) -> Result<(), &'static str> {
        if self.terminal.is_some() {
            return Err("data after terminal response");
        }
        self.usage.observe(frame);
        self.deferred = false;
        match frame {
            Frame::Responses(e) => {
                self.items
                    .observe(&mut e.data, target != Protocol::Responses, limit)?;
                if target == Protocol::Messages
                    && std::iter::once(&e.data["item"])
                        .chain(
                            e.data["response"]["output"]
                                .as_array()
                                .into_iter()
                                .flatten(),
                        )
                        .any(|item| {
                            item["type"] == "web_search_call"
                                && item["id"]
                                    .as_str()
                                    .or(item["call_id"].as_str())
                                    .is_none_or(str::is_empty)
                        })
                {
                    return Err("missing upstream search identity");
                }
                self.deferred = target != Protocol::Responses && self.items.deferred;
                match e.event.as_str() {
                    "response.output_item.added" | "response.output_item.done"
                        if matches!(
                            e.data["item"]["type"].as_str(),
                            Some("function_call" | "custom_tool_call")
                        ) =>
                    {
                        self.tool_pending = true
                    }
                    "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta" => self.tool_pending = true,
                    "response.completed" => self.terminal = Some(Outcome::Completed),
                    "response.incomplete" => self.terminal = Some(Outcome::Incomplete),
                    "response.failed" | "error" => self.terminal = Some(Outcome::Failed),
                    _ => {}
                }
            }
            Frame::Messages(e) => {
                self.terminal = self.messages.observe(e, limit)?;
                self.tool_pending = self.messages.tool_pending;
            }
            Frame::Chat(e) => {
                self.terminal = self.chat.observe(e, limit, target)?;
                self.tool_pending = self.chat.pending();
            }
        }
        if self.terminal.is_some() {
            self.tool_pending = false
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_missing_indices_use_distinct_call_ids() {
        let mut items = ResponseItems::default();
        let mut output = vec![];
        for id in ["a", "b"] {
            let item = json!({"type":"function_call","name":"read","call_id":id,"arguments":"{}","namespace":"ns"});
            let mut e = json!({"type":"response.output_item.done","item":item});
            items.observe(&mut e, true, 4096).unwrap();
            assert_eq!(e["output_index"], output.len());
            output.push(item);
        }
        let mut end = json!({"type":"response.completed","response":{"status":"completed"}});
        items.observe(&mut end, true, 4096).unwrap();
        assert_eq!(end["response"]["output"], Value::Array(output));
    }
    #[test]
    fn native_recovery_retains_unknown_items_and_rejects_conflicts() {
        let mut items = ResponseItems::default();
        let item = json!({"type":"future","id":"a","opaque":{"phase":"final"}});
        let mut e = json!({"type":"response.output_item.done","item":item});
        items.observe(&mut e, false, 4096).unwrap();
        assert!(e.get("output_index").is_none());
        let mut conflict = e.clone();
        conflict["item"]["opaque"] = json!(42);
        assert!(items.observe(&mut conflict, false, 4096).is_err());
        let mut end =
            json!({"type":"response.completed","response":{"status":"completed","output":[]}});
        items.observe(&mut end, false, 4096).unwrap();
        assert_eq!(end["response"]["output"][0], item);
    }
    #[test]
    fn finished_snapshots_cannot_be_reopened_by_the_terminal() {
        for (delta, item) in [
            (
                json!({"type":"response.function_call_arguments.done","arguments":"{}"}),
                json!({"type":"function_call","call_id":"c","arguments":"{\"v\":1}","name":"lookup"}),
            ),
            (
                json!({"type":"response.output_text.done","text":"a"}),
                json!({"type":"message","content":[{"type":"output_text","text":"ab"}]}),
            ),
            (
                json!({"type":"response.reasoning_summary_text.delta","delta":"a"}),
                json!({"type":"reasoning","summary":[{"type":"summary_text","text":"b"}]}),
            ),
            (
                json!({"type":"response.output_item.done","item":{"type":"function_call","status":"incomplete","name":"a","call_id":"c","arguments":"{}"}}),
                json!({"type":"function_call","name":"a","call_id":"c","arguments":"{}"}),
            ),
        ] {
            for translate in [true, false] {
                let mut state = ResponseItems::default();
                state.observe(&mut delta.clone(), translate, 4096).unwrap();
                let mut event = json!({"type":"response.completed","response":{"status":"completed","output":[item]}});
                assert!(state.observe(&mut event, translate, 4096).is_err());
            }
        }
    }

    #[test]
    fn freeform_calls_are_distinct_from_json_object_calls() {
        for (kind, field, ok) in [
            ("custom_tool_call", "input", true),
            ("function_call", "arguments", false),
        ] {
            let mut event = json!({"type":"response.completed","response":{"output":[{"type":kind,"name":"lookup","call_id":"c",(field):"raw & text"}]}});
            assert_eq!(
                ResponseItems::default()
                    .observe(&mut event, true, 4096)
                    .is_ok(),
                ok
            );
        }
    }

    #[test]
    fn completed_requires_a_document_or_recovered_items() {
        for out in [
            json!({"status":"completed"}),
            json!({"output":[{"type":"message","status":"incomplete","content":[{"type":"output_text","text":"cut"}]}]}),
            json!({"output":[{"type":"message","status":"completed"}]}),
        ] {
            let mut event = json!({"type":"response.completed","response":out});
            assert!(
                ResponseItems::default()
                    .observe(&mut event, false, 4096)
                    .is_err()
            );
        }
        let mut empty =
            json!({"type":"response.completed","response":{"status":"completed","output":[]}});
        ResponseItems::default()
            .observe(&mut empty, false, 4096)
            .unwrap()
    }

    #[test]
    fn terminal_only_call_has_no_pending_watchdog() {
        let mut life = Lifecycle::default();
        let mut frame = Frame::Responses(crate::SseEvent {
            event: "response.completed".into(),
            data: json!({"type":"response.completed","response":{"output":[{"type":"function_call","call_id":"c","name":"lookup","arguments":"{}"}]}}),
        });
        life.accept(&mut frame, Protocol::Messages, 4096).unwrap();
        assert!(!life.tool_pending);
        assert_eq!(life.terminal, Some(Outcome::Completed));
        assert!(life.accept(&mut frame, Protocol::Messages, 4096).is_err());
    }
}
