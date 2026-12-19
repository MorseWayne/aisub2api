use super::*;

fn native(data: Value) -> ProviderEvent {
    ProviderEvent::openai_responses(
        SseEvent {
            event: data["type"].as_str().unwrap().to_owned(),
            data,
        },
        Vec::new(),
    )
}

fn both(data: Vec<Value>) -> (Vec<Value>, Value) {
    let events: Vec<_> = data.into_iter().map(native).collect();
    let options = ChatCompletionsOptions {
        model: "fixture".into(),
        include_usage: false,
    };
    let mut encoder = DownstreamProtocol::ChatCompletions(options.clone()).stream_encoder();
    let body = String::from_utf8(
        events
            .iter()
            .flat_map(|e| encoder.encode_event(e))
            .flatten()
            .collect(),
    )
    .unwrap();
    assert!(body.ends_with("data: [DONE]\n\n"));
    let chunks = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|s| *s != "[DONE]")
        .map(|s| serde_json::from_str::<Value>(s).unwrap()["choices"][0].clone())
        .collect();
    (
        chunks,
        native_chat_completion_response(&events, &options)
            .unwrap()
            .unwrap()["choices"][0]
            .clone(),
    )
}

#[test]
fn overlapping_message_snapshots_emit_only_missing_text_and_keep_citations() {
    let item = |s| json!({"type":"message","content":[{"type":"output_text","text":s}]});
    let mut second = item("B");
    second["content"][0]["annotations"] = json!([{"type":"url_citation","title":"fixture","url":"https://example.org","start_index":0,"end_index":1}]);
    let (chunks, result) = both(vec![
        json!({"type":"response.output_text.delta","output_index":0,"delta":"你"}),
        json!({"type":"response.output_item.added","output_index":1,"item":item("")}),
        json!({"type":"response.output_item.done","output_index":0,"item":item("你好")}),
        json!({"type":"response.completed","response":{"status":"completed","output":[item("你好"),second]}}),
    ]);
    assert_eq!(
        chunks
            .iter()
            .filter_map(|c| c["delta"]["content"].as_str())
            .collect::<String>(),
        "你好B"
    );
    assert_eq!(result["message"]["content"], "你好B");
    assert_eq!(
        result["message"]["annotations"][0]["url_citation"]["start_index"],
        2
    );
}

#[test]
fn incomplete_reason_takes_precedence_over_partial_functions_and_refusal_is_not_content() {
    for (reason, expected) in [
        ("max_output_tokens", "length"),
        ("content_filter", "content_filter"),
    ] {
        let tool = json!({"type":"function_call","call_id":"c","name":"client_action","arguments":"{\"n\":"});
        let (chunks, result) = both(vec![
            json!({"type":"response.refusal.delta","output_index":0,"delta":"No"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":reason},"output":[{"type":"message","content":[{"type":"refusal","refusal":"No."}]},tool]}}),
        ]);
        assert_eq!(chunks.last().unwrap()["finish_reason"], expected);
        assert_eq!(result["finish_reason"], expected);
        assert_eq!(result["message"]["refusal"], "No.");
        assert!(result["message"]["content"].is_null());
        assert_eq!(
            chunks
                .iter()
                .filter_map(|c| c["delta"]["refusal"].as_str())
                .collect::<String>(),
            "No."
        );
    }
}

#[test]
fn hosted_search_is_not_a_client_function_even_if_names_match() {
    for client in [false, true] {
        let hosted = json!({"type":"web_search_call","id":"hosted","status":"completed"});
        let mut output = vec![
            hosted.clone(),
            json!({"type":"message","content":[{"type":"output_text","text":"answer"}]}),
        ];
        if client {
            output.push(json!({"type":"function_call","call_id":"client","name":"web_search","arguments":"{}"}));
        }
        let (chunks, result) = both(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":hosted}),
            json!({"type":"response.completed","response":{"status":"completed","output":output}}),
        ]);
        assert_eq!(result["message"]["content"], "answer");
        let expected = if client { "tool_calls" } else { "stop" };
        assert_eq!(chunks.last().unwrap()["finish_reason"], expected);
        assert_eq!(result["finish_reason"], expected);
        assert_eq!(
            result["message"]["tool_calls"]
                .as_array()
                .map_or(0, Vec::len),
            usize::from(client)
        );
        assert!(!serde_json::to_string(&chunks).unwrap().contains("hosted"));
    }
}

#[tokio::test]
async fn chat_spend_and_route_limits_keep_status_code_and_retry_contract() {
    for (code, error, retry) in [
        (
            "project_spend_limit_exceeded",
            ProviderError::InvalidRequest("budget".into()),
            "false",
        ),
        (
            "route_rate_limit_exceeded",
            ProviderError::RateLimited {
                retry_after: Some(3),
            },
            "true",
        ),
    ] {
        let error = error.with_upstream_metadata(UpstreamErrorMetadata {
            status: 429,
            code: Some(code.into()),
            ..Default::default()
        });
        let response =
            provider_error_response(&DownstreamProtocol::chat_completions("m", false), &error);
        assert_eq!(response.status(), 429);
        assert_eq!(response.headers()["x-should-retry"], retry);
        if retry == "true" {
            assert_eq!(response.headers()["retry-after"], "3");
        }
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            code
        );
    }
}
