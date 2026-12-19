//! Native Chat delivery keeps choices, extensions, refusals and tool kinds intact.
use crate::http::{
    ResponsePayloadLimits, map_upstream_response, next_upstream_stream_item,
    read_upstream_response_json,
};
use crate::provider::{ProviderError, UpstreamResponse};
use crate::sse::{SseDecoder, is_sse_done, parse_sse_json_value};
use aisub2api_protocol::{Frame, SseEvent};
use futures::StreamExt;
use serde_json::Value;
use std::collections::HashSet;

fn invalid() -> ProviderError {
    ProviderError::Network("invalid or incomplete upstream Chat completion".into())
}

pub async fn receive(
    response: reqwest::Response,
    stream: bool,
    limits: ResponsePayloadLimits,
    choices: u64,
) -> Result<UpstreamResponse, ProviderError> {
    if !response.status().is_success() {
        return Err(map_upstream_response(response).await);
    }
    let headers = response.headers().clone();
    if !stream {
        let data: Value = read_upstream_response_json(
            response,
            limits.max_response_body_bytes,
            "invalid Chat response",
        )
        .await?;
        let rows = data["choices"].as_array().ok_or_else(invalid)?;
        if !data["error"].is_null()
            || rows.len() as u64 != choices
            || rows
                .iter()
                .any(|c| !c["message"].is_object() || !c["finish_reason"].is_string())
        {
            return Err(invalid());
        }
        let frame = Frame::Chat(SseEvent {
            event: "chat.completion".into(),
            data,
        });
        return Ok(UpstreamResponse {
            headers,
            stream: Box::pin(futures::stream::once(async { Ok(frame) })),
        });
    }
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    tokio::spawn(async move {
        let mut reader = response.bytes_stream();
        let mut frames = SseDecoder::new(limits.max_sse_frame_bytes);
        let mut finished = HashSet::new();
        let result: Result<(), ProviderError> = async {
            loop {
                let chunk = tokio::select! {
                    _=tx.closed()=>return Ok(()),
                    chunk=next_upstream_stream_item(reader.next())=>chunk?,
                };
                let eof = !matches!(chunk, Some(Ok(_)));
                if let Some(Ok(chunk)) = chunk {
                    frames.push(&chunk).map_err(|_| {
                        ProviderError::ResponseTooLarge(
                            "Chat SSE frame exceeds configured limit".into(),
                        )
                    })?;
                }
                while let Some(raw) = if eof {
                    frames.finish().map_err(|_| {
                        ProviderError::ResponseTooLarge(
                            "Chat SSE frame exceeds configured limit".into(),
                        )
                    })?
                } else {
                    frames.next_frame()
                } {
                    if is_sse_done(&raw) {
                        return if finished.len() as u64 == choices {
                            Ok(())
                        } else {
                            Err(invalid())
                        };
                    }
                    if !raw.lines().any(|l| l.starts_with("data:")) {
                        continue;
                    }
                    let data = parse_sse_json_value(&raw).ok_or_else(invalid)?;
                    if !data["error"].is_null() {
                        return Err(ProviderError::UpstreamError {
                            status: 502,
                            body: data.to_string(),
                        });
                    }
                    for c in data["choices"].as_array().ok_or_else(invalid)? {
                        let i = c["index"].as_u64().ok_or_else(invalid)?;
                        if i >= choices || finished.contains(&i) {
                            return Err(invalid());
                        }
                        if c["finish_reason"].is_string() {
                            finished.insert(i);
                        }
                    }
                    if tx
                        .send(Ok(Frame::Chat(SseEvent {
                            event: "chat.completion.chunk".into(),
                            data,
                        })))
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                if eof {
                    return if finished.len() as u64 == choices {
                        Ok(())
                    } else {
                        Err(invalid())
                    };
                }
            }
        }
        .await;
        if let Err(error) = result {
            let _ = tx.send(Err(error)).await;
        }
    });
    Ok(UpstreamResponse {
        headers,
        stream: Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    fn limits() -> ResponsePayloadLimits {
        ResponsePayloadLimits {
            max_sse_frame_bytes: 1024 * 1024,
            max_response_body_bytes: 1024 * 1024,
        }
    }
    fn stream_openai_response(
        resp: reqwest::Response,
    ) -> futures::stream::BoxStream<'static, Result<SseEvent, ProviderError>> {
        let mut adapter = aisub2api_protocol::chat_to_messages::StreamConverter::new();
        futures::stream::once(async move { receive(resp, true, limits(), 1).await.unwrap().stream })
            .flatten()
            .flat_map(move |r| {
                let events: Vec<Result<_, _>> = match r {
                    Ok(frame) => adapter
                        .observe(&frame.event().data)
                        .into_iter()
                        .map(Ok)
                        .collect(),
                    Err(e) => vec![Err(e)],
                };
                futures::stream::iter(events)
            })
            .boxed()
    }
    #[tokio::test]
    async fn test_stream_openai_ignores_trailing_chunk_eof_after_finish_reason() {
        let body = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let mut stream = stream_openai_response(response);
        let mut events = Vec::new();

        while let Some(item) = stream.next().await {
            events.push(item.expect("completed stream should ignore trailing chunk EOF"));
        }

        assert!(events.iter().any(|event| event.event == "message_stop"));
    }

    #[tokio::test]
    async fn test_stream_openai_ignores_chunk_eof_after_undelimited_finish_reason() {
        let body = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let mut stream = stream_openai_response(response);
        let mut events = Vec::new();

        while let Some(item) = stream.next().await {
            events.push(item.expect("terminal frame should be flushed before chunk EOF"));
        }

        assert!(events.iter().any(|event| event.event == "message_stop"));
    }

    #[tokio::test]
    async fn test_chat_rejects_done_without_finish_reason() {
        let body = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let events = stream_openai_response(response).collect::<Vec<_>>().await;
        assert!(events.iter().any(Result::is_err));
    }

    #[tokio::test]
    async fn test_stream_openai_errors_on_midstream_chunk_eof() {
        let body = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let mut stream = stream_openai_response(response);
        let mut saw_network_error = false;

        while let Some(item) = stream.next().await {
            if matches!(item, Err(ProviderError::Network(_))) {
                saw_network_error = true;
                break;
            }
        }

        assert!(
            saw_network_error,
            "mid-stream chunk EOF must produce an error"
        );
    }

    #[tokio::test]
    async fn test_stream_openai_errors_on_clean_eof_without_terminal_event() {
        let body = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
        let response = response_from_body("text/event-stream", body).await;
        let mut stream = stream_openai_response(response);
        let mut saw_truncated_error = false;

        while let Some(item) = stream.next().await {
            if let Err(ProviderError::Network(message)) = item
                && message.contains("incomplete upstream Chat")
            {
                saw_truncated_error = true;
                break;
            }
        }

        assert!(
            saw_truncated_error,
            "clean EOF before finish_reason or [DONE] must produce an error"
        );
    }

    #[tokio::test]
    async fn test_stream_openai_observer_sees_late_usage_chunk() {
        let body = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"completion_tokens_details\":{\"reasoning_tokens\":1}}}\n\n",
            "data: [DONE]\n\n",
        );
        let response = response_from_unterminated_chunked_body("text/event-stream", body).await;
        let events = receive(response, true, limits(), 1)
            .await
            .unwrap()
            .stream
            .collect::<Vec<_>>()
            .await;
        let usage = &events.last().unwrap().as_ref().unwrap().event().data["usage"];
        assert_eq!(usage["completion_tokens"], 2);
        assert_eq!(usage["completion_tokens_details"]["reasoning_tokens"], 1);
    }

    async fn response_from_unterminated_chunked_body(
        content_type: &str,
        body: &str,
    ) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let content_type = content_type.to_string();
        let body = body.to_string();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{body}\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    async fn response_from_body(content_type: &str, body: &str) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let content_type = content_type.to_string();
        let body = body.to_string();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }
}
