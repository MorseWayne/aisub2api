use super::{Outcome, bind, valid_arguments};
use crate::{Protocol, SseEvent};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

#[derive(Default)]
struct Call {
    id: Option<String>,
    name: Option<String>,
    kind: Option<String>,
    args: String,
}

#[derive(Default)]
pub(super) struct State {
    id: Option<String>,
    calls: BTreeMap<(u64, u64), Call>,
    retained: u64,
    finished: HashSet<u64>,
    incomplete: bool,
}

impl State {
    pub(super) fn pending(&self) -> bool {
        !self.calls.is_empty()
    }
    pub(super) fn eof(&self) -> Option<Outcome> {
        (!self.finished.is_empty() && !self.pending()).then_some(if self.incomplete {
            Outcome::Incomplete
        } else {
            Outcome::Completed
        })
    }
    pub(super) fn observe(
        &mut self,
        e: &mut SseEvent,
        limit: u64,
        target: Protocol,
    ) -> Result<Option<Outcome>, &'static str> {
        let d = &mut e.data;
        bind(&mut self.id, d["id"].as_str())?;
        let document = e.event == "chat.completion";
        let translate = target == Protocol::Messages;
        for choice in d
            .get_mut("choices")
            .and_then(Value::as_array_mut)
            .ok_or("invalid Chat choices")?
        {
            if !choice.is_object() || choice.get("index").is_some_and(|i| !i.is_u64()) {
                return Err("invalid Chat choice identity");
            }
            let n = choice["index"].as_u64().unwrap_or(0);
            if translate && n != 0 {
                return Err("multiple Chat choices cannot be translated to Messages");
            }
            if self.finished.contains(&n) {
                return Err("data after finished Chat choice");
            }
            let field = if document { "message" } else { "delta" };
            let delta = &choice[field];
            if !delta["tool_calls"].is_null() && !delta["tool_calls"].is_array() {
                return Err("invalid Chat tool list");
            }
            let mut seen = HashSet::new();
            for (i, tc) in delta["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let k = match tc.get("index") {
                    Some(idx) => idx.as_u64().ok_or("invalid Chat call index")?,
                    None if document => i as u64,
                    None if delta["tool_calls"].as_array().is_some_and(|a| a.len() == 1)
                        && self
                            .calls
                            .range((n, 0)..=(n, u64::MAX))
                            .all(|((_, index), _)| *index == 0) =>
                    {
                        0
                    }
                    _ => return Err("ambiguous Chat call index"),
                };
                if !seen.insert(k) {
                    return Err("repeated Chat call index in one choice");
                }

                let call = self.calls.entry((n, k)).or_insert_with(|| {
                    self.retained = self.retained.saturating_add(128);
                    Call::default()
                });
                bind(&mut call.id, tc["id"].as_str())?;
                bind(&mut call.kind, tc["type"].as_str())?;
                let custom = call.kind.as_deref() == Some("custom");
                if custom && target == Protocol::Messages {
                    return Err("custom Chat tool has no Messages input schema");
                }
                let f = &tc[if custom { "custom" } else { "function" }];
                if call
                    .kind
                    .as_deref()
                    .is_some_and(|k| !matches!(k, "function" | "custom"))
                {
                    return Err("unknown Chat tool kind");
                }

                bind(&mut call.name, f["name"].as_str())?;
                let fragment = f[if custom { "input" } else { "arguments" }]
                    .as_str()
                    .unwrap_or("");
                self.retained = self.retained.saturating_add(
                    fragment.len() as u64
                        + tc["id"].as_str().map_or(0, str::len) as u64
                        + f["name"].as_str().map_or(0, str::len) as u64,
                );
                if self.retained > limit {
                    return Err("Chat tool state budget exceeded");
                }
                call.args.push_str(fragment)
            }
            // Only the lifecycle holds call fragments. Projections get the
            // validated sequence exactly once, in source index order.
            if translate
                && !document
                && let Some(o) = choice[field].as_object_mut()
            {
                o.remove("tool_calls");
            }
            if let Some(reason) = choice["finish_reason"].as_str() {
                self.finished.insert(n);
                let partial = matches!(reason, "length" | "content_filter");
                self.incomplete |= partial;
                let mut ids = HashSet::new();
                let mut calls = Vec::new();
                for (_, call) in self.calls.range((n, 0)..=(n, u64::MAX)) {
                    let valid = call.id.is_some()
                        && call.name.is_some()
                        && (call.kind.as_deref() == Some("custom") || valid_arguments(&call.args));
                    if !valid && partial {
                        continue;
                    }
                    if !valid || !ids.insert(&call.id) {
                        return Err("invalid completed Chat tool call");
                    }
                    if translate && !document {
                        calls.push(json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.args}}));
                    }
                }
                if !partial && (reason == "tool_calls") == ids.is_empty() {
                    return Err("Chat finish reason conflicts with completed tool calls");
                }
                self.calls.retain(|(index, _), _| *index != n);
                if !calls.is_empty() {
                    if choice[field].is_null() {
                        choice[field] = json!({});
                    }
                    let target = choice[field]
                        .as_object_mut()
                        .ok_or("invalid final Chat delta")?;
                    target.insert("tool_calls".into(), Value::Array(calls));
                }
            }
        }
        if document {
            self.eof().map(Some).ok_or("missing Chat finish reason")
        } else {
            Ok(None)
        }
    }
}
