//! Materialize an already validated document directly. No streaming codec is
//! involved in the JSON -> JSON path, even when the upstream supplied deltas.
use crate::{
    Frame, ProviderUsageMetadata, SseEvent,
    reasoning_markers::{TextSegment, split_text},
    responses::{reasoning_item_text, response_stop_reason, web_search_result_content},
    signature::is_gpt_signature,
};
use aisub2api_core::ReasoningMarkerMode;
use serde_json::{Value, json};

fn text(blocks: &mut Vec<Value>, s: &str, mode: ReasoningMarkerMode) {
    for segment in split_text(s, mode) {
        match segment {
            TextSegment::Text(t) => blocks.push(json!({"type":"text","text":t})),
            TextSegment::Reasoning(t) => blocks.push(json!({"type":"thinking","thinking":t})),
        }
    }
}

fn function(
    blocks: &mut Vec<Value>,
    id: &Value,
    name: &Value,
    arguments: &Value,
    partial: bool,
) -> Result<(), &'static str> {
    let input = arguments
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    if let Some(input) = input.filter(Value::is_object)
        && id.is_string()
        && name.is_string()
    {
        blocks.push(json!({"type":"tool_use","id":id,"name":name,"input":input}));
    } else if !partial {
        return Err("invalid tool call in completed document");
    }
    Ok(())
}

fn from_responses(
    blocks: &mut Vec<Value>,
    r: &Value,
    mode: ReasoningMarkerMode,
) -> Result<&'static str, &'static str> {
    let reason = response_stop_reason(r, false);
    let partial = matches!(reason, "max_tokens" | "refusal");
    for item in r["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if let Some(s) = part["text"].as_str().or_else(|| part["refusal"].as_str()) {
                        text(blocks, s, mode)
                    }
                }
            }
            Some("reasoning") => {
                let thinking = reasoning_item_text(item);
                let mut b = json!({"type":"thinking","thinking":thinking});
                if let Some(s) = item["encrypted_content"]
                    .as_str()
                    .filter(|s| is_gpt_signature(s))
                {
                    b["signature"] = json!(s)
                }
                if !thinking.is_empty() || b["signature"].is_string() {
                    blocks.push(b)
                }
            }
            Some("function_call") => function(
                blocks,
                &item["call_id"],
                &item["name"],
                &item["arguments"],
                partial,
            )?,
            Some("custom_tool_call")
                if item["call_id"].is_string()
                    && item["name"].is_string()
                    && item["input"].is_string() =>
            {
                blocks.push(json!({"type":"tool_use","id":item["call_id"],"name":item["name"],"input":{"input":item["input"]}}));
            }
            Some("web_search_call") => {
                let id = item["id"]
                    .as_str()
                    .or(item["call_id"].as_str())
                    .ok_or("missing search identity")?;
                let query = item["action"]["query"]
                    .as_str()
                    .or(item["query"].as_str())
                    .unwrap_or("");
                let input = if query.is_empty() {
                    json!({})
                } else {
                    json!({"query":query})
                };
                blocks.push(
                    json!({"type":"server_tool_use","id":id,"name":"web_search","input":input}),
                );
                blocks.push(json!({"type":"web_search_tool_result","tool_use_id":id,"content":web_search_result_content(item)}));
            }
            _ => {}
        }
    }
    Ok(reason)
}

fn from_chat<'a>(
    blocks: &mut Vec<Value>,
    d: &'a Value,
    mode: ReasoningMarkerMode,
) -> Result<&'a str, &'static str> {
    let c = &d["choices"][0];
    let msg = &c["message"];
    if let Some(s) = msg["reasoning_content"].as_str().filter(|v| !v.is_empty()) {
        blocks.push(json!({"type":"thinking","thinking":s}))
    }
    if let Some(s) = msg["content"].as_str().or(msg["refusal"].as_str()) {
        text(blocks, s, mode)
    }
    let reason = match c["finish_reason"].as_str().ok_or("missing finish reason")? {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "content_filter" => "refusal",
        "tool_calls" => "tool_use",
        s => s,
    };
    for tc in msg["tool_calls"].as_array().into_iter().flatten() {
        function(
            blocks,
            &tc["id"],
            &tc["function"]["name"],
            &tc["function"]["arguments"],
            matches!(reason, "max_tokens" | "refusal"),
        )?
    }
    Ok(reason)
}

/// The lifecycle guarantees identity, tool completeness and a checked terminal.
pub fn messages(
    frame: &Frame,
    usage: &ProviderUsageMetadata,
    mode: ReasoningMarkerMode,
) -> Result<Frame, &'static str> {
    let mut blocks = Vec::new();
    let (doc, reason) = match frame {
        Frame::Responses(e) => {
            let r = &e.data["response"];
            (r, from_responses(&mut blocks, r, mode)?)
        }
        Frame::Chat(e) => (&e.data, from_chat(&mut blocks, &e.data, mode)?),
        _ => return Err("expected Chat or Responses document"),
    };
    let id = doc["id"]
        .as_str()
        .map(|s| s.replacen("resp_", "msg_", 1))
        .unwrap_or_else(|| format!("msg_{}", uuid::Uuid::new_v4().simple()));
    let data = json!({"type":"message","role":"assistant","id":id,"model":doc["model"],"content":blocks,"stop_reason":reason,"stop_sequence":null,"usage":usage});
    Ok(Frame::Messages(SseEvent {
        event: "message".into(),
        data,
    }))
}
