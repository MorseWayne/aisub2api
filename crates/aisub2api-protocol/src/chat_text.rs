//! Responses may report a part incrementally, as a snapshot, or both. The wire
//! identity is (output_index, content_index), not the last active message.
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct ChatText {
    pub conflict: bool,
    parts: BTreeMap<(u64, u64), TextPart>,
}

#[derive(Default)]
struct TextPart {
    field: &'static str,
    text: String,
    annotations: Vec<Value>,
}

impl ChatText {
    pub fn observe(&mut self, event: &Value, mut emit: impl FnMut(&str, &str)) {
        self.observe_part(event, |_, field, text| emit(field, text));
    }

    pub fn observe_part(&mut self, event: &Value, mut emit: impl FnMut((u64, u64), &str, &str)) {
        let output = event["output_index"].as_u64().unwrap_or(0);
        let index = event["content_index"].as_u64().unwrap_or(0);
        match event["type"].as_str() {
            Some(kind @ ("response.output_text.delta" | "response.refusal.delta")) => {
                let field = if kind == "response.refusal.delta" {
                    "refusal"
                } else {
                    "content"
                };
                let part = self.parts.entry((output, index)).or_default();
                part.field = field;
                if let Some(delta) = event["delta"].as_str() {
                    part.text.push_str(delta);
                    emit((output, index), field, delta);
                }
            }
            Some("response.output_text.done") => {
                self.snapshot((output, index), "content", &event["text"], &mut emit)
            }
            Some("response.refusal.done") => {
                self.snapshot((output, index), "refusal", &event["refusal"], &mut emit)
            }
            Some("response.content_part.added" | "response.content_part.done") => {
                self.part(output, index, &event["part"], &mut emit)
            }
            Some("response.output_item.done") => self.item(output, &event["item"], &mut emit),
            Some("response.completed" | "response.incomplete") => {
                for (i, item) in event["response"]["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    self.item(i as u64, item, &mut emit);
                }
            }
            _ => {}
        }
    }

    fn item(&mut self, output: u64, item: &Value, emit: &mut impl FnMut((u64, u64), &str, &str)) {
        if item["type"] != "message" {
            return;
        }
        for (index, part) in item["content"].as_array().into_iter().flatten().enumerate() {
            self.part(output, index as u64, part, emit);
        }
    }

    fn part(
        &mut self,
        output: u64,
        index: u64,
        part: &Value,
        emit: &mut impl FnMut((u64, u64), &str, &str),
    ) {
        let key = (output, index);
        match part["type"].as_str() {
            Some("output_text") => {
                self.snapshot(key, "content", &part["text"], emit);
                if let Some(annotations) = part["annotations"].as_array()
                    && !annotations.is_empty()
                {
                    self.parts
                        .entry(key)
                        .or_default()
                        .annotations
                        .clone_from(annotations);
                }
            }
            Some("refusal") => self.snapshot(key, "refusal", &part["refusal"], emit),
            _ => {}
        }
    }

    fn snapshot(
        &mut self,
        key: (u64, u64),
        field: &'static str,
        value: &Value,
        emit: &mut impl FnMut((u64, u64), &str, &str),
    ) {
        let Some(text) = value.as_str() else { return };
        let part = self.parts.entry(key).or_default();
        part.field = field;
        if !part.text.is_empty() && !text.starts_with(&part.text) {
            self.conflict = true;
            return;
        }
        if let Some(suffix) = text.strip_prefix(&part.text)
            && !suffix.is_empty()
        {
            emit(key, field, suffix);
            part.text.push_str(suffix);
        }
    }

    pub fn into_message(self) -> (String, String, Vec<Value>) {
        let (mut text, mut refusal, mut annotations) = (String::new(), String::new(), Vec::new());
        let mut offset = 0u64;
        for part in self.parts.into_values() {
            if part.field == "refusal" {
                refusal.push_str(&part.text);
                continue;
            }
            for a in &part.annotations {
                if a["type"] == "url_citation"
                    && let (Some(url), Some(title), Some(start), Some(end)) = (
                        a["url"].as_str(),
                        a["title"].as_str(),
                        a["start_index"].as_u64(),
                        a["end_index"].as_u64(),
                    )
                {
                    annotations.push(json!({"type":"url_citation","url_citation":{"url":url,"title":title,"start_index":start.saturating_add(offset),"end_index":end.saturating_add(offset)}}));
                }
            }
            offset += part.text.chars().count() as u64;
            text.push_str(&part.text);
        }
        (text, refusal, annotations)
    }
}
