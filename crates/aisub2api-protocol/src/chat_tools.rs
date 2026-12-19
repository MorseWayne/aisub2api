use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Only client-executed calls enter this projection. Hosted actions such as
/// web_search_call are response history, even if a local function has that name.
#[derive(Default)]
pub struct ChatTools {
    calls: BTreeMap<u64, Call>,
    next_index: usize,
}

#[derive(Default)]
struct Call {
    identity: Option<(usize, String, String)>,
    custom: bool,
    arguments: String,
    emitted: usize,
}

impl ChatTools {
    pub fn observe(
        &mut self,
        event: &Value,
        mut emit: impl FnMut(Value),
    ) -> Result<(), &'static str> {
        let idx = event["output_index"].as_u64().unwrap_or(0);
        match event["type"].as_str() {
            Some(kind @ ("response.output_item.added" | "response.output_item.done")) => self
                .item(
                    idx,
                    &event["item"],
                    kind == "response.output_item.done",
                    &mut emit,
                )?,
            Some(
                "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta",
            ) => {
                if let Some(delta) = event["delta"].as_str() {
                    let call = self.calls.entry(idx).or_default();
                    call.arguments.push_str(delta);
                    call.flush(&mut emit);
                }
            }
            Some(
                "response.function_call_arguments.done" | "response.custom_tool_call_input.done",
            ) => self
                .calls
                .entry(idx)
                .or_default()
                .snapshot(event, &mut emit)?,
            Some("response.completed" | "response.incomplete") => {
                for (idx, item) in event["response"]["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    self.item(idx as u64, item, true, &mut emit)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn item(
        &mut self,
        idx: u64,
        item: &Value,
        final_item: bool,
        emit: &mut impl FnMut(Value),
    ) -> Result<(), &'static str> {
        if !matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call")
        ) {
            return Ok(());
        }
        let call = self.calls.entry(idx).or_default();
        let custom = item["type"] == "custom_tool_call";
        if let Some((_, id, name)) = &call.identity
            && (call.custom != custom
                || item["call_id"].as_str().is_some_and(|value| value != id)
                || item["name"].as_str().is_some_and(|value| value != name))
        {
            return Err("upstream changed the identity of an open tool call");
        }
        call.custom = custom;
        if call.identity.is_none()
            && let (Some(id), Some(name)) = (
                item["call_id"].as_str().filter(|s| !s.is_empty()),
                item["name"].as_str().filter(|s| !s.is_empty()),
            )
        {
            let index = self.next_index;
            self.next_index += 1;
            call.identity = Some((index, id.to_owned(), name.to_owned()));
            emit(if custom {
                json!({"index":index,"type":"custom","id":id,"custom":{"name":name,"input":""}})
            } else {
                json!({"index":index,"type":"function","id":id,"function":{"name":name,"arguments":""}})
            });
        }
        if final_item {
            call.snapshot(item, emit)
        } else {
            call.flush(emit);
            Ok(())
        }
    }

    pub fn has_calls(&self) -> bool {
        self.next_index != 0
    }

    pub fn into_calls(self) -> Vec<Value> {
        let mut calls: Vec<_> = self
            .calls
            .into_values()
            .filter_map(|call| {
                let (index, id, name) = call.identity?;
                if call.custom{
                    return Some((index,json!({"id":id,"type":"custom","custom":{"name":name,"input":call.arguments}})));
                }
                let function = json!({"name": name, "arguments": call.arguments});
                Some((
                    index,
                    json!({"id": id, "type": "function", "function": function}),
                ))
            })
            .collect();
        calls.sort_unstable_by_key(|(index, _)| *index);
        calls.into_iter().map(|(_, call)| call).collect()
    }
}

impl Call {
    fn snapshot(&mut self, item: &Value, emit: &mut impl FnMut(Value)) -> Result<(), &'static str> {
        if let Some(full) = item["arguments"]
            .as_str()
            .or(item["input"].as_str())
            .filter(|s| !s.is_empty())
        {
            if !full.starts_with(&self.arguments[..self.emitted]) {
                return Err("upstream changed tool arguments already sent to the client");
            }
            self.arguments.truncate(self.emitted);
            self.arguments.push_str(&full[self.emitted..]);
        }
        self.flush(emit);
        Ok(())
    }

    fn flush(&mut self, emit: &mut impl FnMut(Value)) {
        if let Some((index, _, _)) = &self.identity
            && self.emitted < self.arguments.len()
        {
            let delta = &self.arguments[self.emitted..];
            emit(if self.custom {
                json!({"index":index,"custom":{"input":delta}})
            } else {
                json!({"index":index,"function":{"arguments":delta}})
            });
            self.emitted = self.arguments.len();
        }
    }
}
