use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn chunked_cleanup_is_bounded_on_stalled_and_oversized_tails() {
    timeout(
        Duration::from_secs(2),
        drain_chunked_tail(futures::stream::pending::<Result<Vec<u8>, ()>>()),
    )
    .await
    .expect("stalled body must be released");
    for tail in [vec![0; 64], Vec::new()] {
        let body =
            futures::stream::iter([Ok::<_, ()>(tail)]).chain(futures::stream::poll_fn(|_| {
                panic!("must not poll past the tail budget")
            }));
        drain_chunked_tail(body).await;
    }
}

/// The upstream deliberately withholds the zero chunk until the application
/// has received EOF. Draining before closing the channel would deadlock here.
#[tokio::test]
async fn completed_chunked_body_publishes_eof_before_recycling_the_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (end, receiver) = tokio::sync::oneshot::channel();
    let (sent, ack) = tokio::sync::oneshot::channel();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        async fn read_request(socket: &mut tokio::net::TcpStream) {
            let mut buf = Vec::new();
            let mut b = [0; 512];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut b).await.unwrap();
                assert_ne!(n, 0, "unexpected new connection");
                buf.extend_from_slice(&b[..n]);
            }
        }
        read_request(&mut socket).await;
        let event = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
        socket.write_all(format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/event-stream\r\n\r\n{:x}\r\n{event}\r\n",event.len()).as_bytes()).await.unwrap();
        receiver.await.unwrap();
        socket
            .write_all(b"e\r\ndata: [DONE]\n\n\r\n0\r\n\r\n")
            .await
            .unwrap();
        sent.send(()).unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let url = format!("http://{addr}/");
    let response = client.get(&url).send().await.unwrap();
    let mut stream = stream_native_responses_response_with_provider_observer(response, None, 1024);
    assert!(stream.next().await.unwrap().is_ok());
    assert!(stream.next().await.is_none());
    end.send(()).unwrap();
    ack.await.unwrap();
    // Allow the HTTP reader to observe the already-written terminator.
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(client.get(&url).send().await.unwrap().status(), 204);
    upstream.await.unwrap();
}

#[tokio::test]
async fn dropping_responses_consumer_closes_idle_upstream_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let length = socket.read(&mut buffer).await.unwrap();
            assert_ne!(length, 0);
            request.extend_from_slice(&buffer[..length]);
        }
        let event = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-cancel\",\"output\":[]}}\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
            event.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.read(&mut buffer).await.unwrap()
    });
    let response = reqwest::Client::new()
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    let mut stream =
        stream_native_responses_response_with_provider_observer(response, None, 1024 * 1024);
    let event = timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(event.native_event().is_some());
    drop(stream);
    assert_eq!(
        timeout(Duration::from_secs(2), upstream)
            .await
            .expect("dropping the consumer must close an idle upstream")
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn incomplete_terminal_event_closes_sse_and_records_usage() {
    for native in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let terminal = json!({"type":"response.incomplete","response":{
            "id":"resp-incomplete", "model":"gpt-6.1-sol", "status":"incomplete", "output":[],
            "incomplete_details":{"reason":"budget_exhausted"},
            "usage":{"input_tokens":10,"output_tokens":7,"output_tokens_details":{"reasoning_tokens":4}}
        }});
        let expected = terminal.clone();
        let upstream = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 1024];
            let mut request = Vec::new();
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let length = socket.read(&mut buffer).await.unwrap();
                assert_ne!(length, 0);
                request.extend_from_slice(&buffer[..length]);
            }
            let event = format!("data: {terminal}\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
                event.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.read(&mut buffer).await.unwrap()
        });
        let response = reqwest::Client::new()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap();
        let metadata = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&metadata);
        let observer: ProviderRequestObserver = Arc::new(move |event| {
            if let Some(value) = event.stream_metadata {
                observed.lock().unwrap().push(value);
            }
        });
        let mut stream = if native {
            stream_native_responses_response_with_provider_observer(
                response,
                Some(observer),
                1024 * 1024,
            )
        } else {
            stream_responses_response_with_context_and_provider_observer(
                response,
                ReasoningMarkerMode::default(),
                ResponsesCorrelation::default(),
                Some(observer),
                1024 * 1024,
            )
        };
        let result = timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap();
        if native {
            let result = result.unwrap();
            let Some(crate::provider::NativeProviderEvent::OpenAiResponses(event)) =
                result.native_event()
            else {
                panic!("missing native terminal event");
            };
            assert_eq!(event.data, expected);
        } else {
            assert!(result.is_err());
        }
        assert!(
            timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .is_none()
        );
        {
            let metadata = metadata.lock().unwrap();
            assert_eq!(metadata[0].request_id.as_deref(), Some("resp-incomplete"));
            assert_eq!(metadata[0].usage.as_ref().unwrap().output_tokens, 7);
            assert_eq!(
                metadata[0].usage.as_ref().unwrap().reasoning_output_tokens,
                4
            );
        }
        assert_eq!(
            timeout(Duration::from_secs(2), upstream)
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}
