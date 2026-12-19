//! The registry survives argument.done and output_item.done. Only the outer
//! terminal reconciles the complete output and authorizes a successful call.
use super::{bind, valid_arguments};
use crate::serialized_json_size;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub struct ResponseItems {
    response: Option<String>,
    aliases: HashMap<(bool, String), u64>,
    slots: BTreeMap<u64, Item>,
    cursor: u64,
    retained: u64,
    pub(super) deferred: bool,
}
#[derive(Default)]
struct Item {
    id: Option<String>,
    kind: Option<String>,
    call: Option<String>,
    name: Option<String>,
    namespace: Option<String>,
    args: String,
    sealed: bool,
    parts: BTreeMap<u64, Value>,
    finished_parts: std::collections::HashSet<u64>,
    reasoning: BTreeMap<(bool, u64), String>,
    added: Option<Value>,
    done: Option<Value>,
    withheld: bool,
}

impl Item {
    fn identify(&mut self, v: &Value) -> Result<(), &'static str> {
        bind(&mut self.kind, v["type"].as_str())?;
        bind(&mut self.id, v["id"].as_str())?;
        bind(&mut self.call, v["call_id"].as_str())?;
        bind(&mut self.name, v["name"].as_str())?;
        bind(&mut self.namespace, v["namespace"].as_str())
    }
    fn arguments(&mut self, full: &str) -> Result<(), &'static str> {
        if !full.starts_with(&self.args) || self.sealed && self.args != full {
            return Err("conflicting tool arguments");
        }
        self.args = full.into();
        self.sealed = true;
        Ok(())
    }
    fn reconcile(&mut self, item: &Value, complete: bool) -> Result<(), &'static str> {
        if !item.is_object() || !item["type"].is_string() {
            return Err("invalid response output item");
        }
        self.identify(item)?;
        if self.kind.as_deref() == Some("message") {
            let parts = item["content"]
                .as_array()
                .ok_or("missing response message content")?;
            if parts.is_empty() && complete
                || parts.iter().any(|p| match p["type"].as_str() {
                    Some("output_text") => !p["text"].is_string(),
                    Some("refusal") => !p["refusal"].is_string(),
                    None => true,
                    _ => false,
                })
            {
                return Err("invalid final response message content");
            }
            if complete
                && (item.get("status").is_some_and(|v| v != "completed")
                    || self
                        .done
                        .as_ref()
                        .and_then(|v| v.get("status"))
                        .is_some_and(|v| v != "completed"))
            {
                return Err("completed response contains unfinished message");
            }
        }
        if let Some(done) = &self.done {
            if complete
                && done.get("status").is_some_and(|s| s != "completed")
                && matches!(
                    self.kind.as_deref(),
                    Some("function_call" | "custom_tool_call")
                )
            {
                return Err("unfinished tool item cannot become completed");
            }
            for (k, v) in done.as_object().unwrap() {
                if item.get(k).is_some_and(|new| new != v) {
                    return Err("conflicting final response items");
                }
            }
        }
        if matches!(
            self.kind.as_deref(),
            Some("function_call" | "custom_tool_call")
        ) {
            let custom = self.kind.as_deref() == Some("custom_tool_call");
            let arg = item[if custom { "input" } else { "arguments" }].as_str();
            if let Some(full) = arg {
                self.arguments(full)?
            }
            if complete
                && (item.get("status").is_some_and(|s| s != "completed")
                    || item["call_id"].as_str().is_none_or(str::is_empty)
                    || item["name"].as_str().is_none_or(str::is_empty)
                    || arg.is_none()
                    || !custom && !valid_arguments(&self.args))
            {
                return Err("completed response contains an invalid or unfinished tool call");
            }
        }
        for (&(summary, n), text) in &self.reasoning {
            let actual = &item[if summary { "summary" } else { "content" }][n as usize]["text"];
            if !actual.as_str().is_some_and(|s| s.starts_with(text)) {
                return Err("conflicting upstream reasoning snapshot");
            }
        }
        for (&index, part) in &self.parts {
            let actual = &item["content"][index as usize];
            let field = if part["type"] == "refusal" {
                "refusal"
            } else {
                "text"
            };
            if actual["type"] != part["type"]
                || !actual[field]
                    .as_str()
                    .is_some_and(|s| s.starts_with(part[field].as_str().unwrap_or_default()))
                || self.finished_parts.contains(&index) && actual[field] != part[field]
            {
                return Err("conflicting upstream text snapshot");
            }
        }
        Ok(())
    }
    fn recover(&self, translate: bool, complete: bool) -> Result<Value, &'static str> {
        if let Some(done) = &self.done {
            return Ok(done.clone());
        }
        if self.kind.as_deref() == Some("message")
            && !self.parts.is_empty()
            && self.parts.keys().copied().eq(0..self.parts.len() as u64)
            && (translate || self.id.is_some())
        {
            let mut v = self
                .added
                .clone()
                .unwrap_or_else(|| json!({"type":"message","role":"assistant"}));
            v["content"] = json!(self.parts.values().collect::<Vec<_>>());
            v["status"] = json!(if complete { "completed" } else { "incomplete" });
            if let Some(id) = &self.id {
                v["id"] = json!(id)
            }
            return Ok(v);
        }
        if self.kind.as_deref() == Some("reasoning")
            && !self.reasoning.is_empty()
            && (translate || self.id.is_some())
        {
            let mut v = self
                .added
                .clone()
                .unwrap_or_else(|| json!({"type":"reasoning","summary":[]}));
            if let Some(id) = &self.id {
                v["id"] = json!(id)
            }
            for (&(summary, n), text) in &self.reasoning {
                let list = &mut v[if summary { "summary" } else { "content" }];
                if list.is_null() {
                    *list = json!([])
                }
                let list = list.as_array_mut().ok_or("invalid reasoning snapshot")?;
                if n != list.len() as u64 {
                    return Err("missing reasoning parts");
                }
                list.push(
                    json!({"type":if summary{"summary_text"}else{"reasoning_text"},"text":text}),
                );
            }
            return Ok(v);
        }
        if matches!(
            self.kind.as_deref(),
            Some("function_call" | "custom_tool_call")
        ) && self.call.is_some()
            && self.name.is_some()
            && (self.sealed || !complete)
        {
            let mut v = self
                .added
                .clone()
                .unwrap_or_else(|| json!({"type":self.kind}));
            v["call_id"] = json!(self.call);
            v["name"] = json!(self.name);
            v["status"] = json!(if complete { "completed" } else { "incomplete" });
            if let Some(id) = &self.id {
                v["id"] = json!(id)
            }
            if let Some(ns) = &self.namespace {
                v["namespace"] = json!(ns)
            }
            v[if self.kind.as_deref() == Some("function_call") {
                "arguments"
            } else {
                "input"
            }] = json!(self.args);
            return Ok(v);
        }
        Err("cannot recover missing response output item")
    }
}

impl ResponseItems {
    fn slot(
        &mut self,
        index: Option<u64>,
        id: Option<&str>,
        call: Option<&str>,
        new_item: bool,
    ) -> Result<u64, &'static str> {
        let mut idx = index;
        for (ns, key) in [(false, id), (true, call)] {
            if let Some(k) = key
                && let Some(&known) = self.aliases.get(&(ns, k.into()))
            {
                if idx.is_some_and(|i| i != known) {
                    return Err("conflicting response item identity");
                }
                idx = Some(known);
            }
        }
        let i = match idx {
            Some(i) => i,
            None if new_item && (id.is_some() || call.is_some()) => self
                .slots
                .last_key_value()
                .map_or(0, |(&i, _)| i.saturating_add(1)),
            None if self.slots.len() <= 1 => self.slots.first_key_value().map_or(0, |(&i, _)| i),
            _ => return Err("ambiguous response item without index or ID"),
        };
        for (ns, key) in [(false, id), (true, call)] {
            if let Some(k) = key
                && self.aliases.insert((ns, k.into()), i).is_none()
            {
                self.retained = self.retained.saturating_add(k.len() as u64 + 64)
            }
        }
        let item = self.slots.entry(i).or_insert_with(|| {
            self.retained = self.retained.saturating_add(192);
            Item::default()
        });
        bind(&mut item.id, id)?;
        bind(&mut item.call, call)?;
        Ok(i)
    }
    fn terminal(
        &mut self,
        v: &mut Value,
        complete: bool,
        translate: bool,
    ) -> Result<(), &'static str> {
        if !v.is_object()
            || v.as_object().unwrap().is_empty()
            || v.get("status")
                .is_some_and(|s| s != if complete { "completed" } else { "incomplete" })
            || self.response.is_some() && !v["id"].is_string()
            || !v["error"].is_null()
            || !v["output"].is_null() && !v["output"].is_array()
        {
            return Err("invalid terminal Responses document");
        }
        if !self.slots.is_empty() && v["output"].as_array().is_none_or(Vec::is_empty) {
            if !self.slots.keys().copied().eq(0..self.slots.len() as u64) {
                return Err("missing response output indices");
            }
            v["output"] = Value::Array(
                self.slots
                    .values()
                    .map(|s| s.recover(translate, complete))
                    .collect::<Result<_, _>>()?,
            );
        }
        if complete && !v["output"].is_array() {
            return Err("completed response has no output or recoverable items");
        }
        let items = v["output"].as_array().map_or(&[][..], Vec::as_slice);
        if self.slots.keys().any(|i| *i >= items.len() as u64) {
            return Err("terminal document lost an output item");
        }
        for (i, item) in items.iter().enumerate() {
            let i = i as u64;
            if item["output_index"].as_u64().is_some_and(|n| n != i) {
                return Err("conflicting terminal output index");
            }
            self.slot(Some(i), item["id"].as_str(), item["call_id"].as_str(), true)?;
            self.slots.get_mut(&i).unwrap().reconcile(item, complete)?;
        }
        Ok(())
    }

    pub(super) fn cursor(&self) -> u64 {
        self.cursor
    }
    pub fn observe(
        &mut self,
        data: &mut Value,
        translate: bool,
        limit: u64,
    ) -> Result<(), &'static str> {
        self.deferred = false;
        let kind = data["type"].as_str().unwrap_or("");
        bind(&mut self.response, data["response"]["id"].as_str())?;
        bind(&mut self.response, data["response_id"].as_str())?;
        if matches!(kind, "response.completed" | "response.incomplete") {
            let complete = kind == "response.completed";
            self.terminal(&mut data["response"], complete, translate)?;
            if self.retained > limit {
                return Err("response item budget exceeded");
            }
            return Ok(());
        }
        let done = kind == "response.output_item.done";
        let is_item = done || kind == "response.output_item.added";
        let text = matches!(
            kind,
            "response.output_text.delta"
                | "response.output_text.done"
                | "response.refusal.delta"
                | "response.refusal.done"
                | "response.content_part.added"
                | "response.content_part.done"
        );
        let tool = kind.starts_with("response.function_call_arguments.")
            || kind.starts_with("response.custom_tool_call_input.");
        let reasoning = matches!(
            kind,
            "response.reasoning_text.delta"
                | "response.reasoning_text.done"
                | "response.reasoning_summary_text.delta"
                | "response.reasoning_summary_text.done"
                | "response.reasoning_summary_part.done"
        );
        if !is_item && !text && !tool && !reasoning {
            return Ok(());
        }
        if data.get("output_index").is_some_and(|v| !v.is_u64()) {
            return Err("invalid response output index");
        }
        let item = &data["item"];
        let idx = self.slot(
            data["output_index"].as_u64(),
            item["id"].as_str().or(data["item_id"].as_str()),
            item["call_id"].as_str().or(data["call_id"].as_str()),
            is_item,
        )?;
        let slot = self.slots.get_mut(&idx).unwrap();
        // A projected stream cannot reorder bytes already delivered. Keep
        // future items in the registry until their full snapshot is in turn.
        slot.withheld |= idx > self.cursor;
        self.deferred = idx > self.cursor || slot.withheld && !done;
        if slot.done.is_some() && !done {
            return Err("event after output item completion");
        }
        bind(&mut slot.id, data["item_id"].as_str())?;
        bind(&mut slot.call, data["call_id"].as_str())?;
        bind(&mut slot.name, data["name"].as_str())?;
        if reasoning {
            bind(&mut slot.kind, Some("reasoning"))?;
            let summary = kind.contains("summary");
            let n = data[if summary {
                "summary_index"
            } else {
                "content_index"
            }]
            .as_u64()
            .unwrap_or(0);
            self.deferred |= n > 0;
            let text = slot.reasoning.entry((summary, n)).or_insert_with(|| {
                self.retained = self.retained.saturating_add(96);
                String::new()
            });
            let before = text.len();
            if let Some(delta) = data["delta"].as_str() {
                text.push_str(delta)
            } else if let Some(full) = data["text"]
                .as_str()
                .or_else(|| data["part"]["text"].as_str())
                && full.starts_with(text.as_str())
            {
                *text = full.into();
            } else {
                return Err("invalid reasoning fragment");
            }
            self.retained = self.retained.saturating_add((text.len() - before) as u64);
        } else if text {
            bind(&mut slot.kind, Some("message"))?;
            let n = data["content_index"].as_u64().unwrap_or(0);
            let refusal = kind.contains("refusal") || data["part"]["type"] == "refusal";
            let field = if refusal { "refusal" } else { "text" };
            let ty = if refusal { "refusal" } else { "output_text" };
            let part = slot.parts.entry(n).or_insert_with(|| {
                self.retained = self.retained.saturating_add(96);
                json!({"type":ty,(field):""})
            });
            if part["type"] != ty {
                return Err("conflicting response part type");
            }
            let delta = kind.ends_with(".delta");
            if delta && slot.finished_parts.contains(&n) {
                return Err("delta after completed text part");
            }
            let value = if delta {
                &data["delta"]
            } else if data["part"].is_object() {
                &data["part"][field]
            } else {
                &data[field]
            };
            if let Some(fragment) = value.as_str() {
                let Value::String(old) = &mut part[field] else {
                    return Err("invalid response text part");
                };
                let before = old.len();
                if delta {
                    old.push_str(fragment)
                } else if fragment.starts_with(old.as_str())
                    && (!slot.finished_parts.contains(&n) || fragment == old)
                {
                    *old = fragment.to_owned()
                } else {
                    return Err("conflicting upstream text snapshot");
                }
                self.retained = self.retained.saturating_add((old.len() - before) as u64);
                if kind.ends_with(".done") {
                    slot.finished_parts.insert(n);
                }
            } else if delta {
                return Err("invalid response text delta");
            }
            if data["part"].is_object() {
                *part = data["part"].clone();
                self.retained = self
                    .retained
                    .saturating_add(serialized_json_size(part).unwrap_or(u64::MAX))
            }
            self.deferred |= n > 0;
        } else if tool {
            let custom = kind.contains("custom_tool");
            bind(
                &mut slot.kind,
                Some(if custom {
                    "custom_tool_call"
                } else {
                    "function_call"
                }),
            )?;
            if kind.ends_with(".delta") {
                if slot.sealed {
                    return Err("argument delta after done");
                }
                let fragment = data["delta"].as_str().ok_or("invalid tool delta")?;
                slot.args.push_str(fragment);
                self.retained = self.retained.saturating_add(fragment.len() as u64);
            } else {
                let full = data[if custom { "input" } else { "arguments" }]
                    .as_str()
                    .ok_or("missing tool arguments")?;
                self.retained = self
                    .retained
                    .saturating_add(full.len().saturating_sub(slot.args.len()) as u64);
                slot.arguments(full)?;
            }
        } else {
            slot.identify(item)?;
            self.retained = self
                .retained
                .saturating_add(serialized_json_size(item).unwrap_or(u64::MAX));

            if !done {
                if slot.added.is_some() {
                    return Err("duplicate response item start");
                }
                if matches!(
                    slot.kind.as_deref(),
                    Some("function_call" | "custom_tool_call")
                ) && let Some(initial) = item["arguments"]
                    .as_str()
                    .or_else(|| item["input"].as_str())
                    .filter(|s| !s.is_empty())
                {
                    if !initial.starts_with(&slot.args) {
                        return Err("conflicting initial tool arguments");
                    }
                    slot.args = initial.to_owned();
                    self.deferred = true;
                    slot.withheld = true;
                }
                slot.added = Some(item.clone());
            } else {
                slot.reconcile(item, false)?;
                let duplicate = slot.done.is_some();
                if duplicate && slot.done.as_ref() != Some(item) {
                    return Err("conflicting final response items");
                }
                self.deferred |= duplicate;
                slot.done = Some(item.clone());
                // Never advance across an item whose deltas were withheld.
                if idx == self.cursor {
                    self.cursor = self.cursor.saturating_add(1)
                }
            }
        }
        if self.retained > limit {
            return Err("response item budget exceeded");
        }
        if translate && data.get("output_index").is_none() {
            data["output_index"] = json!(idx)
        }
        Ok(())
    }
}
