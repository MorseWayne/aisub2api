//! Integration tests for aisub2api server.

use std::collections::HashMap;

use aisub2api_config::Settings;
use aisub2api_config::settings::{
    AdminConfig, HttpConfig, LimitsConfig, LogConfig, ModelAliasConfig, ModelConfig,
    ObservabilityConfig, ProviderConfig, ProviderType, ServerConfig,
};
use aisub2api_server::AppState;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use tokio::net::TcpListener;

/// Create a test Settings pointing to the given upstream URL.
fn test_settings(upstream_url: &str, auth_token: &str) -> Settings {
    let mut providers = HashMap::new();
    providers.insert(
        "openai".to_string(),
        ProviderConfig {
            api_key: "test-key".to_string(),
            base_url: upstream_url.to_string(),
            proxy: String::new(),
            provider_type: Some(ProviderType::OpenAI),
            chatgpt: None,
            runtime: Default::default(),
            reasoning_markers: Default::default(),
        },
    );

    Settings {
        providers,
        model: ModelConfig {
            default: ModelAliasConfig::new("openai/gpt-4"),
            reasoning: None,
            opus: None,
            sonnet: None,
            haiku: None,
        },
        server: ServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            auth_token: auth_token.to_string(),
            ..ServerConfig::default()
        },
        admin: AdminConfig { auth_token: None },
        limits: LimitsConfig {
            rate_limit: 100,
            rate_window: 60,
            max_concurrency: 10,
            max_concurrency_queue: 32,
            provider_max_concurrency: 10,
            provider_max_concurrency_queue: 16,
            model_cache_ttl_seconds: 3600,
            ..LimitsConfig::default()
        },
        http: HttpConfig::default(),
        log: LogConfig::default(),
        observability: ObservabilityConfig::default(),
    }
}

/// Start a mock OpenAI server that returns SSE responses.
/// Returns the base URL of the mock server.
async fn start_mock_openai() -> String {
    let app = Router::new()
        .route("/chat/completions", post(mock_chat_completions))
        .route("/responses", post(mock_responses))
        .route("/models", get(mock_models));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{}", addr);

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    base_url
}

/// Mock /chat/completions endpoint.
async fn mock_chat_completions(Json(payload): Json<serde_json::Value>) -> Response {
    if !payload["stream"].as_bool().unwrap_or(false) {
        return Json(json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "model": "gpt-4",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Hello world"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 4,
                "completion_tokens": 2,
                "total_tokens": 6
            }
        }))
        .into_response();
    }

    let sse_data = r#"data: {"id":"chatcmpl-test","object":"chat.completion.chunk","model":"gpt-4","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello"},"finish_reason":null}]}

data: {"id":"chatcmpl-test","object":"chat.completion.chunk","model":"gpt-4","choices":[{"index":0,"delta":{"content":" world"},"finish_reason":null}]}

data: {"id":"chatcmpl-test","object":"chat.completion.chunk","model":"gpt-4","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: {"id":"chatcmpl-test","object":"chat.completion.chunk","model":"gpt-4","choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}

data: [DONE]

"#;

    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from(sse_data))
        .unwrap()
}

/// Mock native /responses endpoint. Assertions here verify that the proxy did
/// not translate or discard Codex-specific input items.
async fn mock_responses(headers: HeaderMap, Json(payload): Json<serde_json::Value>) -> Response {
    assert_eq!(headers["authorization"], "Bearer test-key");
    assert_eq!(headers["x-codex-turn-state"], "turn-state-1");
    assert!(headers.get("x-api-key").is_none());
    assert!(headers.get("cookie").is_none());
    assert_eq!(payload["stream"], true);
    assert_eq!(payload["store"], false);
    assert!(payload.get("background").is_none());
    assert_eq!(payload["future_option"], json!({"enabled": true}));
    if payload
        .pointer("/metadata/verify_structured_outputs")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        assert_eq!(payload["max_output_tokens"], 512);
        assert_eq!(headers["x-codex-exclude"], "tools,usage.attribution");
        assert_eq!(
            headers["x-codex-exclude-stream-fields"],
            "delta.sequence_number,reasoning.added.encrypted_content"
        );
        assert_eq!(payload["temperature"], 0.2);
        assert_eq!(payload["top_p"], 0.9);
        assert_eq!(payload["text"]["format"]["type"], "json_schema");
        assert_eq!(payload["text"]["format"]["name"], "verification");
        assert_eq!(
            payload["text"]["format"]["schema"]["additionalProperties"],
            false
        );
    }
    let input = payload["input"].as_array().expect("Responses input array");
    assert!(input.iter().any(|item| item["type"] == "additional_tools"));
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "configuration_update")
    );
    assert!(input.iter().any(|item| {
        item["type"] == "function_call_output"
            && item.get("call_id").is_none()
            && item["name"] == "notifications"
    }));

    let is_compaction = input
        .iter()
        .any(|item| item["type"] == "compaction_trigger");
    assert_eq!(payload["input"], json!(native_codex_input(is_compaction)));
    let force_failure = payload
        .pointer("/metadata/force_failure")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let sse_data = if force_failure {
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-failed\",\"model\":\"gpt-5.6-sol\",\"status\":\"in_progress\"}}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp-failed\",\"model\":\"gpt-5.6-sol\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"retry in 2s\"}}}\n\n",
        )
    } else if is_compaction {
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-compact\",\"model\":\"gpt-5.6-sol\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"cmp-1\",\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-compact\",\"model\":\"gpt-5.6-sol\",\"status\":\"completed\",\"output\":[{\"id\":\"cmp-1\",\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}],\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"total_tokens\":6}}}\n\n",
        )
    } else {
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-test\",\"model\":\"gpt-5.6-sol\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"Hello\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg-1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello\",\"annotations\":[]}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-test\",\"model\":\"gpt-5.6-sol\",\"status\":\"completed\",\"output\":[{\"id\":\"msg-1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"total_tokens\":6}}}\n\n",
        )
    };

    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("x-request-id", "req-native")
        .header("x-oai-request-id", "req-oai")
        .header("x-openai-request-id", "req-openai")
        .header("x-ms-request-id", "req-ms")
        .header("cf-ray", "ray-native")
        .header("openai-model", "gpt-5.6-sol")
        .header("x-codex-primary-used-percent", "42")
        .header("set-cookie", "upstream-secret=do-not-forward")
        .body(Body::from(sse_data))
        .unwrap()
}

/// Mock /models endpoint.
async fn mock_models() -> Json<serde_json::Value> {
    Json(json!({
        "data": [
            {"id": "gpt-4", "object": "model"},
            {"id": "gpt-4-mini", "object": "model"}
        ],
        "object": "list"
    }))
}

/// Start the proxy server on a random port. Returns the base URL.
async fn start_proxy(settings: Settings) -> String {
    let state = AppState::new(settings.clone(), None);
    let router = aisub2api_server::build_router(state, &settings);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{}", addr);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    // Give the server a moment to start
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    base_url
}

#[tokio::test]
async fn truncated_anthropic_text_stream_is_not_completed_successfully() {
    let partial = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_partial\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"usage\":{\"input_tokens\":4,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"PARTIAL_ONLY\"}}\n\n"
    );
    let mock = Router::new().route(
        "/v1/messages",
        post(move || async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from(partial))
                .unwrap()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut settings = test_settings(&upstream, "local-test-key");
    settings.providers.get_mut("openai").unwrap().provider_type = Some(ProviderType::Anthropic);
    let proxy = start_proxy(settings).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    for endpoint in ["/v1/messages", "/v1/chat/completions"] {
        let response = client
            .post(format!("{proxy}{endpoint}"))
            .header("x-api-key", "local-test-key")
            .json(&json!({
                "model":"openai/claude-sonnet-4-6", "stream":true,
                "messages":[{"role":"user","content":"local fixture"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(body.contains("PARTIAL_ONLY"));
        assert!(
            body.contains("ended before message_stop"),
            "{endpoint}: {body}"
        );
        assert!(body.contains("\"error\""));
        assert!(!body.contains("\"finish_reason\":\"stop\""));
    }
}

#[tokio::test]
async fn upstream_validation_errors_preserve_messages_recovery_contract() {
    let message = "tools.0.defer_loading: Extra inputs are not permitted";
    let mock = Router::new().route(
        "/v1/messages",
        post(move || async move {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"type": "error", "error": {
                    "type": "invalid_request_error", "message": message
                }})),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut settings = test_settings(&upstream, "local-test-key");
    settings.providers.get_mut("openai").unwrap().provider_type = Some(ProviderType::Anthropic);
    let proxy = start_proxy(settings).await;
    let response = reqwest::Client::new()
        .post(format!("{proxy}/v1/messages"))
        .header("x-api-key", "local-test-key")
        .json(&json!({
            "model": "openai/claude-sonnet-4-6",
            "stream": true,
            "messages": [{"role": "user", "content": "test"}],
            "tools": [{"name": "DeferredToolPlaceholder", "defer_loading": true,
                "input_schema": {"type": "object"}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["message"], message);
}

#[tokio::test]
async fn native_responses_keeps_gateway_spend_limit_guidance() {
    let mock = Router::new().route(
        "/responses",
        post(|| async {
            Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("x-ms-request-id", "req-gateway")
                .header("x-codex-active-limit", "codex_team")
                .header("x-codex-team-primary-reset-at", "1800000000")
                .header("x-codex-team-internal", "internal")
                .header("x-codex-primary-used-percent", "100")
                .header("x-codex-private", "internal")
                .body(Body::from(
                    json!({"error":{
                        "type":"usage_limit_reached", "code":"spend_limit_reached",
                        "message":"Contact the team administrator."
                    }})
                    .to_string(),
                ))
                .unwrap()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let proxy = start_proxy(test_settings(&upstream, "test-token")).await;
    let response = reqwest::Client::new()
        .post(format!("{proxy}/v1/responses"))
        .header("x-api-key", "test-token")
        .json(&json!({"model":"openai/gpt-4", "input":"hi", "stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["x-should-retry"], "false");
    assert_eq!(response.headers()["x-request-id"], "req-gateway");
    assert_eq!(response.headers()["x-codex-active-limit"], "codex_team");
    assert_eq!(
        response.headers()["x-codex-team-primary-reset-at"],
        "1800000000"
    );
    assert!(!response.headers().contains_key("x-codex-team-internal"));
    assert_eq!(response.headers()["x-codex-primary-used-percent"], "100");
    assert!(!response.headers().contains_key("x-codex-private"));
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "usage_limit_reached");
    assert_eq!(body["error"]["code"], "spend_limit_reached");
    assert_eq!(body["error"]["message"], "Contact the team administrator.");
}

#[tokio::test]
async fn upstream_forbidden_response_preserves_status_without_retries() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let captured_calls = calls.clone();
    let deny = move || {
        let calls = captured_calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header("content-type", "text/html")
                .header("x-request-id", "req-denied")
                .body(Body::from("<html><body>Unable to load site</body></html>"))
                .unwrap()
        }
    };
    let mock = Router::new()
        .route("/v1/messages", post(deny.clone()))
        .route("/responses", post(deny));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut settings = test_settings(&upstream, "local-test-key");
    let mut anthropic = settings.providers["openai"].clone();
    anthropic.provider_type = Some(ProviderType::Anthropic);
    settings
        .providers
        .insert("anthropic".to_string(), anthropic);
    let proxy = start_proxy(settings).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();

    for (index, endpoint) in ["/v1/messages", "/v1/chat/completions", "/v1/responses"]
        .into_iter()
        .enumerate()
    {
        let mut payload = json!({"model": "anthropic/claude-sonnet-4-6", "stream": true});
        if endpoint == "/v1/responses" {
            payload["model"] = json!("openai/gpt-4");
            payload["input"] = json!("local forbidden fixture");
        } else {
            payload["messages"] = json!([{"role": "user", "content": "local forbidden fixture"}]);
        }
        let response = client
            .post(format!("{proxy}{endpoint}"))
            .header("x-api-key", "local-test-key")
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{endpoint}");
        assert_eq!(response.headers()["x-should-retry"], "false");
        assert_eq!(response.headers()["x-upstream-status"], "403");
        assert_eq!(response.headers()["x-upstream-request-id"], "req-denied");
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["type"], "permission_error");
        assert_eq!(calls.load(Ordering::SeqCst), index + 1);
    }
}

#[tokio::test]
async fn claude_code_protocol_headers_reach_anthropic_without_client_credentials() {
    let received = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let capture = received.clone();
    let mock = Router::new().route(
        "/v1/messages",
        post(
            move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                let capture = capture.clone();
                async move {
                    capture.lock().await.push((headers.clone(), body.clone()));
                    // Overlap both requests so protocol headers must remain isolated.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    Json(json!({
                        "id": "msg-claude-fixture", "type": "message", "role": "assistant",
                        "model": body["model"], "content": [{"type": "text", "text": "OK"}],
                        "stop_reason": "end_turn", "stop_sequence": null,
                        "usage": {"input_tokens": 10, "output_tokens": 1}
                    }))
                }
            },
        ),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let mut settings = test_settings(&upstream, "downstream-token");
    settings.providers.get_mut("openai").unwrap().provider_type =
        Some(ProviderType::CustomAnthropic("gateway".to_string()));
    let proxy = start_proxy(settings).await;
    let mut body: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/claude_code/messages_request.json")).unwrap();
    body["model"] = json!("openai/claude-sonnet-4-6");
    body["stream"] = json!(false);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let call = |beta| {
        client
            .post(format!("{proxy}/v1/messages?beta=true"))
            .header("x-api-key", "downstream-token")
            .header("authorization", "Bearer downstream-token")
            .header("cookie", "client-cookie=do-not-forward")
            .header("anthropic-beta", "context-management-2025-06-27")
            .header("anthropic-beta", beta)
            .header("anthropic-version", "2023-01-01")
            .json(&body)
            .send()
    };
    let (first, second) = tokio::join!(call("effort-2025-11-24"), call("other-client-beta"));
    for response in [first.unwrap(), second.unwrap()] {
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["content"][0]["text"], "OK");
    }
    let captured = received.lock().await;
    assert_eq!(
        captured.len(),
        2,
        "different beta sets must not share an upstream request"
    );
    let mut betas = Vec::new();
    for (headers, body) in captured.iter() {
        assert_eq!(headers["x-api-key"], "test-key");
        assert!(headers.get("authorization").is_none());
        assert!(headers.get("cookie").is_none());
        assert_eq!(headers["anthropic-version"], "2023-01-01");
        let values: Vec<_> = headers
            .get_all("anthropic-beta")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0], "context-management-2025-06-27");
        betas.push(values[1].to_string());
        assert_eq!(body["model"], "claude-sonnet-4-6");
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["thinking"]["display"], "updates");
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        assert_eq!(body["context_management"]["edits"][0]["keep"], "all");
        assert!(body.get("anthropic-beta").is_none());
    }
    betas.sort();
    assert_eq!(betas, ["effort-2025-11-24", "other-client-beta"]);
}

#[tokio::test]
async fn astra_model_catalog_and_messages_use_responses_capabilities() {
    let mock = Router::new()
        .route("/models", get(|| async { Json(json!({"data":[{"id":"gpt-6-astra"}]})) }))
        .route("/responses", post(|Json(body): Json<serde_json::Value>| async move {
            assert_eq!(body["model"], "gpt-6-astra");
            assert_eq!(body["reasoning"]["effort"], "high");
            assert_eq!(body["text"]["verbosity"], "low");
            assert!(body.get("temperature").is_none());
            assert!(body.get("top_p").is_none());
            Response::builder().header("content-type", "text/event-stream").body(Body::from(concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-astra\",\"model\":\"gpt-6-astra\"}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"Hello Astra\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-astra\",\"status\":\"completed\",\"output\":[]}}\n\n"
            ))).unwrap()
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        axum::serve(listener, mock).await.unwrap();
    });
    let proxy = start_proxy(test_settings(&mock_url, "test-token")).await;
    let client = reqwest::Client::new();
    let catalog: serde_json::Value = client
        .get(format!("{proxy}/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let model = &catalog["data"][0];
    assert_eq!(model["qualified_id"], "openai/gpt-6-astra");
    assert_eq!(
        model["upstream_endpoints"],
        json!(["/chat/completions", "/responses"])
    );
    assert_eq!(
        model["capabilities"]["limits"],
        json!({
            "context_window": 1_050_000, "max_output_tokens": 128_000,
            "reasoning_effort_levels": ["low", "medium", "high", "xhigh", "max"]
        })
    );
    assert_eq!(model["capabilities"]["responses"]["streaming"], "optional");
    assert_eq!(model["capabilities"]["features"]["sampling"], "unsupported");
    let response = client
        .post(format!("{proxy}/v1/messages"))
        .header("x-api-key", "test-token")
        .json(&json!({
            "model":"openai/gpt-6-astra", "stream":true,
            "messages":[{"role":"user", "content":"hello"}],
            "thinking":{"type":"adaptive"}, "verbosity":"low", "max_tokens":1024
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("Hello Astra"));
    upstream.abort();
}

fn native_codex_input(compaction: bool) -> Vec<serde_json::Value> {
    let mut input = vec![
        json!({
            "id": "at-stable",
            "type": "additional_tools",
            "role": "developer",
            "tools": [{"type": "function", "name": "weather"}]
        }),
        json!({
            "type": "configuration_update",
            "reasoning": {"effort": "high"}
        }),
        json!({
            "type": "function_call_output",
            "name": "notifications",
            "namespace": "slack",
            "output": "Alice mentioned you"
        }),
        json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Hi"}, {"type":"input_image", "file_id":"file-native"}]
        }),
        json!({
            "type":"message", "role":"assistant", "phase":"partial_answer",
            "status":"completed", "encrypted_content":"opaque-output",
            "content":[{"type":"output_text", "text":"partial", "annotations":[], "logprobs":[]}]
        }),
        json!({
            "type":"additional_tools", "id":"at-incremental", "role":"developer",
            "tools":[{"type":"namespace", "name":"later", "tools":[]}]
        }),
    ];
    if compaction {
        input.push(json!({"type": "compaction_trigger"}));
    }
    input
}

#[tokio::test]
async fn test_health_endpoint() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/health", proxy_url))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn test_messages_with_valid_auth() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/v1/messages", proxy_url))
        .header("x-api-key", "test-token")
        .header("content-type", "application/json")
        .json(&json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "Hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    // Should contain SSE events
    assert!(body.contains("event: message_start"));
    assert!(body.contains("event: content_block_start"));
    assert!(body.contains("event: message_stop"));
}

#[tokio::test]
async fn test_non_streaming_messages_returns_complete_message() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/v1/messages", proxy_url))
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .json(&json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "Hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["content"][0]["text"], "Hello world");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["usage"]["input_tokens"], 4);
    assert_eq!(body["usage"]["output_tokens"], 2);
}

#[tokio::test]
async fn test_messages_with_invalid_auth() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/v1/messages", proxy_url))
        .header("x-api-key", "wrong-token")
        .header("content-type", "application/json")
        .json(&json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "authentication_error");
}

#[tokio::test]
async fn test_messages_no_auth_when_empty() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, ""); // empty auth token = no auth
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/v1/messages", proxy_url))
        .header("content-type", "application/json")
        .json(&json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "Hi"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_list_models() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/v1/models", proxy_url))
        .header("x-api-key", "test-token")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["object"], "list");
    assert_eq!(body["data"].as_array().unwrap().len(), 2);
    assert_eq!(body["data"][0]["id"], "gpt-4");
    assert_eq!(body["data"][0]["provider"], "openai");
    assert_eq!(body["data"][0]["qualified_id"], "openai/gpt-4");
    assert_eq!(body["data"][1]["id"], "gpt-4-mini");
}

#[tokio::test]
async fn test_admin_models_refresh_with_auth() {
    let mock_url = start_mock_openai().await;
    let mut settings = test_settings(&mock_url, "test-token");
    settings.admin.auth_token = Some("admin-secret".to_string());
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/admin/models/refresh", proxy_url))
        .header("authorization", "Bearer admin-secret")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["refreshed"]["openai"], 2);
    assert_eq!(body["model_cache"][0]["provider"], "openai");
    assert_eq!(body["model_cache"][0]["cached"], true);
    assert_eq!(body["model_cache"][0]["model_count"], 2);
    assert_eq!(body["model_cache"][0]["fresh"], true);
}

#[tokio::test]
async fn test_admin_config_without_auth() {
    let mock_url = start_mock_openai().await;
    let mut settings = test_settings(&mock_url, "test-token");
    settings.admin.auth_token = Some("admin-secret".to_string());
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/admin/config", proxy_url))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_admin_config_with_auth() {
    let mock_url = start_mock_openai().await;
    let mut settings = test_settings(&mock_url, "test-token");
    settings.admin.auth_token = Some("admin-secret".to_string());
    let proxy_url = start_proxy(settings).await;

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/admin/config", proxy_url))
        .header("authorization", "Bearer admin-secret")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["config"].is_string());
    // Config should have masked keys
    let config_str = body["config"].as_str().unwrap();
    assert!(config_str.contains("***"));
}

#[tokio::test]
async fn test_openai_chat_completions_non_streaming() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/chat/completions"))
        .header("authorization", "Bearer test-token")
        .json(&json!({
            "model": "gpt-4",
            "messages": [
                {"role": "developer", "content": "Be concise"},
                {"role": "user", "content": "Hi"}
            ],
            "max_tokens": 4096,
            "max_completion_tokens": 1200
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["model"], "gpt-4");
    assert_eq!(body["choices"][0]["message"]["role"], "assistant");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello world");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["prompt_tokens"], 4);
    assert_eq!(body["usage"]["completion_tokens"], 2);
}

#[tokio::test]
async fn test_openai_chat_completions_streaming() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/chat/completions"))
        .header("authorization", "Bearer test-token")
        .json(&json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Hi"}],
            "max_tokens": 4096,
            "max_completion_tokens": 8192,
            "stream": true,
            "stream_options": {"include_usage": true}
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let body = response.text().await.unwrap();
    assert!(body.contains("\"object\":\"chat.completion.chunk\""));
    assert!(body.contains("\"content\":\"Hello\""));
    assert!(body.contains("\"content\":\" world\""));
    assert!(body.contains("\"choices\":[]"));
    assert!(body.contains("\"usage\":{"));
    assert!(body.ends_with("data: [DONE]\n\n"));
}

#[tokio::test]
async fn test_openai_responses_defaults_to_non_streaming() {
    let app=Router::new().route("/responses",post(|Json(b):Json<serde_json::Value>|async move {
        assert_eq!(b["stream"],false);
        assert_eq!(b["store"],false);
        Json(json!({"object":"response","id":"resp_json","model":"gpt-4","status":"completed","output":[{"id":"item","type":"future","opaque":true}]}))
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/responses"))
        .header("x-api-key", "test-token")
        .header("x-codex-turn-state", "turn-state-1")
        .header("cookie", "downstream-secret=do-not-forward")
        .json(&json!({
            "model": "gpt-4",
            "instructions": "Be concise",
            "input": "Hi"
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value = response.json().await.unwrap();
    assert_eq!(result["id"], "resp_json");
    assert_eq!(
        result["output"][0],
        json!({"id":"item","type":"future","opaque":true})
    );
}

#[tokio::test]
async fn test_openai_responses_rejects_non_native_provider() {
    let mock_url = start_mock_openai().await;
    let mut settings = test_settings(&mock_url, "test-token");
    settings
        .providers
        .get_mut("openai")
        .expect("test provider")
        .provider_type = Some(ProviderType::Anthropic);
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/responses"))
        .header("x-api-key", "test-token")
        .json(&json!({
            "model": "gpt-4",
            "input": "Hi",
            "stream": true
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("native Responses"))
    );
}

#[tokio::test]
async fn test_openai_responses_streaming_preserves_structured_outputs_request() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/responses"))
        .header("x-api-key", "test-token")
        .header("x-codex-turn-state", "turn-state-1")
        .header("x-codex-exclude", "tools,usage.attribution")
        .header(
            "x-codex-exclude-stream-fields",
            "delta.sequence_number,reasoning.added.encrypted_content",
        )
        .header("cookie", "downstream-secret=do-not-forward")
        .json(&json!({
            "model": "gpt-4",
            "input": native_codex_input(false),
            "stream": true,
            "future_option": {"enabled": true},
            "max_output_tokens": 512,
            "temperature": 0.2,
            "top_p": 0.9,
            "metadata": {"verify_structured_outputs": true},
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "verification",
                    "schema": {
                        "type": "object",
                        "properties": {"ok": {"type": "boolean"}},
                        "required": ["ok"],
                        "additionalProperties": false
                    },
                    "strict": true
                }
            }
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-request-id"], "req-native");
    assert_eq!(response.headers()["x-oai-request-id"], "req-oai");
    assert_eq!(response.headers()["x-openai-request-id"], "req-openai");
    assert_eq!(response.headers()["x-ms-request-id"], "req-ms");
    assert_eq!(response.headers()["cf-ray"], "ray-native");
    assert_eq!(response.headers()["openai-model"], "gpt-5.6-sol");
    assert_eq!(response.headers()["x-codex-primary-used-percent"], "42");
    assert!(response.headers().get("set-cookie").is_none());
    let body = response.text().await.unwrap();
    assert!(body.contains("event: response.created"));
    assert!(body.contains("event: response.output_text.delta"));
    assert!(body.contains("\"delta\":\"Hello\""));
    assert!(body.contains("event: response.output_item.done"));
    assert!(body.contains("event: response.completed"));
    assert!(!body.contains("[DONE]"));
}

#[tokio::test]
async fn test_openai_responses_preserves_v2_compaction() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/responses"))
        .header("x-api-key", "test-token")
        .header("x-codex-turn-state", "turn-state-1")
        .json(&json!({
            "model": "gpt-4",
            "input": native_codex_input(true),
            "stream": true,
            "future_option": {"enabled": true}
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("event: response.output_item.done"));
    assert!(body.contains("\"type\":\"compaction\""));
    assert!(body.contains("\"encrypted_content\":\"opaque\""));
}

#[tokio::test]
async fn test_openai_responses_preserves_structured_failure() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .post(format!("{proxy_url}/v1/responses"))
        .header("x-api-key", "test-token")
        .header("x-codex-turn-state", "turn-state-1")
        .json(&json!({
            "model": "gpt-4",
            "input": native_codex_input(false),
            "stream": true,
            "future_option": {"enabled": true},
            "metadata": {"force_failure": true}
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains("event: response.failed"));
    assert!(body.contains("\"code\":\"rate_limit_exceeded\""));
    assert!(body.contains("\"message\":\"retry in 2s\""));
    assert!(!body.contains("upstream_stream_error"));
}

#[tokio::test]
async fn test_responses_websocket_probe_returns_upgrade_required() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;

    let response = reqwest::Client::new()
        .get(format!("{proxy_url}/v1/responses"))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
}

#[tokio::test]
async fn test_openai_endpoint_errors_use_openai_shape() {
    let mock_url = start_mock_openai().await;
    let settings = test_settings(&mock_url, "test-token");
    let proxy_url = start_proxy(settings).await;
    let client = reqwest::Client::new();

    let unauthorized = client
        .post(format!("{proxy_url}/v1/chat/completions"))
        .header("authorization", "Bearer wrong-token")
        .json(&json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "Hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = unauthorized.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "invalid_api_key");
    assert!(body.get("type").is_none());

    let stateful = client
        .post(format!("{proxy_url}/v1/responses"))
        .header("authorization", "Bearer test-token")
        .json(&json!({
            "model": "gpt-4",
            "input": "Hi",
            "stream": true,
            "previous_response_id": "resp_previous"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stateful.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = stateful.json().await.unwrap();
    assert_eq!(body["error"]["param"], "previous_response_id");
}

#[tokio::test]
async fn large_responses_history_reaches_upstream_intact() {
    // One real history item, including JSON framing, exactly fills the default limit.
    let limit = LimitsConfig::default().max_request_body_bytes;
    let mut body = json!({"model":"gpt-4","stream":true,"input":[{"role":"user","content":""}]});
    let content_bytes = limit - body.to_string().len();
    body["input"][0]["content"] = json!("x".repeat(content_bytes));
    let mock = Router::new().route("/responses", post(move |Json(request): Json<serde_json::Value>| async move {
        assert_eq!(request["input"][0]["content"].as_str().unwrap().len(), content_bytes);
        Response::builder().header("content-type","text/event-stream")
            .body(Body::from("data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_long\",\"status\":\"completed\",\"output\":[]}}\n\n")).unwrap()
    })).layer(axum::extract::DefaultBodyLimit::max(limit + 1024));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let settings = test_settings(
        &format!("http://{}", listener.local_addr().unwrap()),
        "test-token",
    );
    let upstream = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let proxy = start_proxy(settings).await;
    let response = reqwest::Client::new()
        .post(format!("{proxy}/v1/responses"))
        .bearer_auth("test-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("resp_long"));
    upstream.abort();
}

#[tokio::test]
async fn inference_body_limit_uses_actual_bytes_and_reloaded_settings() {
    use axum::body::{Bytes, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    let mut settings = test_settings("http://127.0.0.1:1", "test-token");
    let state = AppState::new(settings.clone(), None);
    let router = aisub2api_server::build_router(state.clone(), &settings);
    settings.limits.max_request_body_bytes = 64;
    state.apply_settings(settings).await.unwrap();

    for path in ["/v1/messages", "/v1/chat/completions", "/v1/responses"] {
        let chunks = [Bytes::from(" ".repeat(64)), Bytes::from_static(b"{")];
        let body = Body::from_stream(futures::stream::iter(chunks.map(Ok::<_, std::io::Error>)));
        let request = Request::post(path)
            .header("x-api-key", "test-token")
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let field = if path == "/v1/messages" {
            "type"
        } else {
            "code"
        };
        assert_eq!(json["error"][field], "request_too_large");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("64 bytes")
        );

        let unread = futures::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<Bytes, std::io::Error>>> {
                panic!("unauthorized request body was polled")
            },
        );
        let request = Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from_stream(unread))
            .unwrap();
        assert_eq!(
            router.clone().oneshot(request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let invalid = Request::post("/v1/responses")
        .header("x-api-key", "test-token")
        .header("content-type", "application/json")
        .body(Body::from("{"))
        .unwrap();
    let response = router.oneshot(invalid).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(json["error"]["code"], "invalid_json");
}
