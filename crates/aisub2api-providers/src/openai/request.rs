use aisub2api_protocol::messages::*;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use crate::openai_compat::supports_sampling_parameters;

pub(super) fn convert_request(req: &MessagesRequest) -> Value {
    aisub2api_protocol::messages_to_chat::convert(req, supports_sampling_parameters(req))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base_request(messages: Vec<Message>) -> MessagesRequest {
        MessagesRequest {
            model: "gpt-4.1".to_string(),
            system: Some(SystemPrompt::Text("Be brief.".to_string())),
            messages,
            max_tokens: Some(1024),
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: true,
            tools: None,
            tool_choice: None,
            thinking: None,
            metadata: None,
            extra: HashMap::new(),
        }
    }

    #[test]
    fn convert_request_maps_tools_results_and_reasoning() {
        let req = base_request(vec![
            Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![
                    Content::Thinking {
                        thinking: "plan".to_string(),
                        signature: None,
                    },
                    Content::ToolUse {
                        id: "call_1".to_string(),
                        name: "read".to_string(),
                        input: json!({"path": "README.md"}),
                    },
                ]),
            },
            Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![Content::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: Some(Value::String("done".to_string())),
                    is_error: None,
                }]),
            },
        ]);

        let body = convert_request(&req);

        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["reasoning_content"], "plan");
        assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(body["messages"][2]["role"], "tool");
        assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
    }

    #[test]
    fn convert_request_normalizes_named_tool_choice() {
        let mut req = base_request(vec![Message {
            role: Role::User,
            content: MessageContent::Text("Search docs".to_string()),
        }]);
        req.tool_choice = Some(json!({"type": "tool", "name": "WebSearch"}));

        let body = convert_request(&req);

        assert_eq!(
            body["tool_choice"],
            json!({"type": "function", "function": {"name": "WebSearch"}})
        );
    }

    #[test]
    fn convert_request_preserves_parallel_tool_calls() {
        let mut req = base_request(vec![Message {
            role: Role::User,
            content: MessageContent::Text("Use one tool".to_string()),
        }]);
        req.extra
            .insert("parallel_tool_calls".to_string(), json!(false));

        let body = convert_request(&req);

        assert_eq!(body["parallel_tool_calls"], false);
    }

    #[test]
    fn convert_request_maps_image_blocks_to_chat_image_url_parts() {
        let req = base_request(vec![Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![Content::Unknown(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "AAAA",
                }
            }))]),
        }]);

        let body = convert_request(&req);

        assert_eq!(body["messages"][1]["content"][0]["type"], "image_url");
        assert_eq!(
            body["messages"][1]["content"][0]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
    }

    #[test]
    fn convert_request_omits_sampling_for_reasoning_requests() {
        let mut req = base_request(vec![Message {
            role: Role::User,
            content: MessageContent::Text("Think deeply".to_string()),
        }]);
        req.model = "deepseek-v4-pro".to_string();
        req.temperature = Some(0.2);
        req.top_p = Some(0.9);
        req.extra
            .insert("reasoning_effort".to_string(), json!("medium"));

        let body = convert_request(&req);

        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn convert_request_keeps_sampling_for_non_reasoning_requests() {
        let mut req = base_request(vec![Message {
            role: Role::User,
            content: MessageContent::Text("Answer briefly".to_string()),
        }]);
        req.temperature = Some(0.2);
        req.top_p = Some(0.9);

        let body = convert_request(&req);

        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert!((body["top_p"].as_f64().unwrap() - 0.9).abs() < 1e-6);
    }
}
